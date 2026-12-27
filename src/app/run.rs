//! App entry: client mode (one IPC command) or foreground daemon.
//! Rendering happens only on configure, IPC changes and transition frames.

use crate::modules::blood_ffi;
use crate::modules::decode_image::{load_rgba, DecodedImage};
use crate::modules::ipc::{effect_names, parse_command, Command};
use crate::modules::playlist::Playlist;
use crate::modules::renderer::{Renderer, EFFECT_FADE};
use crate::modules::wayland_host::WaylandHost;
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CLIENT_VERBS: [&str; 8] = ["set", "next", "prev", "list-effects", "status", "pause", "resume", "duration"];

/// Cap transition rendering to ~125 fps (8ms) so progress is sampled smoothly
/// at display rate instead of bursting whenever poll returns early.
const FRAME_INTERVAL: Duration = Duration::from_millis(8);

struct FrameLog {
    debug: bool,
    last: Instant,
    frames: u64,
    skipped_timeout: u64,
    skipped_outdated: u64,
    skipped_other: u64,
    reconfigures: u64,
}

impl FrameLog {
    fn new(debug: bool) -> Self {
        FrameLog { debug, last: Instant::now(), frames: 0, skipped_timeout: 0, skipped_outdated: 0, skipped_other: 0, reconfigures: 0 }
    }
    fn add(&mut self, report: crate::modules::renderer::RenderReport) {
        if !self.debug { return; }
        self.frames += report.frames as u64;
        self.skipped_timeout += report.skipped_timeout as u64;
        self.skipped_outdated += report.skipped_outdated as u64;
        self.skipped_other += report.skipped_other as u64;
        self.reconfigures += report.reconfigures as u64;
        if self.last.elapsed() >= Duration::from_millis(1000) {
            let secs = self.last.elapsed().as_secs_f64();
            eprintln!(
                "hyperemia[debug] fps={:.1} frames={} skipped_timeout={} skipped_outdated={} skipped_other={} reconfigures={}",
                self.frames as f64 / secs, self.frames, self.skipped_timeout, self.skipped_outdated, self.skipped_other, self.reconfigures
            );
            self.last = Instant::now();
            self.frames = 0;
            self.skipped_timeout = 0;
            self.skipped_outdated = 0;
            self.skipped_other = 0;
            self.reconfigures = 0;
        }
    }
}

fn socket_path() -> PathBuf {
    if let Ok(p) = std::env::var("HYPEREMIA_SOCKET") {
        return PathBuf::from(p);
    }
    if let Ok(x) = std::env::var("XDG_RUNTIME_DIR") {
        return PathBuf::from(x).join("hyperemia.sock");
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
    PathBuf::from(format!("/tmp/hyperemia-{user}.sock"))
}

fn black_image() -> DecodedImage {
    DecodedImage { width: 1, height: 1, rgba: vec![0, 0, 0, 255], path: String::new() }
}

struct Daemon {
    mode: u32,
    pause_count: u64,
    pause_reasons: BTreeSet<String>,
    effect_id: u32,
    effect_name: String,
    duration_ms: u64,
    current: DecodedImage,
    incoming: Option<DecodedImage>,
    playlist: Playlist,
    started: Option<Instant>,
    frozen_elapsed_ms: u64,
}

impl Daemon {
    fn elapsed_ms(&self) -> u64 {
        match self.started {
            Some(t) => self.frozen_elapsed_ms + t.elapsed().as_millis() as u64,
            None => self.frozen_elapsed_ms,
        }
    }

    fn pick_effect(&self, requested: &Option<String>) -> (u32, String) {
        match requested {
            None => (self.effect_id, self.effect_name.clone()),
            Some(name) if name == "random" => {
                let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
                let id = (nanos % blood_ffi::effect_count() as u64) as u32;
                let name = effect_names().get(id as usize).copied().unwrap_or("fade").to_string();
                (id, name)
            }
            Some(name) => {
                let id = blood_ffi::effect_id_from_name(name).unwrap_or(EFFECT_FADE);
                (id, name.clone())
            }
        }
    }

    fn set_image(&mut self, path: &Path, effect: &Option<String>) -> Result<String, String> {
        let decoded = load_rgba(path)?;
        let (id, name) = self.pick_effect(effect);
        self.effect_id = id;
        self.effect_name = name;
        self.incoming = Some(decoded);
        self.mode = blood_ffi::next_mode(self.mode, blood_ffi::EVENT_SET_IMAGE);
        self.frozen_elapsed_ms = 0;
        self.started = if self.pause_reasons.is_empty() { Some(Instant::now()) } else { None };
        self.playlist.select(path);
        Ok(format!("ok set {} effect={}", path.display(), self.effect_name))
    }
}

fn run_client(socket: &Path, line: &str) -> i32 {
    let mut stream = match UnixStream::connect(socket) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: cannot connect to {}: {e} (is the daemon running?)", socket.display());
            return 1;
        }
    };
    if stream.write_all(format!("{line}\n").as_bytes()).is_err() {
        eprintln!("error: cannot send command");
        return 1;
    }
    let mut reply = String::new();
    let _ = stream.read_to_string(&mut reply);
    let reply = reply.trim_end();
    println!("{reply}");
    if reply.starts_with("error") { 1 } else { 0 }
}

fn handle_command(daemon: &mut Daemon, cmd: Command) -> String {
    match cmd {
        Command::Set { path, effect } => match daemon.set_image(Path::new(&path), &effect) {
            Ok(m) => m,
            Err(e) => format!("error: {e}"),
        },
        Command::Next | Command::Prev => {
            let next = if matches!(cmd, Command::Next) { daemon.playlist.next_path() } else { daemon.playlist.prev_path() };
            match next {
                Some(p) => match daemon.set_image(&p, &None) {
                    Ok(m) => m,
                    Err(e) => format!("error: {e}"),
                },
                None => "error: empty playlist".to_string(),
            }
        }
        Command::ListEffects => {
            let mut names = effect_names();
            names.push("random");
            format!("ok {}", names.join(" "))
        }
        Command::Status => {
            let paused = if daemon.pause_reasons.is_empty() { "none".to_string() } else { daemon.pause_reasons.iter().cloned().collect::<Vec<_>>().join(",") };
            format!(
                "ok mode={} effect={} image={} duration_ms={} paused={} outputs_playlist={}",
                if daemon.mode == blood_ffi::MODE_TRANSITIONING { "transitioning" } else { "idle" },
                daemon.effect_name,
                daemon.current.path,
                daemon.duration_ms,
                paused,
                daemon.playlist.files.len(),
            )
        }
        Command::Pause { reason } => {
            if daemon.pause_reasons.insert(reason.clone()) {
                daemon.frozen_elapsed_ms = daemon.elapsed_ms();
                daemon.started = None;
                daemon.pause_count = blood_ffi::next_pause_count(daemon.pause_count, blood_ffi::EVENT_PAUSE);
            }
            format!("ok paused ({})", daemon.pause_reasons.len())
        }
        Command::Resume { reason } => {
            if daemon.pause_reasons.remove(&reason) {
                daemon.pause_count = blood_ffi::next_pause_count(daemon.pause_count, blood_ffi::EVENT_RESUME);
                if daemon.pause_reasons.is_empty() && daemon.mode == blood_ffi::MODE_TRANSITIONING {
                    daemon.started = Some(Instant::now());
                }
            }
            format!("ok resumed ({})", daemon.pause_reasons.len())
        }
        Command::Duration { ms } => {
            daemon.duration_ms = ms;
            format!("ok duration_ms={ms}")
        }
    }
}

pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let socket = socket_path();

    if let Some(first) = args.first() {
        if CLIENT_VERBS.contains(&first.as_str()) {
            return run_client(&socket, &args.join(" "));
        }
    }

    let mut image_arg: Option<PathBuf> = None;
    let mut effect_arg: Option<String> = None;
    let mut duration_ms: u64 = 1800;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--image" => { i += 1; image_arg = args.get(i).map(PathBuf::from); }
            "--effect" => { i += 1; effect_arg = args.get(i).cloned(); }
            "--duration-ms" => { i += 1; duration_ms = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(duration_ms); }
            "--help" | "-h" => {
                println!("hyperemia [--image PATH] [--effect NAME] [--duration-ms MS]\nclient: hyperemia set <img> [effect] | next | prev | list-effects | status | pause [reason] | resume [reason] | duration <ms>");
                return 0;
            }
            other => { eprintln!("error: unknown argument {other}"); return 2; }
        }
        i += 1;
    }

    if let Err(e) = run_daemon(socket, image_arg, effect_arg, duration_ms) {
        eprintln!("error: {e}");
        1
    } else {
        0
    }
}

fn run_daemon(socket: PathBuf, image_arg: Option<PathBuf>, effect_arg: Option<String>, duration_ms: u64) -> Result<(), String> {
    if socket.exists() {
        let _ = std::fs::remove_file(&socket);
    }
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let listener = UnixListener::bind(&socket).map_err(|e| format!("bind {}: {e}", socket.display()))?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;

    let mut host = WaylandHost::connect()?;
    host.create_layer_surfaces()?;
    // Wait for every layer surface to get its initial configure (and ack) by
    // actually reading the Wayland socket, bounded to ~2s.
    let configure_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        host.queue.dispatch_pending(&mut host.state).map_err(|e| e.to_string())?;
        host.connection.flush().map_err(|e| e.to_string())?;
        if host.all_outputs_configured() { break; }
        let now = Instant::now();
        if now >= configure_deadline { break; }
        let wait_ms = configure_deadline.saturating_duration_since(now).as_millis().min(200) as i32;
        let wayland_fd = host.connection.backend().poll_fd().as_raw_fd();
        match host.queue.prepare_read() {
            Some(guard) => {
                let mut pfd = libc::pollfd { fd: wayland_fd, events: libc::POLLIN, revents: 0 };
                let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms) };
                if rc > 0 && pfd.revents & libc::POLLIN != 0 {
                    let _ = guard.read();
                } else {
                    drop(guard);
                }
            }
            None => std::thread::sleep(Duration::from_millis(wait_ms.max(1) as u64)),
        }
    }

    let mut renderer = Renderer::new()?;
    let display_ptr = host.display_ptr();
    // Only attach surfaces that completed configure+ack with a real size;
    // never fake a 1920x1080 size on an unconfigured layer surface.
    for (idx, slot) in host.state.outputs.iter_mut().enumerate() {
        if WaylandHost::is_slot_ready(slot) {
            let (w, h) = slot.configured_size;
            if let Some(sp) = WaylandHost::surface_ptr(slot) {
                renderer.attach_surface(idx, display_ptr, sp, w, h)?;
            }
        }
        slot.dirty_size = false;
    }

    let initial = match &image_arg {
        Some(p) => load_rgba(p)?,
        None => black_image(),
    };
    let initial_dir = image_arg.as_ref().and_then(|p| p.parent().map(|d| d.to_path_buf())).unwrap_or_else(|| PathBuf::from("."));
    let mut playlist = Playlist::scan(&initial_dir);
    if let Some(p) = &image_arg { playlist.select(p); }
    let mut daemon = Daemon {
        mode: blood_ffi::MODE_IDLE,
        pause_count: 0,
        pause_reasons: BTreeSet::new(),
        effect_id: blood_ffi::effect_id_from_name(effect_arg.as_deref().unwrap_or("fade")).unwrap_or(EFFECT_FADE),
        effect_name: effect_arg.clone().unwrap_or_else(|| "fade".into()),
        duration_ms,
        current: initial,
        incoming: None,
        playlist,
        started: None,
        frozen_elapsed_ms: 0,
    };
    renderer.set_images(Some(&daemon.current), Some(&daemon.current));
    renderer.render_all(1.0, EFFECT_FADE);

    let listener_fd = listener.as_raw_fd();
    let debug = std::env::var("HYPEREMIA_DEBUG").ok().as_deref() == Some("1");
    let mut frame_log = FrameLog::new(debug);
    let mut clients: Vec<(UnixStream, String)> = Vec::new();
    let mut next_frame_due = Instant::now();

    loop {
        let transitioning = daemon.mode == blood_ffi::MODE_TRANSITIONING;
        let render_active = blood_ffi::should_render(daemon.mode, daemon.pause_count);
        let timeout_ms: i32 = if transitioning && render_active {
            let now = Instant::now();
            if next_frame_due > now {
                next_frame_due.saturating_duration_since(now).as_millis().min(8) as i32
            } else {
                0
            }
        } else {
            -1
        };

        // Build poll set: wayland fd + listener + clients.
        let wayland_fd = host.connection.backend().poll_fd().as_raw_fd();
        let mut fds: Vec<libc::pollfd> = Vec::new();
        fds.push(libc::pollfd { fd: wayland_fd, events: libc::POLLIN, revents: 0 });
        fds.push(libc::pollfd { fd: listener_fd, events: libc::POLLIN, revents: 0 });
        for (stream, _) in &clients {
            fds.push(libc::pollfd { fd: stream.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }

        let guard = match host.queue.prepare_read() {
            Some(g) => Some(g),
            None => {
                host.queue.dispatch_pending(&mut host.state).map_err(|e| e.to_string())?;
                None
            }
        };
        if guard.is_some() {
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
            if rc > 0 && fds[0].revents & libc::POLLIN != 0 {
                if let Some(g) = guard { let _ = g.read(); }
            }
        }
        host.queue.dispatch_pending(&mut host.state).map_err(|e| e.to_string())?;
        host.connection.flush().map_err(|e| e.to_string())?;

        // New layer surfaces (hotplug) + resizes.
        host.create_layer_surfaces()?;
        let mut resized = false;
        for (idx, slot) in host.state.outputs.iter_mut().enumerate() {
            if slot.dirty_size {
                if WaylandHost::is_slot_ready(slot) {
                    let (w, h) = slot.configured_size;
                    if let Some(sp) = WaylandHost::surface_ptr(slot) {
                        renderer.attach_surface(idx, display_ptr, sp, w, h)?;
                        resized = true;
                    }
                }
                slot.dirty_size = false;
            }
        }

        // IPC accept: always drain the non-blocking listener so a busy render
        // loop never starves clients.
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(true);
                    clients.push((stream, String::new()));
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        // IPC read clients: always try a non-blocking read on every client so
        // newly accepted connections are processed before rendering.
        let mut replies: Vec<(usize, String)> = Vec::new();
        let mut done_clients: BTreeSet<usize> = BTreeSet::new();
        for (idx, (stream, buf)) in clients.iter_mut().enumerate() {
            let mut chunk = [0u8; 4096];
            match stream.read(&mut chunk) {
                Ok(0) => { done_clients.insert(idx); }
                Ok(n) => {
                    buf.push_str(&String::from_utf8_lossy(&chunk[..n]));
                    if let Some(pos) = buf.find('\n') {
                        let line = buf[..pos].trim().to_string();
                        replies.push((idx, line));
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => { done_clients.insert(idx); }
            }
        }
        for (idx, line) in &replies {
            let reply = match parse_command(line) {
                Ok(cmd) => {
                    let needs_render = matches!(cmd, Command::Set { .. } | Command::Next | Command::Prev);
                    let r = handle_command(&mut daemon, cmd);
                    if needs_render {
                        if let Some(incoming) = &daemon.incoming {
                            let current_clone = DecodedImage { width: daemon.current.width, height: daemon.current.height, rgba: daemon.current.rgba.clone(), path: daemon.current.path.clone() };
                            renderer.set_images(Some(&current_clone), Some(incoming));
                        }
                        next_frame_due = Instant::now();
                    }
                    r
                }
                Err(e) => format!("error: {e}"),
            };
            let _ = clients[*idx].0.write_all(format!("{reply}\n").as_bytes());
            let _ = clients[*idx].0.shutdown(Shutdown::Both);
            done_clients.insert(*idx);
        }
        let mut kept = Vec::new();
        for (idx, c) in clients.into_iter().enumerate() {
            if !done_clients.contains(&idx) { kept.push(c); }
        }
        clients = kept;

        // Transition tick / static render (paced to display rate).
        if daemon.mode == blood_ffi::MODE_TRANSITIONING {
            if blood_ffi::should_render(daemon.mode, daemon.pause_count) {
                let now = Instant::now();
                if now >= next_frame_due {
                    next_frame_due = now + FRAME_INTERVAL;
                    let elapsed = daemon.elapsed_ms();
                    if elapsed >= daemon.duration_ms {
                        daemon.mode = blood_ffi::next_mode(daemon.mode, blood_ffi::EVENT_TICK_FINISHED);
                        if let Some(incoming) = daemon.incoming.take() {
                            daemon.current = incoming;
                        }
                        daemon.frozen_elapsed_ms = 0;
                        daemon.started = None;
                        renderer.set_images(Some(&daemon.current), Some(&daemon.current));
                        let report = renderer.render_all(1.0, EFFECT_FADE);
                        frame_log.add(report);
                    } else {
                        let progress = blood_ffi::eased_progress(elapsed, daemon.duration_ms);
                        let report = renderer.render_all(progress, daemon.effect_id);
                        frame_log.add(report);
                    }
                }
            }
        } else if resized {
            let report = renderer.render_all(1.0, EFFECT_FADE);
            frame_log.add(report);
        }
    }
}

fn guard_is_none(_fds: &[libc::pollfd]) -> bool { false }

#[allow(dead_code)]
fn _unused(_: &dyn FileTypeExt) {}

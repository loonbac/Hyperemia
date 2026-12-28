//! App entry: client mode (one IPC command) or foreground daemon.
//! Rendering happens only on configure, IPC changes and transition frames.

use crate::modules::blood_ffi;
use crate::modules::decode_image::{DecodedImage, LoadedSource};
use crate::modules::ipc::{effect_names, join_line, EFFECT_ALIASES, MAX_FPS, MIN_FPS};
use crate::modules::ipc_server::{
    try_claim_for_main, DaemonEvent, IpcServer, IpcSettings, MediaReaper, PlaylistStep,
    RenderSnapshot, SharedControl,
};
use crate::modules::playlist::Playlist;
use crate::modules::renderer::{ImageSlot, RenderParams, RenderReport, Renderer, EFFECT_FADE};
use crate::modules::wayland_host::WaylandHost;
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CLIENT_VERBS: [&str; 9] = ["set", "next", "prev", "list-effects", "status", "pause", "resume", "duration", "fps"];

/// awww v0.12.1 defaults: 3s transition, 30 fps.
const DEFAULT_DURATION_MS: u64 = 3000;
const DEFAULT_FPS: u32 = 30;

const EFFECT_NONE: u32 = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PollOutcome {
    Ready,
    WaylandDisconnected,
}

struct FrameLog {
    debug: bool,
    last: Instant,
    frames: u64,
    render_ticks: u64,
    frame_us_min: u64,
    frame_us_sum: u64,
    frame_us_max: u64,
    skipped_timeout: u64,
    skipped_outdated: u64,
    skipped_other: u64,
    reconfigures: u64,
    last_pipe_bytes: u64,
}

impl FrameLog {
    fn new(debug: bool) -> Self {
        FrameLog {
            debug,
            last: Instant::now(),
            frames: 0,
            render_ticks: 0,
            frame_us_min: u64::MAX,
            frame_us_sum: 0,
            frame_us_max: 0,
            skipped_timeout: 0,
            skipped_outdated: 0,
            skipped_other: 0,
            reconfigures: 0,
            last_pipe_bytes: 0,
        }
    }

    fn record_sample(&mut self, report: RenderReport) {
        self.frames += report.frames as u64;
        self.render_ticks += 1;
        self.frame_us_min = self.frame_us_min.min(report.elapsed_us);
        self.frame_us_sum = self.frame_us_sum.saturating_add(report.elapsed_us);
        self.frame_us_max = self.frame_us_max.max(report.elapsed_us);
        self.skipped_timeout += report.skipped_timeout as u64;
        self.skipped_outdated += report.skipped_outdated as u64;
        self.skipped_other += report.skipped_other as u64;
        self.reconfigures += report.reconfigures as u64;
    }

    fn format_window(
        &mut self,
        secs: f64,
        total_reconfigures: u64,
        pipe_bytes_total: u64,
        pipe_frames_total: u64,
    ) -> String {
        let safe_secs = secs.max(1e-6);
        let (min_ms, avg_ms, max_ms) = if self.render_ticks > 0 {
            (
                self.frame_us_min as f64 / 1000.0,
                (self.frame_us_sum as f64 / self.render_ticks as f64) / 1000.0,
                self.frame_us_max as f64 / 1000.0,
            )
        } else {
            (0.0, 0.0, 0.0)
        };
        let pipe_bytes_delta = pipe_bytes_total.saturating_sub(self.last_pipe_bytes);
        let line = format!(
            "hyperemia[debug] fps={:.1} frames={} frame_ms=min:{:.2}/avg:{:.2}/max:{:.2} skipped_timeout={} skipped_outdated={} skipped_other={} reconfigures={} total_reconfigures={} pipe_bytes={} pipe_bytes_total={} pipe_frames_total={}",
            self.frames as f64 / safe_secs,
            self.frames,
            min_ms,
            avg_ms,
            max_ms,
            self.skipped_timeout,
            self.skipped_outdated,
            self.skipped_other,
            self.reconfigures,
            total_reconfigures,
            pipe_bytes_delta,
            pipe_bytes_total,
            pipe_frames_total,
        );
        self.last = Instant::now();
        self.frames = 0;
        self.render_ticks = 0;
        self.frame_us_min = u64::MAX;
        self.frame_us_sum = 0;
        self.frame_us_max = 0;
        self.skipped_timeout = 0;
        self.skipped_outdated = 0;
        self.skipped_other = 0;
        self.reconfigures = 0;
        self.last_pipe_bytes = pipe_bytes_total;
        line
    }

    fn add(
        &mut self,
        report: RenderReport,
        total_reconfigures: u64,
        pipe_bytes_total: u64,
        pipe_frames_total: u64,
    ) {
        if !self.debug { return; }
        self.record_sample(report);
        let elapsed = self.last.elapsed();
        if elapsed >= Duration::from_millis(1000) {
            let line = self.format_window(
                elapsed.as_secs_f64(),
                total_reconfigures,
                pipe_bytes_total,
                pipe_frames_total,
            );
            eprintln!("{line}");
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
    DecodedImage {
        width: 1,
        height: 1,
        data: crate::modules::decode_image::PixelData::Rgba(vec![0, 0, 0, 255]),
        path: String::new(),
    }
}

/// Deterministic-per-nanosecond pseudo random fraction in [0,1) for the
/// awww `random`/`any` choices (nanos-based like the previous pick).
fn nanos_fraction(salt: u64) -> f32 {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let mixed = nanos.wrapping_mul(6364136223846793005).wrapping_add(salt);
    let bits = (mixed >> 40) as u32; // 24 high bits
    bits as f32 / (1u32 << 24) as f32
}

/// Live video player paired with its own independent next-frame deadline so
/// coexisting videos of different rates (e.g. 24fps + 30fps during a
/// transition) never share a cadence or fast-forward the slower stream.
struct ActiveVideo {
    source: crate::modules::video_source::VideoSource,
    next_due: Instant,
}

impl ActiveVideo {
    fn new(source: crate::modules::video_source::VideoSource, now: Instant) -> Self {
        let next_due = now + source.frame_interval();
        Self { source, next_due }
    }
}

struct Daemon {
    mode: u32,
    pause_count: u64,
    pause_reasons: BTreeSet<String>,
    effect_id: u32,
    effect_name: String,
    effect_angle_deg: f32,
    wave_scale: [f32; 2],
    center: [f32; 2],
    duration_ms: u64,
    fps: u32,
    current: DecodedImage,
    current_video: Option<ActiveVideo>,
    incoming: Option<DecodedImage>,
    incoming_video: Option<ActiveVideo>,
    playlist: Playlist,
    started: Option<Instant>,
    frozen_elapsed_ms: u64,
    retired_pipe_bytes: u64,
    retired_pipe_frames: u64,
}

impl Daemon {
    fn elapsed_ms(&self) -> u64 {
        match self.started {
            Some(t) => self.frozen_elapsed_ms + t.elapsed().as_millis() as u64,
            None => self.frozen_elapsed_ms,
        }
    }

    fn frame_interval(&self) -> Duration {
        Duration::from_micros(1_000_000 / self.fps.max(1) as u64)
    }

    /// Resolve an effect token following awww v0.12.1 (client/src/imgproc.rs):
    /// aliases left/right/top/bottom -> wipe with angle 180/0/90/270,
    /// center -> grow at (0.5,0.5), any -> coin flip grow/outer at random pos,
    /// random -> fade/wave/outer/grow with random angle, wave and position,
    /// wipe -> angle 45 wave (0,0), wave -> angle 45 wave (20,20).
    fn resolve_effect(&mut self, requested: &Option<String>) -> (u32, String) {
        match requested {
            None => (self.effect_id, self.effect_name.clone()),
            Some(name) => match name.as_str() {
                "left" => self.set_forced("wipe", 180.0, [0.0, 0.0]),
                "right" => self.set_forced("wipe", 0.0, [0.0, 0.0]),
                "top" => self.set_forced("wipe", 90.0, [0.0, 0.0]),
                "bottom" => self.set_forced("wipe", 270.0, [0.0, 0.0]),
                "center" => {
                    self.effect_angle_deg = 45.0;
                    self.wave_scale = [20.0, 20.0];
                    self.center = [0.5, 0.5];
                    self.set_plain("grow")
                }
                "any" => {
                    self.center = [nanos_fraction(1), nanos_fraction(2)];
                    self.effect_angle_deg = 45.0;
                    self.wave_scale = [20.0, 20.0];
                    let coin = nanos_fraction(3) < 0.5;
                    self.set_plain(if coin { "grow" } else { "outer" })
                }
                "random" => {
                    self.center = [nanos_fraction(11), nanos_fraction(12)];
                    self.effect_angle_deg = nanos_fraction(13) * 360.0;
                    self.wave_scale = [nanos_fraction(14) * 100.0, nanos_fraction(15) * 100.0];
                    let choice = (nanos_fraction(16) * 4.0) as u32;
                    let name = match choice {
                        0 => "fade",
                        1 => "wave",
                        2 => "outer",
                        _ => "grow",
                    };
                    self.set_plain(name)
                }
                "wipe" => self.set_forced("wipe", 45.0, [0.0, 0.0]),
                "wave" => self.set_forced("wave", 45.0, [20.0, 20.0]),
                other => {
                    // Plain effect names keep the current angle/wave/center.
                    let id = blood_ffi::effect_id_from_name(other).unwrap_or(EFFECT_FADE);
                    if id != self.effect_id || self.effect_name != other {
                        self.effect_id = id;
                        self.effect_name = other.to_string();
                    }
                    (id, other.to_string())
                }
            },
        }
    }

    fn set_forced(&mut self, name: &str, angle: f32, wave: [f32; 2]) -> (u32, String) {
        self.effect_angle_deg = angle;
        self.wave_scale = wave;
        self.set_plain(name)
    }

    fn set_plain(&mut self, name: &str) -> (u32, String) {
        let id = blood_ffi::effect_id_from_name(name).unwrap_or(EFFECT_FADE);
        self.effect_id = id;
        self.effect_name = name.to_string();
        (id, name.to_string())
    }

    fn render_params(&self, progress: f32, effect: u32) -> RenderParams {
        RenderParams {
            progress,
            effect,
            angle_deg: self.effect_angle_deg,
            wave_scale: self.wave_scale,
            center: self.center,
        }
    }

    fn retire_video(&mut self, old: Option<ActiveVideo>, reaper: &MediaReaper) {
        if let Some(v) = old {
            let (b, f) = v.source.pipe_stats();
            self.retired_pipe_bytes = self.retired_pipe_bytes.saturating_add(b);
            self.retired_pipe_frames = self.retired_pipe_frames.saturating_add(f);
            reaper.reap(v.source);
        }
    }

    fn pipe_stats(&self) -> (u64, u64) {
        let mut bytes = self.retired_pipe_bytes;
        let mut frames = self.retired_pipe_frames;
        if let Some(v) = &self.current_video {
            let (b, f) = v.source.pipe_stats();
            bytes = bytes.saturating_add(b);
            frames = frames.saturating_add(f);
        }
        if let Some(v) = &self.incoming_video {
            let (b, f) = v.source.pipe_stats();
            bytes = bytes.saturating_add(b);
            frames = frames.saturating_add(f);
        }
        (bytes, frames)
    }

    fn apply_loaded_media(
        &mut self,
        path: &Path,
        effect: &Option<String>,
        loaded: LoadedSource,
        first_frame: DecodedImage,
        reaper: &MediaReaper,
    ) -> String {
        let now = Instant::now();
        let video = match loaded {
            LoadedSource::Video(v) => Some(ActiveVideo::new(v, now)),
            LoadedSource::Still(_) => None,
        };
        let (id, name) = self.resolve_effect(effect);
        self.effect_id = id;
        self.effect_name = name;
        self.playlist.select(path);
        if id == EFFECT_NONE {
            // awww None: instant copy, done immediately, no transition frames.
            self.current = first_frame;
            let prev_cur = std::mem::replace(&mut self.current_video, video);
            self.retire_video(prev_cur, reaper);
            self.incoming = None;
            let prev_inc = self.incoming_video.take();
            self.retire_video(prev_inc, reaper);
            self.mode = blood_ffi::MODE_IDLE;
            self.frozen_elapsed_ms = 0;
            self.started = None;
            return format!("ok set {} effect=none", path.display());
        }
        self.incoming = Some(first_frame);
        let prev_inc = std::mem::replace(&mut self.incoming_video, video);
        self.retire_video(prev_inc, reaper);
        self.mode = blood_ffi::next_mode(self.mode, blood_ffi::EVENT_SET_IMAGE);
        self.frozen_elapsed_ms = 0;
        self.started = if self.pause_reasons.is_empty() { Some(Instant::now()) } else { None };
        format!("ok set {} effect={}", path.display(), self.effect_name)
    }

    /// Non-blocking poll of active video players: each player pops at most one
    /// frame only when its own `next_due` deadline is reached, so mixed-fps
    /// transitions never accelerate the slower stream. Recycles replaced NV12
    /// buffers and preserves the previous frame if GPU upload rejects malformed
    /// plane data.
    fn poll_video_frames(&mut self, renderer: &mut Renderer, reaper: &MediaReaper, now: Instant) -> bool {
        if !self.pause_reasons.is_empty() {
            return false;
        }
        let debug = std::env::var("HYPEREMIA_DEBUG").ok().as_deref() == Some("1");
        let mut changed = false;
        let mut drop_current = false;
        if let Some(active) = self.current_video.as_mut() {
            if consume_due(&mut active.next_due, now, active.source.frame_interval()) {
                if let Some(frame) = active.source.poll_next() {
                    if renderer.update_image(ImageSlot::A, &frame) {
                        let prev = std::mem::replace(&mut self.current, frame);
                        active.source.recycle_frame(prev);
                        changed = true;
                    } else {
                        active.source.recycle_frame(frame);
                    }
                } else if active.source.is_finished() {
                    drop_current = true;
                }
            }
        }
        if drop_current {
            if debug {
                eprintln!("hyperemia[debug] current video ended; keeping last frame frozen: {}", self.current.path);
            }
            let old = self.current_video.take();
            self.retire_video(old, reaper);
        }
        let mut drop_incoming = false;
        if let Some(active) = self.incoming_video.as_mut() {
            if consume_due(&mut active.next_due, now, active.source.frame_interval()) {
                if let Some(frame) = active.source.poll_next() {
                    if renderer.update_image(ImageSlot::B, &frame) {
                        if let Some(prev) = self.incoming.replace(frame) {
                            active.source.recycle_frame(prev);
                        }
                        changed = true;
                    } else {
                        active.source.recycle_frame(frame);
                    }
                } else if active.source.is_finished() {
                    drop_incoming = true;
                }
            }
        }
        if drop_incoming {
            if debug {
                eprintln!("hyperemia[debug] incoming video ended; keeping last frame frozen: {}", self.incoming.as_ref().map(|i| i.path.clone()).unwrap_or_default());
            }
            let old = self.incoming_video.take();
            self.retire_video(old, reaper);
        }
        changed
    }

    /// Earliest next-frame deadline across active video players (used to sleep
    /// `poll` until the next player needs a frame).
    fn next_video_due(&self) -> Option<Instant> {
        earliest_due(
            self.current_video.as_ref().map(|v| v.next_due),
            self.incoming_video.as_ref().map(|v| v.next_due),
        )
    }

    /// Render params that show the current wallpaper: slot A (which video
    /// frames update) when a video is playing, otherwise the landed frame.
    fn idle_render_params(&self) -> RenderParams {
        if self.current_video.is_some() {
            RenderParams { progress: 0.0, effect: EFFECT_FADE, ..RenderParams::static_frame() }
        } else {
            RenderParams::static_frame()
        }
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

/// Canonical multi-threaded libwayland poll step (`dispatch_pending` ->
/// `prepare_read` -> `flush` -> `poll` -> `read`/`cancel_read` ->
/// `dispatch_pending` -> `flush`).
///
/// Keeping `ReadEventsGuard` strictly scoped inside this function makes it
/// impossible for `wl_display_prepare_read_queue` (`display->reader_count`)
/// to remain held during `render_all()` or `attach_surface()`, which would
/// otherwise deadlock `wl_display_read_events()` with Vulkan WSI's Wayland
/// thread in `futex_wait`.
fn poll_wayland_and_wake(
    host: &mut WaylandHost,
    wake_fd: RawFd,
    timeout_ms: i32,
) -> Result<PollOutcome, String> {
    host.queue.dispatch_pending(&mut host.state).map_err(|e| e.to_string())?;
    let guard = loop {
        match host.queue.prepare_read() {
            Some(g) => break g,
            None => {
                host.queue.dispatch_pending(&mut host.state).map_err(|e| e.to_string())?;
            }
        }
    };
    if let Err(e) = host.connection.flush() {
        match e {
            wayland_client::backend::WaylandError::Io(ref io)
                if io.kind() == std::io::ErrorKind::WouldBlock => {}
            other => {
                drop(guard);
                return Err(format!("wayland flush: {other}"));
            }
        }
    }

    let wayland_fd = host.connection.backend().poll_fd().as_raw_fd();
    let mut fds = [
        libc::pollfd { fd: wayland_fd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: wake_fd, events: libc::POLLIN, revents: 0 },
    ];
    let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    if rc > 0 && (fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
        drop(guard);
        return Ok(PollOutcome::WaylandDisconnected);
    }
    if rc > 0 && (fds[0].revents & libc::POLLIN) != 0 {
        let _ = guard.read();
    } else {
        drop(guard);
    }

    host.queue.dispatch_pending(&mut host.state).map_err(|e| e.to_string())?;
    if let Err(wayland_client::backend::WaylandError::Io(ref io)) = host.connection.flush() {
        if io.kind() != std::io::ErrorKind::WouldBlock {
            return Err(format!("wayland flush: {io}"));
        }
    }
    Ok(PollOutcome::Ready)
}

fn known_blood_effects() -> Vec<String> {
    effect_names()
        .into_iter()
        .filter(|name| blood_ffi::effect_id_from_name(name).is_some())
        .map(String::from)
        .collect()
}

pub fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let socket = socket_path();

    if let Some(first) = args.first() {
        if CLIENT_VERBS.contains(&first.as_str()) {
            return run_client(&socket, &join_line(&args));
        }
    }

    let mut image_arg: Option<PathBuf> = None;
    let mut effect_arg: Option<String> = None;
    let mut duration_ms: u64 = DEFAULT_DURATION_MS;
    let mut fps: u32 = DEFAULT_FPS;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--image" => { i += 1; image_arg = args.get(i).map(PathBuf::from); }
            "--effect" => { i += 1; effect_arg = args.get(i).cloned(); }
            "--duration-ms" => { i += 1; duration_ms = args.get(i).and_then(|v| v.parse().ok()).unwrap_or(duration_ms); }
            "--fps" => {
                i += 1;
                let raw = args.get(i).cloned().unwrap_or_default();
                match raw.parse::<u32>() {
                    Ok(v) if v >= MIN_FPS && v <= MAX_FPS => fps = v,
                    _ => {
                        eprintln!("error: invalid --fps value {raw} (expected {MIN_FPS}..{MAX_FPS})");
                        return 2;
                    }
                }
            }
            "--help" | "-h" => {
                println!("hyperemia [--image PATH] [--effect NAME] [--duration-ms MS] [--fps N (1..240, default 30)]\nclient: hyperemia set <img> [effect] | next | prev | list-effects | status | pause [reason] | resume [reason] | duration <ms> | fps <n>");
                return 0;
            }
            other => { eprintln!("error: unknown argument {other}"); return 2; }
        }
        i += 1;
    }

    if let Err(e) = run_daemon(socket, image_arg, effect_arg, duration_ms, fps) {
        eprintln!("error: {e}");
        1
    } else {
        0
    }
}

fn run_daemon(socket: PathBuf, image_arg: Option<PathBuf>, effect_arg: Option<String>, duration_ms: u64, fps: u32) -> Result<(), String> {
    let mut host = WaylandHost::connect()?;
    host.create_layer_surfaces()?;
    // Wait for every layer surface to get its initial configure (and ack) by
    // actually reading the Wayland socket, bounded to ~2s.
    let configure_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        host.queue.dispatch_pending(&mut host.state).map_err(|e| e.to_string())?;
        if host.all_outputs_configured() { break; }
        let now = Instant::now();
        if now >= configure_deadline { break; }
        let wait_ms = configure_deadline.saturating_duration_since(now).as_millis().min(200) as i32;
        let wayland_fd = host.connection.backend().poll_fd().as_raw_fd();
        match host.queue.prepare_read() {
            Some(guard) => {
                let _ = host.connection.flush();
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
    let _ = host.connection.flush();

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

    let (mut initial_source, initial) = match &image_arg {
        Some(p) => {
            let (src, frame) = LoadedSource::open_with_frame(p)?;
            (Some(src), frame)
        }
        None => (None, black_image()),
    };
    let init_now = Instant::now();
    let initial_video = match initial_source.take() {
        Some(LoadedSource::Video(v)) => Some(ActiveVideo::new(v, init_now)),
        Some(LoadedSource::Still(_)) | None => None,
    };
    let initial_dir = image_arg.as_ref().and_then(|p| p.parent().map(|d| d.to_path_buf())).unwrap_or_else(|| PathBuf::from("."));
    let mut playlist = Playlist::scan(&initial_dir);
    if let Some(p) = &image_arg { playlist.select(p); }
    let mut daemon = Daemon {
        mode: blood_ffi::MODE_IDLE,
        pause_count: 0,
        pause_reasons: BTreeSet::new(),
        effect_id: EFFECT_FADE,
        effect_name: "fade".into(),
        effect_angle_deg: 45.0,
        wave_scale: [20.0, 20.0],
        center: [0.5, 0.5],
        duration_ms,
        fps,
        current: initial,
        current_video: initial_video,
        incoming: None,
        incoming_video: None,
        playlist,
        started: None,
        frozen_elapsed_ms: 0,
        retired_pipe_bytes: 0,
        retired_pipe_frames: 0,
    };
    if let Some(name) = &effect_arg {
        if name == "random" || EFFECT_ALIASES.contains(&name.as_str()) {
            // Resolve aliases/random once at startup without touching images.
            let _ = daemon.resolve_effect(&Some(name.clone()));
        } else {
            let id = blood_ffi::effect_id_from_name(name).unwrap_or(EFFECT_FADE);
            daemon.effect_id = id;
            daemon.effect_name = name.clone();
        }
    }
    renderer.set_images(Some(&daemon.current), Some(&daemon.current));
    // Initial static frame must land before going idle; retry the final
    // present until the swapchain reports at least one presented frame.
    {
        let mut pending = true;
        let mut tries = 0;
        while pending && tries < 120 {
            let report = renderer.render_all(daemon.idle_render_params());
            if report.frames > 0 { pending = false; }
            tries += 1;
            if pending { std::thread::sleep(Duration::from_millis(5)); }
        }
    }

    let reaper = Arc::new(MediaReaper::start()?);
    let ipc_server = IpcServer::start(
        &socket,
        SharedControl {
            render: RenderSnapshot {
                mode: daemon.mode,
                effect_name: daemon.effect_name.clone(),
                image_path: daemon.current.path.clone(),
                outputs_playlist: daemon.playlist.files.len(),
            },
            ipc: IpcSettings {
                duration_ms: daemon.duration_ms,
                fps: daemon.fps,
                pause_reasons: daemon.pause_reasons.clone(),
                load_generation: 0,
            },
        },
        known_blood_effects(),
        Arc::clone(&reaper),
    )?;

    let debug = std::env::var("HYPEREMIA_DEBUG").ok().as_deref() == Some("1");
    let mut frame_log = FrameLog::new(debug);
    let mut next_frame_due = Instant::now();
    // Final landing: once a transition completes, keep re-rendering the
    // final frame until the renderer reports at least one presented frame.
    let mut pending_final: bool = false;

    loop {
        let transitioning = daemon.mode == blood_ffi::MODE_TRANSITIONING;
        let render_active = blood_ffi::should_render(daemon.mode, daemon.pause_count);
        let paused = !daemon.pause_reasons.is_empty();
        let video_playing = !paused && (daemon.current_video.is_some() || daemon.incoming_video.is_some());
        let timeout_ms: i32 = if pending_final {
            0
        } else {
            let next_due = earliest_due(
                if video_playing { daemon.next_video_due() } else { None },
                if transitioning && render_active { Some(next_frame_due) } else { None },
            );
            match next_due {
                Some(due) => {
                    let now = Instant::now();
                    if due > now {
                        let wait = due.saturating_duration_since(now);
                        wait.as_millis().max(if wait.subsec_millis() > 0 || !wait.as_micros().is_multiple_of(1000) { 1 } else { 0 }) as i32
                    } else {
                        0
                    }
                }
                None => -1,
            }
        };

        // Poll Wayland + IPC wake pipe with ReadEventsGuard strictly scoped
        // inside `poll_wayland_and_wake` so it can NEVER overlap Vulkan WSI.
        if poll_wayland_and_wake(&mut host, ipc_server.wake_fd(), timeout_ms)? == PollOutcome::WaylandDisconnected {
            if debug {
                eprintln!("hyperemia[debug] wayland display disconnected; exiting cleanly");
            }
            return Ok(());
        }
        ipc_server.drain_wake();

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

        // Drain non-blocking events queued by the dedicated IPC/loader threads.
        while let Some(event) = ipc_server.try_recv() {
            match event {
                DaemonEvent::SetDuration { ms } => {
                    daemon.duration_ms = ms;
                }
                DaemonEvent::SetFps { fps } => {
                    daemon.fps = fps;
                }
                DaemonEvent::Pause { reason } => {
                    if daemon.pause_reasons.insert(reason) {
                        daemon.frozen_elapsed_ms = daemon.elapsed_ms();
                        daemon.started = None;
                        daemon.pause_count = blood_ffi::next_pause_count(daemon.pause_count, blood_ffi::EVENT_PAUSE);
                    }
                }
                DaemonEvent::Resume { reason } => {
                    if daemon.pause_reasons.remove(&reason) {
                        daemon.pause_count = blood_ffi::next_pause_count(daemon.pause_count, blood_ffi::EVENT_RESUME);
                        if daemon.pause_reasons.is_empty() {
                            let now = Instant::now();
                            if daemon.mode == blood_ffi::MODE_TRANSITIONING {
                                daemon.started = Some(now);
                            }
                            if let Some(v) = daemon.current_video.as_mut() { v.next_due = now; }
                            if let Some(v) = daemon.incoming_video.as_mut() { v.next_due = now; }
                        }
                    }
                }
                DaemonEvent::ResolvePlaylist { direction, claim, reply } => {
                    if !try_claim_for_main(&claim) {
                        continue;
                    }
                    let picked = match direction {
                        PlaylistStep::Next => daemon.playlist.next_path(),
                        PlaylistStep::Prev => daemon.playlist.prev_path(),
                    };
                    let _ = reply.send(picked);
                }
                DaemonEvent::ApplyMedia { generation, path, effect, loaded, first_frame, claim, reply } => {
                    let loaded = *loaded;
                    let first_frame = *first_frame;
                    if !try_claim_for_main(&claim) {
                        if let LoadedSource::Video(v) = loaded {
                            reaper.reap(v);
                        }
                        continue;
                    }
                    if generation < ipc_server.latest_generation() {
                        if let LoadedSource::Video(v) = loaded {
                            reaper.reap(v);
                        }
                        let _ = reply.send("error: superseded by newer command".into());
                        continue;
                    }
                    let msg = daemon.apply_loaded_media(&path, &effect, loaded, first_frame, &reaper);
                    if daemon.effect_id == EFFECT_NONE && daemon.incoming.is_none() {
                        renderer.set_images(Some(&daemon.current), Some(&daemon.current));
                        pending_final = true;
                    } else if let Some(incoming) = &daemon.incoming {
                        renderer.set_images(Some(&daemon.current), Some(incoming));
                    }
                    next_frame_due = Instant::now();
                    ipc_server.sync_render_state(
                        daemon.mode,
                        &daemon.effect_name,
                        &daemon.current.path,
                        daemon.playlist.files.len(),
                    );
                    let _ = reply.send(msg);
                }
            }
        }

        // Recompute playback flags after processing IPC events so pause/resume
        // or media switches take effect on this exact iteration.
        let paused = !daemon.pause_reasons.is_empty();
        let video_playing = !paused && (daemon.current_video.is_some() || daemon.incoming_video.is_some());
        let frame_interval = daemon.frame_interval();

        if pending_final {
            let report = renderer.render_all(daemon.idle_render_params());
            let (pipe_bytes, pipe_frames) = daemon.pipe_stats();
            frame_log.add(report, renderer.reconfigure_count, pipe_bytes, pipe_frames);
            if report.frames > 0 {
                pending_final = false;
            } else {
                std::thread::sleep(Duration::from_millis(5));
            }
            continue;
        }

        // One paced render tick per iteration: video playback pops at most one
        // frame per video interval (exact 1.0x speed via pipe backpressure);
        // transitions step on the configured fps interval. Idle with no live
        // video does zero renders.
        if video_playing {
            let now = Instant::now();
            let uploaded = if daemon.next_video_due().is_some_and(|due| now >= due) {
                daemon.poll_video_frames(&mut renderer, &reaper, now)
            } else {
                false
            };
            let (params, transition_stepped, transition_finished) =
                if daemon.mode == blood_ffi::MODE_TRANSITIONING && now >= next_frame_due {
                    next_frame_due = advance_deadline(next_frame_due, now, frame_interval);
                    let elapsed = daemon.elapsed_ms();
                    if elapsed >= daemon.duration_ms {
                        daemon.mode = blood_ffi::next_mode(daemon.mode, blood_ffi::EVENT_TICK_FINISHED);
                        if let Some(incoming) = daemon.incoming.take() {
                            daemon.current = incoming;
                        }
                        // Landed slot is A: promote the incoming player and reap the old one off-thread.
                        let old_cur = std::mem::replace(&mut daemon.current_video, daemon.incoming_video.take());
                        daemon.retire_video(old_cur, &reaper);
                        daemon.frozen_elapsed_ms = 0;
                        daemon.started = None;
                        renderer.set_images(Some(&daemon.current), Some(&daemon.current));
                        ipc_server.sync_render_state(
                            daemon.mode,
                            &daemon.effect_name,
                            &daemon.current.path,
                            daemon.playlist.files.len(),
                        );
                        (daemon.idle_render_params(), false, true)
                    } else {
                        let progress = blood_ffi::eased_progress(elapsed, daemon.duration_ms);
                        (daemon.render_params(progress, daemon.effect_id), true, false)
                    }
                } else {
                    (video_tick_between_params(&daemon), false, false)
                };
            if should_render_video_tick(uploaded, transition_stepped, transition_finished, resized) {
                let report = renderer.render_all(params);
                let (pipe_bytes, pipe_frames) = daemon.pipe_stats();
                frame_log.add(report, renderer.reconfigure_count, pipe_bytes, pipe_frames);
                if transition_finished || resized {
                    pending_final = report.frames == 0;
                }
            }
        } else if daemon.mode == blood_ffi::MODE_TRANSITIONING {
            if blood_ffi::should_render(daemon.mode, daemon.pause_count) {
                let now = Instant::now();
                if now >= next_frame_due {
                    next_frame_due = advance_deadline(next_frame_due, now, frame_interval);
                    let elapsed = daemon.elapsed_ms();
                    if elapsed >= daemon.duration_ms {
                        daemon.mode = blood_ffi::next_mode(daemon.mode, blood_ffi::EVENT_TICK_FINISHED);
                        if let Some(incoming) = daemon.incoming.take() {
                            daemon.current = incoming;
                        }
                        let old_cur = std::mem::replace(&mut daemon.current_video, daemon.incoming_video.take());
                        daemon.retire_video(old_cur, &reaper);
                        daemon.frozen_elapsed_ms = 0;
                        daemon.started = None;
                        renderer.set_images(Some(&daemon.current), Some(&daemon.current));
                        ipc_server.sync_render_state(
                            daemon.mode,
                            &daemon.effect_name,
                            &daemon.current.path,
                            daemon.playlist.files.len(),
                        );
                        // Final landing: keep pending until a frame is presented.
                        let report = renderer.render_all(daemon.idle_render_params());
                        let (pipe_bytes, pipe_frames) = daemon.pipe_stats();
                        frame_log.add(report, renderer.reconfigure_count, pipe_bytes, pipe_frames);
                        pending_final = report.frames == 0;
                    } else {
                        let progress = blood_ffi::eased_progress(elapsed, daemon.duration_ms);
                        let params = daemon.render_params(progress, daemon.effect_id);
                        let report = renderer.render_all(params);
                        let (pipe_bytes, pipe_frames) = daemon.pipe_stats();
                        frame_log.add(report, renderer.reconfigure_count, pipe_bytes, pipe_frames);
                    }
                }
            }
        } else if resized {
            let report = renderer.render_all(daemon.idle_render_params());
            let (pipe_bytes, pipe_frames) = daemon.pipe_stats();
            frame_log.add(report, renderer.reconfigure_count, pipe_bytes, pipe_frames);
            pending_final = report.frames == 0;
        }
    }
}

/// Advance a periodic deadline without long-term drift and without burst
/// catch-up if the loop woke up more than one interval late (e.g. after pause).
fn advance_deadline(due: Instant, now: Instant, interval: Duration) -> Instant {
    let next = due + interval;
    if next <= now { now + interval } else { next }
}

/// Earliest deadline among up to two optional timers.
fn earliest_due(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// If `now >= *due`, advance `*due` by `interval` (drift-free, no burst) and
/// return true; otherwise leave `*due` untouched and return false.
fn consume_due(due: &mut Instant, now: Instant, interval: Duration) -> bool {
    if now >= *due {
        *due = advance_deadline(*due, now, interval);
        true
    } else {
        false
    }
}

/// Decide whether the video-playing branch needs a GPU render pass this tick.
fn should_render_video_tick(
    uploaded: bool,
    transition_stepped: bool,
    transition_finished: bool,
    resized: bool,
) -> bool {
    uploaded || transition_stepped || transition_finished || resized
}

fn video_tick_between_params(daemon: &Daemon) -> RenderParams {
    if daemon.mode == blood_ffi::MODE_TRANSITIONING {
        daemon.render_params(blood_ffi::eased_progress(daemon.elapsed_ms(), daemon.duration_ms), daemon.effect_id)
    } else {
        daemon.idle_render_params()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_tick_renders_on_transition_landing_even_without_new_video_frame() {
        assert!(should_render_video_tick(false, false, true, false));
        assert!(should_render_video_tick(true, false, false, false));
        assert!(should_render_video_tick(false, true, false, false));
        assert!(should_render_video_tick(false, false, false, true));
        assert!(!should_render_video_tick(false, false, false, false));
        let mut d = Daemon { mode: blood_ffi::MODE_TRANSITIONING, pause_count: 0, pause_reasons: BTreeSet::new(), effect_id: 6, effect_name: "honeycomb".into(), effect_angle_deg: 45.0, wave_scale: [20.0, 20.0], center: [0.5, 0.5], duration_ms: 1000, fps: 30, current: black_image(), current_video: None, incoming: Some(black_image()), incoming_video: None, playlist: Playlist { dir: PathBuf::new(), files: Vec::new(), current: None }, started: None, frozen_elapsed_ms: 500, retired_pipe_bytes: 0, retired_pipe_frames: 0 };
        let p = video_tick_between_params(&d);
        assert_eq!(p.effect, 6);
        assert!(p.progress > 0.0 && p.progress < 1.0);
        d.mode = blood_ffi::MODE_IDLE;
        assert_eq!(video_tick_between_params(&d).progress, 1.0);
    }

    #[test]
    fn frame_log_formats_frame_times_reconfigures_and_pipe_bytes() {
        let mut log = FrameLog::new(true);
        log.record_sample(RenderReport { frames: 2, skipped_timeout: 0, skipped_outdated: 0, skipped_other: 0, reconfigures: 0, elapsed_us: 1_500 });
        log.record_sample(RenderReport { frames: 2, skipped_timeout: 0, skipped_outdated: 1, skipped_other: 0, reconfigures: 1, elapsed_us: 4_500 });
        let line1 = log.format_window(1.0, 3, 6_220_800, 2);
        assert!(line1.contains("frame_ms=min:1.50/avg:3.00/max:4.50"), "got: {line1}");
        assert!(line1.contains("reconfigures=1 total_reconfigures=3"), "got: {line1}");
        assert!(line1.contains("pipe_bytes=6220800 pipe_bytes_total=6220800 pipe_frames_total=2"), "got: {line1}");
        log.record_sample(RenderReport { frames: 2, skipped_timeout: 0, skipped_outdated: 0, skipped_other: 0, reconfigures: 0, elapsed_us: 2_000 });
        let line2 = log.format_window(1.0, 3, 9_331_200, 3);
        assert!(line2.contains("pipe_bytes=3110400 pipe_bytes_total=9331200 pipe_frames_total=3"), "got: {line2}");
    }

    #[test]
    fn advance_deadline_keeps_cadence_without_bursting() {
        let base = Instant::now();
        let interval = Duration::from_millis(33);
        let on_time = advance_deadline(base, base + Duration::from_millis(2), interval);
        assert_eq!(on_time, base + interval);
        let late = base + Duration::from_millis(200);
        let reset = advance_deadline(base, late, interval);
        assert_eq!(reset, late + interval);
    }

    #[test]
    fn mixed_fps_video_players_advance_on_independent_deadlines() {
        let base = Instant::now();
        let interval_24 = Duration::from_secs_f64(1.0 / 24.0);
        let interval_30 = Duration::from_secs_f64(1.0 / 30.0);
        let mut due_24 = base + interval_24;
        let mut due_30 = base + interval_30;
        let now = base + Duration::from_millis(35);
        assert_eq!(earliest_due(Some(due_24), Some(due_30)), Some(due_30));
        let popped_24 = consume_due(&mut due_24, now, interval_24);
        let popped_30 = consume_due(&mut due_30, now, interval_30);
        assert!(!popped_24, "24fps player must not be popped at 35ms");
        assert!(popped_30, "30fps player must be popped at 35ms");
        assert_eq!(due_24, base + interval_24, "24fps deadline must stay unchanged");
        assert_eq!(due_30, base + interval_30 + interval_30, "30fps deadline must advance once");
    }
}

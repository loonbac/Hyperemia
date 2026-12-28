//! Dedicated IPC server thread, self-pipe wake notifier, async media loader,
//! and off-thread VideoSource reaper.
//!
//! Keeps IPC latency `<100ms` (typically `<1ms` for status/duration/fps/pause/
//! resume/list-effects) regardless of Wayland, Vulkan swapchain, or ffmpeg
//! activity on the render loop. All Blood FFI calls stay on the main thread.

use crate::modules::blood_ffi;
use crate::modules::decode_image::{DecodedImage, LoadedSource};
use crate::modules::ipc::{effect_names, parse_command_with_effects, Command};
use crate::modules::video_source::VideoSource;
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::io::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const MAX_CLIENTS: usize = 64;
const MAX_LINE_BYTES: usize = 16 * 1024;
const CLIENT_READ_DEADLINE: Duration = Duration::from_secs(2);
const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_millis(200);
const MAIN_LOOP_MEDIA_TIMEOUT: Duration = Duration::from_secs(2);
const IPC_POLL_MS: i32 = 250;

/// Non-blocking POSIX self-pipe used to wake a `libc::poll` loop immediately.
pub struct WakePipe {
    read_fd: RawFd,
    write_fd: RawFd,
}

impl WakePipe {
    pub fn new() -> Result<Self, String> {
        let mut fds = [0 as libc::c_int; 2];
        let rc = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if rc != 0 {
            return Err(format!("pipe failed: {}", std::io::Error::last_os_error()));
        }
        for &fd in &fds {
            unsafe {
                let fl = libc::fcntl(fd, libc::F_GETFL);
                if fl >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                }
                let fd_fl = libc::fcntl(fd, libc::F_GETFD);
                if fd_fl >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFD, fd_fl | libc::FD_CLOEXEC);
                }
            }
        }
        Ok(Self { read_fd: fds[0], write_fd: fds[1] })
    }

    pub fn read_fd(&self) -> RawFd {
        self.read_fd
    }

    /// Best-effort non-blocking wakeup: if the pipe already holds unread bytes,
    /// EAGAIN is expected and harmless.
    pub fn notify(&self) {
        let byte: [u8; 1] = [1];
        unsafe {
            let _ = libc::write(self.write_fd, byte.as_ptr() as *const libc::c_void, 1);
        }
    }

    /// Drain all queued wake bytes so the fd returns to non-readable.
    pub fn drain(&self) {
        let mut buf = [0u8; 64];
        loop {
            let n = unsafe {
                libc::read(self.read_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
            };
            if n <= 0 {
                break;
            }
        }
    }
}

impl Drop for WakePipe {
    fn drop(&mut self) {
        unsafe {
            let _ = libc::close(self.read_fd);
            let _ = libc::close(self.write_fd);
        }
    }
}

/// Render-loop-owned metadata published to the IPC thread via
/// `IpcServer::sync_render_state`. Never mutated by the IPC thread.
#[derive(Clone, Debug)]
pub struct RenderSnapshot {
    pub mode: u32,
    pub effect_name: String,
    pub image_path: String,
    pub outputs_playlist: usize,
}

/// IPC-thread-owned fast control settings (propagated to the main render loop
/// through `DaemonEvent`). Never mutated by the render loop.
#[derive(Clone, Debug)]
pub struct IpcSettings {
    pub duration_ms: u64,
    pub fps: u32,
    pub pause_reasons: BTreeSet<String>,
    pub load_generation: u64,
}

/// Shared state between the IPC thread and render loop with explicit ownership
/// split: `render` is written only by the main loop (`sync_render_state`),
/// while `ipc` is written only by the IPC thread. Lock is held for nanoseconds
/// only (never across I/O, Wayland, Vulkan, or ffmpeg).
#[derive(Clone, Debug)]
pub struct SharedControl {
    pub render: RenderSnapshot,
    pub ipc: IpcSettings,
}

impl SharedControl {
    pub fn status_line(&self) -> String {
        let paused = if self.ipc.pause_reasons.is_empty() {
            "none".to_string()
        } else {
            self.ipc.pause_reasons.iter().cloned().collect::<Vec<_>>().join(",")
        };
        format!(
            "ok mode={} effect={} image={} duration_ms={} paused={} fps={} outputs_playlist={}",
            if self.render.mode == blood_ffi::MODE_TRANSITIONING { "transitioning" } else { "idle" },
            self.render.effect_name,
            self.render.image_path,
            self.ipc.duration_ms,
            paused,
            self.ipc.fps,
            self.render.outputs_playlist,
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaylistStep {
    Next,
    Prev,
}

/// Atomic handoff state between `hyperemia-loader` and the main loop so a
/// timed-out request can never be applied later after an error was already
/// returned to the client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplyClaim {
    Pending,
    ClaimedByMain,
    TimedOutByLoader,
}

pub fn try_claim_for_main(claim: &Mutex<ApplyClaim>) -> bool {
    match claim.lock() {
        Ok(mut g) if *g == ApplyClaim::Pending => {
            *g = ApplyClaim::ClaimedByMain;
            true
        }
        _ => false,
    }
}

fn try_timeout_by_loader(claim: &Mutex<ApplyClaim>) -> bool {
    match claim.lock() {
        Ok(mut g) if *g == ApplyClaim::Pending => {
            *g = ApplyClaim::TimedOutByLoader;
            true
        }
        _ => false,
    }
}

/// Explicit events delivered from the IPC/loader threads to the main render loop.
pub enum DaemonEvent {
    SetDuration { ms: u64 },
    SetFps { fps: u32 },
    Pause { reason: String },
    Resume { reason: String },
    ResolvePlaylist {
        direction: PlaylistStep,
        claim: Arc<Mutex<ApplyClaim>>,
        reply: SyncSender<Option<PathBuf>>,
    },
    ApplyMedia {
        generation: u64,
        path: PathBuf,
        effect: Option<String>,
        loaded: Box<LoadedSource>,
        first_frame: Box<DecodedImage>,
        claim: Arc<Mutex<ApplyClaim>>,
        reply: SyncSender<String>,
    },
}

enum LoadJob {
    SetPath {
        stream: UnixStream,
        generation: u64,
        path: PathBuf,
        effect: Option<String>,
    },
    StepPlaylist {
        stream: UnixStream,
        generation: u64,
        direction: PlaylistStep,
    },
}

/// Dedicated background thread that drops replaced `VideoSource` instances
/// (`child.kill()` + `child.wait()` + `thread.join()`) so video switches never
/// stall the main render loop.
pub struct MediaReaper {
    tx: Option<Sender<VideoSource>>,
    thread: Option<JoinHandle<()>>,
}

impl MediaReaper {
    pub fn start() -> Result<Self, String> {
        let (tx, rx) = mpsc::channel::<VideoSource>();
        let thread = thread::Builder::new()
            .name("hyperemia-reaper".into())
            .spawn(move || {
                while let Ok(video) = rx.recv() {
                    drop(video);
                }
            })
            .map_err(|e| format!("cannot spawn reaper thread: {e}"))?;
        Ok(Self { tx: Some(tx), thread: Some(thread) })
    }

    pub fn reap(&self, video: VideoSource) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(video);
        }
    }
}

impl Drop for MediaReaper {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Handle owned by the main render loop to poll wakeups, drain IPC events,
/// and publish render-side metadata to `SharedControl`.
pub struct IpcServer {
    main_wake: Arc<WakePipe>,
    event_rx: Option<Receiver<DaemonEvent>>,
    control: Arc<Mutex<SharedControl>>,
    reaper: Arc<MediaReaper>,
    shutdown: Arc<AtomicBool>,
    ipc_wake: Arc<WakePipe>,
    ipc_thread: Option<JoinHandle<()>>,
    loader_thread: Option<JoinHandle<()>>,
}

impl IpcServer {
    pub fn start(
        socket: &Path,
        initial: SharedControl,
        known_effects: Vec<String>,
        reaper: Arc<MediaReaper>,
    ) -> Result<Self, String> {
        if socket.exists() {
            let _ = std::fs::remove_file(socket);
        }
        if let Some(parent) = socket.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let listener = UnixListener::bind(socket)
            .map_err(|e| format!("bind {}: {e}", socket.display()))?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;

        let main_wake = Arc::new(WakePipe::new()?);
        let ipc_wake = Arc::new(WakePipe::new()?);
        let shutdown = Arc::new(AtomicBool::new(false));
        let control = Arc::new(Mutex::new(initial));
        let (event_tx, event_rx) = mpsc::channel::<DaemonEvent>();
        let (load_tx, load_rx) = mpsc::channel::<LoadJob>();

        let loader_control = Arc::clone(&control);
        let loader_event_tx = event_tx.clone();
        let loader_wake = Arc::clone(&main_wake);
        let loader_reaper = Arc::clone(&reaper);
        let loader_shutdown = Arc::clone(&shutdown);
        let loader_thread = thread::Builder::new()
            .name("hyperemia-loader".into())
            .spawn(move || {
                loader_loop(
                    load_rx,
                    loader_shutdown,
                    loader_control,
                    loader_event_tx,
                    loader_wake,
                    loader_reaper,
                );
            })
            .map_err(|e| format!("cannot spawn loader thread: {e}"))?;

        let ipc_control = Arc::clone(&control);
        let ipc_event_tx = event_tx;
        let ipc_main_wake = Arc::clone(&main_wake);
        let ipc_shutdown = Arc::clone(&shutdown);
        let ipc_self_wake = Arc::clone(&ipc_wake);
        let ipc_thread = thread::Builder::new()
            .name("hyperemia-ipc".into())
            .spawn(move || {
                ipc_poll_loop(
                    listener,
                    ipc_self_wake,
                    ipc_shutdown,
                    ipc_control,
                    ipc_event_tx,
                    load_tx,
                    ipc_main_wake,
                    known_effects,
                );
            })
            .map_err(|e| format!("cannot spawn ipc thread: {e}"))?;

        Ok(Self {
            main_wake,
            event_rx: Some(event_rx),
            control,
            reaper,
            shutdown,
            ipc_wake,
            ipc_thread: Some(ipc_thread),
            loader_thread: Some(loader_thread),
        })
    }

    pub fn wake_fd(&self) -> RawFd {
        self.main_wake.read_fd()
    }

    pub fn drain_wake(&self) {
        self.main_wake.drain();
    }

    pub fn try_recv(&self) -> Option<DaemonEvent> {
        self.event_rx.as_ref()?.try_recv().ok()
    }

    pub fn latest_generation(&self) -> u64 {
        read_load_generation(&self.control)
    }

    pub fn sync_render_state(
        &self,
        mode: u32,
        effect_name: &str,
        image_path: &str,
        outputs_playlist: usize,
    ) {
        if let Ok(mut g) = self.control.lock() {
            g.render.mode = mode;
            g.render.effect_name.clear();
            g.render.effect_name.push_str(effect_name);
            g.render.image_path.clear();
            g.render.image_path.push_str(image_path);
            g.render.outputs_playlist = outputs_playlist;
        }
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.ipc_wake.notify();
        // Close the main-loop event channel before joining `loader_thread` so
        // any in-flight `reply_rx.recv_timeout(2s)` wakes immediately with
        // Disconnected instead of stalling daemon exit.
        if let Some(rx) = self.event_rx.take() {
            while let Ok(ev) = rx.try_recv() {
                if let DaemonEvent::ApplyMedia { loaded, .. } = ev {
                    if let LoadedSource::Video(v) = *loaded {
                        self.reaper.reap(v);
                    }
                }
            }
            drop(rx);
        }
        if let Some(t) = self.ipc_thread.take() {
            let _ = t.join();
        }
        if let Some(t) = self.loader_thread.take() {
            let _ = t.join();
        }
    }
}

struct PendingClient {
    stream: UnixStream,
    buf: Vec<u8>,
    connected_at: Instant,
}

#[allow(clippy::too_many_arguments)]
fn ipc_poll_loop(
    listener: UnixListener,
    self_wake: Arc<WakePipe>,
    shutdown: Arc<AtomicBool>,
    control: Arc<Mutex<SharedControl>>,
    event_tx: Sender<DaemonEvent>,
    load_tx: Sender<LoadJob>,
    main_wake: Arc<WakePipe>,
    known_effects: Vec<String>,
) {
    let listener_fd = listener.as_raw_fd();
    let wake_fd = self_wake.read_fd();
    let known_refs: Vec<&str> = known_effects.iter().map(String::as_str).collect();
    let mut clients: Vec<PendingClient> = Vec::new();

    while !shutdown.load(Ordering::Acquire) {
        let mut fds = Vec::with_capacity(2 + clients.len());
        fds.push(libc::pollfd { fd: wake_fd, events: libc::POLLIN, revents: 0 });
        fds.push(libc::pollfd { fd: listener_fd, events: libc::POLLIN, revents: 0 });
        for c in &clients {
            fds.push(libc::pollfd { fd: c.stream.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }

        let _ = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, IPC_POLL_MS) };
        if fds[0].revents & libc::POLLIN != 0 {
            self_wake.drain();
        }
        if shutdown.load(Ordering::Acquire) {
            break;
        }

        // Accept all pending connections without blocking.
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    if clients.len() >= MAX_CLIENTS {
                        write_reply_and_close(stream, "error: too many concurrent ipc clients");
                        continue;
                    }
                    let _ = stream.set_nonblocking(true);
                    clients.push(PendingClient {
                        stream,
                        buf: Vec::with_capacity(256),
                        connected_at: Instant::now(),
                    });
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }

        let now = Instant::now();
        let mut next_clients = Vec::with_capacity(clients.len());
        for mut client in clients {
            let mut chunk = [0u8; 4096];
            let mut closed = false;
            loop {
                match client.stream.read(&mut chunk) {
                    Ok(0) => {
                        closed = true;
                        break;
                    }
                    Ok(n) => {
                        let remaining = MAX_LINE_BYTES.saturating_sub(client.buf.len());
                        let take = n.min(remaining);
                        client.buf.extend_from_slice(&chunk[..take]);
                        if client.buf.contains(&b'\n') || client.buf.len() >= MAX_LINE_BYTES {
                            break;
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => {
                        closed = true;
                        break;
                    }
                }
            }

            if let Some(pos) = client.buf.iter().position(|&b| b == b'\n') {
                let line = String::from_utf8_lossy(&client.buf[..pos]).trim().to_string();
                dispatch_client_line(
                    client.stream,
                    &line,
                    &known_refs,
                    &control,
                    &event_tx,
                    &load_tx,
                    &main_wake,
                );
            } else if client.buf.len() >= MAX_LINE_BYTES {
                write_reply_and_close(client.stream, "error: command too long");
            } else if closed {
                if !client.buf.is_empty() {
                    let line = String::from_utf8_lossy(&client.buf).trim().to_string();
                    if !line.is_empty() {
                        dispatch_client_line(
                            client.stream,
                            &line,
                            &known_refs,
                            &control,
                            &event_tx,
                            &load_tx,
                            &main_wake,
                        );
                    }
                }
            } else if now.saturating_duration_since(client.connected_at) >= CLIENT_READ_DEADLINE {
                write_reply_and_close(client.stream, "error: ipc read timeout");
            } else {
                next_clients.push(client);
            }
        }
        clients = next_clients;
    }
}

fn dispatch_client_line(
    stream: UnixStream,
    line: &str,
    known_effects: &[&str],
    control: &Arc<Mutex<SharedControl>>,
    event_tx: &Sender<DaemonEvent>,
    load_tx: &Sender<LoadJob>,
    main_wake: &Arc<WakePipe>,
) {
    let cmd = match parse_command_with_effects(line, known_effects) {
        Ok(c) => c,
        Err(e) => {
            write_reply_and_close(stream, &format!("error: {e}"));
            return;
        }
    };

    match cmd {
        Command::ListEffects => {
            let mut names = effect_names();
            names.push("random");
            write_reply_and_close(stream, &format!("ok {}", names.join(" ")));
        }
        Command::Status => {
            let reply = control
                .lock()
                .map(|g| g.status_line())
                .unwrap_or_else(|_| "error: control state poisoned".into());
            write_reply_and_close(stream, &reply);
        }
        Command::Duration { ms } => {
            if let Ok(mut g) = control.lock() {
                g.ipc.duration_ms = ms;
            }
            let _ = event_tx.send(DaemonEvent::SetDuration { ms });
            main_wake.notify();
            write_reply_and_close(stream, &format!("ok duration_ms={ms}"));
        }
        Command::Fps { fps } => {
            if let Ok(mut g) = control.lock() {
                g.ipc.fps = fps;
            }
            let _ = event_tx.send(DaemonEvent::SetFps { fps });
            main_wake.notify();
            write_reply_and_close(stream, &format!("ok fps={fps}"));
        }
        Command::Pause { reason } => {
            let (inserted, count) = match control.lock() {
                Ok(mut g) => {
                    let ins = g.ipc.pause_reasons.insert(reason.clone());
                    (ins, g.ipc.pause_reasons.len())
                }
                Err(_) => {
                    write_reply_and_close(stream, "error: control state poisoned");
                    return;
                }
            };
            if inserted {
                let _ = event_tx.send(DaemonEvent::Pause { reason });
                main_wake.notify();
            }
            write_reply_and_close(stream, &format!("ok paused ({count})"));
        }
        Command::Resume { reason } => {
            let (removed, count) = match control.lock() {
                Ok(mut g) => {
                    let rem = g.ipc.pause_reasons.remove(&reason);
                    (rem, g.ipc.pause_reasons.len())
                }
                Err(_) => {
                    write_reply_and_close(stream, "error: control state poisoned");
                    return;
                }
            };
            if removed {
                let _ = event_tx.send(DaemonEvent::Resume { reason });
                main_wake.notify();
            }
            write_reply_and_close(stream, &format!("ok resumed ({count})"));
        }
        Command::Set { path, effect } => {
            let target = PathBuf::from(&path);
            let generation = next_generation(control);
            if load_tx.send(LoadJob::SetPath { stream, generation, path: target, effect }).is_err() {
                // Daemon shutting down; stream was moved and drops cleanly.
            }
        }
        Command::Next | Command::Prev => {
            let direction = if matches!(cmd, Command::Next) {
                PlaylistStep::Next
            } else {
                PlaylistStep::Prev
            };
            let generation = next_generation(control);
            let _ = load_tx.send(LoadJob::StepPlaylist { stream, generation, direction });
        }
    }
}

fn next_generation(control: &Mutex<SharedControl>) -> u64 {
    match control.lock() {
        Ok(mut g) => {
            g.ipc.load_generation = g.ipc.load_generation.wrapping_add(1).max(1);
            g.ipc.load_generation
        }
        Err(_) => 1,
    }
}

fn read_load_generation(control: &Mutex<SharedControl>) -> u64 {
    control.lock().map(|g| g.ipc.load_generation).unwrap_or(0)
}

fn loader_loop(
    rx: Receiver<LoadJob>,
    shutdown: Arc<AtomicBool>,
    control: Arc<Mutex<SharedControl>>,
    event_tx: Sender<DaemonEvent>,
    main_wake: Arc<WakePipe>,
    reaper: Arc<MediaReaper>,
) {
    while let Ok(job) = rx.recv() {
        if shutdown.load(Ordering::Acquire) {
            let stream = match job {
                LoadJob::SetPath { stream, .. } | LoadJob::StepPlaylist { stream, .. } => stream,
            };
            write_reply_and_close(stream, "error: daemon shutting down");
            continue;
        }
        let (stream, generation, path, effect) = match job {
            LoadJob::SetPath { stream, generation, path, effect } => {
                (stream, generation, path, effect)
            }
            LoadJob::StepPlaylist { stream, generation, direction } => {
                if generation < read_load_generation(&control) {
                    write_reply_and_close(stream, "error: superseded by newer command");
                    continue;
                }
                let claim = Arc::new(Mutex::new(ApplyClaim::Pending));
                let (reply_tx, reply_rx) = mpsc::sync_channel::<Option<PathBuf>>(1);
                if event_tx
                    .send(DaemonEvent::ResolvePlaylist {
                        direction,
                        claim: Arc::clone(&claim),
                        reply: reply_tx,
                    })
                    .is_err()
                {
                    write_reply_and_close(stream, "error: daemon shutting down");
                    continue;
                }
                main_wake.notify();
                let resolved = match reply_rx.recv_timeout(MAIN_LOOP_MEDIA_TIMEOUT) {
                    Ok(opt) => Ok(opt),
                    Err(RecvTimeoutError::Timeout) if try_timeout_by_loader(&claim) => {
                        Err("error: daemon busy resolving playlist")
                    }
                    Err(RecvTimeoutError::Timeout) => {
                        reply_rx.recv().map_err(|_| "error: daemon shutting down")
                    }
                    Err(RecvTimeoutError::Disconnected) => Err("error: daemon shutting down"),
                };
                match resolved {
                    Ok(Some(p)) => (stream, generation, p, None),
                    Ok(None) => {
                        write_reply_and_close(stream, "error: empty playlist");
                        continue;
                    }
                    Err(msg) => {
                        write_reply_and_close(stream, msg);
                        continue;
                    }
                }
            }
        };

        if shutdown.load(Ordering::Acquire) {
            write_reply_and_close(stream, "error: daemon shutting down");
            continue;
        }
        if generation < read_load_generation(&control) {
            write_reply_and_close(stream, "error: superseded by newer command");
            continue;
        }

        let (loaded, first_frame) = match LoadedSource::open_with_frame(&path) {
            Ok(pair) => pair,
            Err(e) => {
                write_reply_and_close(stream, &format!("error: {e}"));
                continue;
            }
        };

        if shutdown.load(Ordering::Acquire) {
            if let LoadedSource::Video(v) = loaded {
                reaper.reap(v);
            }
            write_reply_and_close(stream, "error: daemon shutting down");
            continue;
        }
        if generation < read_load_generation(&control) {
            if let LoadedSource::Video(v) = loaded {
                reaper.reap(v);
            }
            write_reply_and_close(stream, "error: superseded by newer command");
            continue;
        }

        let claim = Arc::new(Mutex::new(ApplyClaim::Pending));
        let (reply_tx, reply_rx) = mpsc::sync_channel::<String>(1);
        if let Err(err) = event_tx.send(DaemonEvent::ApplyMedia {
            generation,
            path,
            effect,
            loaded: Box::new(loaded),
            first_frame: Box::new(first_frame),
            claim: Arc::clone(&claim),
            reply: reply_tx,
        }) {
            if let DaemonEvent::ApplyMedia { loaded, .. } = err.0 {
                if let LoadedSource::Video(v) = *loaded {
                    reaper.reap(v);
                }
            }
            write_reply_and_close(stream, "error: daemon shutting down");
            continue;
        }
        main_wake.notify();

        let reply = match reply_rx.recv_timeout(MAIN_LOOP_MEDIA_TIMEOUT) {
            Ok(msg) => msg,
            Err(RecvTimeoutError::Timeout) if try_timeout_by_loader(&claim) => {
                "error: daemon busy applying media".into()
            }
            Err(RecvTimeoutError::Timeout) => {
                reply_rx.recv().unwrap_or_else(|_| "error: daemon shutting down".into())
            }
            Err(RecvTimeoutError::Disconnected) => "error: daemon shutting down".into(),
        };
        write_reply_and_close(stream, &reply);
    }
}

fn write_reply_and_close(mut stream: UnixStream, reply: &str) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_write_timeout(Some(CLIENT_WRITE_TIMEOUT));
    let _ = stream.write_all(format!("{reply}\n").as_bytes());
    let _ = stream.shutdown(Shutdown::Both);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_socket(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("hyperemia-ipc-test-{}-{name}.sock", std::process::id()))
    }

    fn send_cmd(sock: &Path, line: &str) -> (String, Duration) {
        let t0 = Instant::now();
        let mut s = UnixStream::connect(sock).expect("connect ipc socket");
        s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        s.write_all(format!("{line}\n").as_bytes()).unwrap();
        let _ = s.shutdown(Shutdown::Write);
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        (out.trim_end().to_string(), t0.elapsed())
    }

    fn base_control() -> SharedControl {
        SharedControl {
            render: RenderSnapshot {
                mode: blood_ffi::MODE_IDLE,
                effect_name: "fade".into(),
                image_path: "/tmp/test.mp4".into(),
                outputs_playlist: 5,
            },
            ipc: IpcSettings {
                duration_ms: 1500,
                fps: 30,
                pause_reasons: BTreeSet::new(),
                load_generation: 0,
            },
        }
    }

    fn start_test_server(sock: &Path) -> IpcServer {
        let effects: Vec<String> = effect_names().into_iter().map(String::from).collect();
        let reaper = Arc::new(MediaReaper::start().expect("start reaper"));
        IpcServer::start(sock, base_control(), effects, reaper).expect("start ipc server")
    }

    #[test]
    fn fast_ipc_commands_respond_under_100ms_even_when_main_loop_is_stalled() {
        let sock = test_socket("fast");
        let server = start_test_server(&sock);

        // Deliberately DO NOT drain `server.try_recv()` (simulating a blocked
        // render loop): fast commands must still reply well under 100ms.
        let (st, dt_st) = send_cmd(&sock, "status");
        assert!(st.starts_with("ok mode=idle effect=fade image=/tmp/test.mp4 duration_ms=1500"));
        assert!(dt_st < Duration::from_millis(100), "status took {dt_st:?}");

        let (dur, dt_dur) = send_cmd(&sock, "duration 2500");
        assert_eq!(dur, "ok duration_ms=2500");
        assert!(dt_dur < Duration::from_millis(100), "duration took {dt_dur:?}");

        let (fps, dt_fps) = send_cmd(&sock, "fps 60");
        assert_eq!(fps, "ok fps=60");
        assert!(dt_fps < Duration::from_millis(100), "fps took {dt_fps:?}");

        let (p1, dt_p1) = send_cmd(&sock, "pause lock");
        assert_eq!(p1, "ok paused (1)");
        assert!(dt_p1 < Duration::from_millis(100));

        let (st2, dt_st2) = send_cmd(&sock, "status");
        assert!(st2.contains("duration_ms=2500"));
        assert!(st2.contains("fps=60"));
        assert!(st2.contains("paused=lock"));
        assert!(dt_st2 < Duration::from_millis(100));

        let (r1, dt_r1) = send_cmd(&sock, "resume lock");
        assert_eq!(r1, "ok resumed (0)");
        assert!(dt_r1 < Duration::from_millis(100));

        let (le, dt_le) = send_cmd(&sock, "list-effects");
        assert!(le.starts_with("ok fade ") && le.ends_with(" random"));
        assert!(dt_le < Duration::from_millis(100));

        // Verify main loop received the queued events and wake pipe became readable.
        let mut pfd = libc::pollfd { fd: server.wake_fd(), events: libc::POLLIN, revents: 0 };
        let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
        assert!(rc > 0 && (pfd.revents & libc::POLLIN) != 0, "wake pipe must signal main loop");
        server.drain_wake();

        let mut events = Vec::new();
        while let Some(ev) = server.try_recv() {
            events.push(ev);
        }
        assert_eq!(events.len(), 4, "expected duration, fps, pause, resume events");

        drop(server);
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn half_open_client_never_blocks_other_ipc_clients() {
        let sock = test_socket("halfopen");
        let server = start_test_server(&sock);

        // Open a client that connects and never writes a newline.
        let _stalled = UnixStream::connect(&sock).expect("connect stalled client");

        // Subsequent status/duration requests must still complete in <100ms.
        let (st, dt) = send_cmd(&sock, "status");
        assert!(st.starts_with("ok mode=idle"));
        assert!(dt < Duration::from_millis(100), "stalled client slowed status to {dt:?}");

        drop(server);
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn apply_claim_is_mutually_exclusive_between_timeout_and_main() {
        let c1 = Mutex::new(ApplyClaim::Pending);
        assert!(try_timeout_by_loader(&c1));
        assert!(!try_claim_for_main(&c1), "timed-out request must never be claimed by main");

        let c2 = Mutex::new(ApplyClaim::Pending);
        assert!(try_claim_for_main(&c2));
        assert!(!try_timeout_by_loader(&c2), "claimed request must not be timed out by loader");
    }

    #[test]
    fn set_preserves_decoder_diagnostics_instead_of_generic_preflight() {
        let sock = test_socket("diag");
        let server = start_test_server(&sock);

        let (reply, _) = send_cmd(&sock, "set /tmp/does-not-exist-hyperemia.txt fade");
        assert!(reply.starts_with("error:"), "expected error prefix, got: {reply}");
        assert!(reply.contains("unsupported file type"), "expected decoder diagnostic, got: {reply}");

        drop(server);
        let _ = std::fs::remove_file(&sock);
    }

    #[test]
    fn drop_aborts_in_flight_and_queued_loader_jobs_without_waiting_for_timeout() {
        let sock = test_socket("shutdown");
        let server = start_test_server(&sock);

        // Queue several `next` requests with no main loop consuming events so
        // the loader blocks on `ResolvePlaylist` reply_rx.recv_timeout(2s).
        let mut clients = Vec::new();
        for _ in 0..3 {
            let mut s = UnixStream::connect(&sock).expect("connect ipc socket");
            s.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            s.write_all(b"next\n").unwrap();
            let _ = s.shutdown(Shutdown::Write);
            clients.push(s);
        }
        // Wait on observable readiness: all 3 `next` jobs queued (generation==3)
        // and the loader signaled `wake_fd` after sending `ResolvePlaylist`.
        let ready_deadline = Instant::now() + Duration::from_secs(1);
        while server.latest_generation() < 3 && Instant::now() < ready_deadline {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(server.latest_generation(), 3, "all 3 next jobs should be queued");
        let mut pfd = libc::pollfd { fd: server.wake_fd(), events: libc::POLLIN, revents: 0 };
        let rc = unsafe { libc::poll(&mut pfd, 1, 500) };
        assert!(rc > 0 && (pfd.revents & libc::POLLIN) != 0, "loader should have queued ResolvePlaylist");

        // Dropping IpcServer must close event_rx + signal shutdown so drop
        // returns well under the 2000ms MAIN_LOOP_MEDIA_TIMEOUT (6000ms for 3 jobs).
        let t0 = Instant::now();
        drop(server);
        let elapsed = t0.elapsed();
        assert!(
            elapsed < Duration::from_millis(1500),
            "IpcServer::drop stalled for {elapsed:?} waiting on queued loader jobs"
        );

        for mut s in clients {
            let mut out = String::new();
            let _ = s.read_to_string(&mut out);
            let trimmed = out.trim();
            assert!(
                trimmed.starts_with("error:"),
                "queued client during shutdown must get error reply, got: {trimmed:?}"
            );
        }
        let _ = std::fs::remove_file(&sock);
    }
}

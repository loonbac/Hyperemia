//! Video wallpapers through an ffmpeg rawvideo pipe.
//!
//! `ffprobe` gives dimensions/fps; a bounded `sync_channel(2)` carries NV12
//! frames (one luma plane + one interleaved chroma plane, BT.709 limited
//! range) from a reader thread so the render loop never blocks on the pipe.
//! Explicit backend fallback (`Cuda -> Vaapi -> Software`) gives GPU decode
//! where supported (with GPU `scale_cuda` for >1080p inputs) and clean
//! software fallback for codecs without HW decode (e.g. GIF) or non-NVIDIA
//! hosts, without crashing on `hwdownload` or `-hwaccel auto` probing.

use crate::modules::decode_image::{DecodedImage, Nv12Color, PixelData};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Maximum bytes retained from ffmpeg stderr for failure diagnostics (drained
/// continuously so a chatty stderr never fills the 64 KiB OS pipe and stalls ffmpeg).
const STDERR_TAIL_CAP: usize = 4096;

/// Maximum longest side after scaling (yuv420/nv12 output is kept even-sized).
pub const MAX_LONG_SIDE: u32 = 1920;
/// Maximum playback fps fed to the renderer.
pub const TARGET_FPS: u32 = 30;
/// Fallback when ffprobe reports `0/0` (unknown frame rate).
const DEFAULT_PARSE_FPS: f64 = 30.0;
/// How long software decode waits for the first video frame before failing.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounded wait for a hardware decode backend before falling back to the next backend.
const HW_FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);
/// Bounded frame queue depth (backpressure freezes decoding while paused).
const QUEUE_CAP: usize = 2;
/// Buffer recycle pool depth (queue + in-flight reader + held daemon slot).
const RECYCLE_CAP: usize = QUEUE_CAP + 2;
/// Default DRM render node used for VAAPI hardware decode.
const VAAPI_DEVICE: &str = "/dev/dri/renderD128";

/// Explicit decode backend order: fastest GPU decode first, guaranteed
/// software fallback last.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeBackend {
    Cuda,
    Vaapi,
    Software,
}

pub const BACKEND_ORDER: [DecodeBackend; 3] = [
    DecodeBackend::Cuda,
    DecodeBackend::Vaapi,
    DecodeBackend::Software,
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoProbe {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

/// Resolve NV12 matrix/range emitted by ffmpeg (RGB/GIF -> BT.601 limited).
pub fn resolve_nv12_color(width: u32, height: u32, pix_fmt: &str, color_space: &str, color_range: &str) -> Nv12Color {
    let f = pix_fmt.trim().to_ascii_lowercase();
    if ["rgb", "bgr", "argb", "abgr", "gbr", "gray"].iter().any(|p| f.starts_with(p)) || f == "pal8" {
        return Nv12Color::Bt601Limited;
    }
    let full = matches!(color_range.trim().to_ascii_lowercase().as_str(), "pc" | "jpeg") || f.starts_with("yuvj");
    match color_space.trim().to_ascii_lowercase().as_str() {
        "bt709" => if full { Nv12Color::Bt709Full } else { Nv12Color::Bt709Limited },
        "smpte170m" | "bt470bg" | "fcc" | "bt470m" => if full { Nv12Color::Bt601Full } else { Nv12Color::Bt601Limited },
        "bt2020nc" | "bt2020c" => if full { Nv12Color::Bt2020Full } else { Nv12Color::Bt2020Limited },
        _ if width >= 1280 || height >= 720 => if full { Nv12Color::Bt709Full } else { Nv12Color::Bt709Limited },
        _ => if full { Nv12Color::Bt601Full } else { Nv12Color::Bt601Limited },
    }
}

/// Parse `ffprobe -of default=noprint_wrappers=1` stream metadata.
pub fn parse_ffprobe_kv(text: &str) -> Result<(VideoProbe, Nv12Color), String> {
    let (mut w, mut h, mut avg, mut real, mut fmt, mut sp, mut rng) = ("", "", "0/0", "0/0", "", "", "");
    for (k, v) in text.lines().filter_map(|l| l.split_once('=')) {
        match k.trim() {
            "width" => w = v.trim(), "height" => h = v.trim(), "avg_frame_rate" => avg = v.trim(),
            "r_frame_rate" => real = v.trim(), "pix_fmt" => fmt = v.trim(), "color_space" => sp = v.trim(),
            "color_range" => rng = v.trim(), _ => {}
        }
    }
    let probe = parse_ffprobe_csv(&format!("{w},{h},{avg},{real}"))?;
    Ok((probe, resolve_nv12_color(probe.width, probe.height, fmt, sp, rng)))
}

/// Resolve the ffmpeg binary: explicit env override, then PATH, then NixOS
/// system profile (so a packaged binary works without system PATH).
pub fn resolve_ffmpeg() -> String {
    resolve_tool("HYPEREMIA_FFMPEG", "ffmpeg")
}

pub fn resolve_ffprobe() -> String {
    resolve_tool("HYPEREMIA_FFPROBE", "ffprobe")
}

fn resolve_tool(env_key: &str, name: &str) -> String {
    if let Ok(p) = std::env::var(env_key) {
        if !p.trim().is_empty() {
            return p;
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let cand = dir.join(name);
            if cand.is_file() {
                return cand.display().to_string();
            }
        }
    }
    format!("/run/current-system/sw/bin/{name}")
}

/// Parse `ffprobe -of csv=p=0` output for `width,height,avg_frame_rate,r_frame_rate`.
pub fn parse_ffprobe_csv(text: &str) -> Result<VideoProbe, String> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .ok_or_else(|| "ffprobe produced no stream data".to_string())?;
    let fields: Vec<&str> = line.split(',').map(str::trim).collect();
    if fields.len() < 2 {
        return Err(format!("malformed ffprobe output: {line:?}"));
    }
    let width: u32 = fields[0]
        .parse()
        .map_err(|_| format!("malformed ffprobe width: {}", fields[0]))?;
    let height: u32 = fields[1]
        .parse()
        .map_err(|_| format!("malformed ffprobe height: {}", fields[1]))?;
    if width == 0 || height == 0 {
        return Err(format!("invalid video dimensions: {width}x{height}"));
    }
    let parse_rate = |raw: &str| -> Option<f64> {
        let raw = raw.trim();
        if raw.is_empty() {
            return None;
        }
        let (num, den) = match raw.split_once('/') {
            Some((n, d)) => (n, d),
            None => (raw, "1"),
        };
        let n: f64 = num.trim().parse().ok()?;
        let d: f64 = den.trim().parse().ok()?;
        if n <= 0.0 || d <= 0.0 {
            return None;
        }
        let v = n / d;
        if v.is_finite() && v > 0.0 { Some(v) } else { None }
    };
    // avg_frame_rate first (field 2), then r_frame_rate (field 3); 0/0 falls back to 30.
    let avg = fields.get(2).and_then(|s| parse_rate(s));
    let real = fields.get(3).and_then(|s| parse_rate(s));
    let fps = avg.or(real).unwrap_or(DEFAULT_PARSE_FPS);
    Ok(VideoProbe { width, height, fps })
}

/// Effective playback fps for a probed video: preserve lower native rates
/// (e.g. 24fps anime) without duplicating frames, cap higher rates to `TARGET_FPS`.
pub fn effective_fps(probed_fps: f64) -> f64 {
    if !probed_fps.is_finite() || probed_fps <= 0.0 {
        return DEFAULT_PARSE_FPS;
    }
    probed_fps.clamp(1.0, TARGET_FPS as f64)
}

fn format_fps_filter(fps: f64) -> String {
    let rounded = fps.round();
    if (fps - rounded).abs() < 1e-3 {
        format!("fps={}", rounded as u32)
    } else {
        format!("fps={fps:.3}")
    }
}

/// Build the ffmpeg argv for a probed video and explicit decode backend.
///
/// Measured on nixos-pc (`Winter Miku.mp4`, 1920x1080 h264 60fps bt709 tv,
/// paced 30fps consumer, ffmpeg 9.1 from the flake):
/// - `DecodeBackend::Cuda`: 6.6% CPU, ~397 MiB RSS; drops excess frames on GPU
///   with `fps=30`, scales oversized (>1920) videos on GPU via `scale_cuda`
///   before `hwdownload,format=nv12`.
/// - `DecodeBackend::Vaapi`: 7.9% CPU on NVIDIA and native HW decode on
///   Intel/AMD hosts; downloads to NV12 before optional software `scale`.
/// - `DecodeBackend::Software`: ~26.8% CPU; no `-hwaccel` and no `hwdownload`,
///   guaranteeing playback for GIFs, unsupported codecs, and CPU-only hosts.
///
/// `-pix_fmt nv12` emits NV12 (Y plane then interleaved UV), which the renderer
/// samples as two R8/Rg8 textures and converts BT.709-limited to sRGB in the
/// shader.
pub fn build_ffmpeg_args(path: &Path, probe: &VideoProbe, backend: DecodeBackend) -> Vec<String> {
    let (width, height) = scale_dims(probe.width, probe.height, MAX_LONG_SIDE);
    let needs_scale = width != probe.width || height != probe.height;
    let fps_filter = format_fps_filter(effective_fps(probe.fps));

    let mut args: Vec<String> = vec!["-v".into(), "error".into()];
    let mut filters: Vec<String> = vec![fps_filter];

    match backend {
        DecodeBackend::Cuda => {
            args.extend([
                "-hwaccel".into(),
                "cuda".into(),
                "-hwaccel_output_format".into(),
                "cuda".into(),
            ]);
            if needs_scale {
                filters.push(format!("scale_cuda={width}:{height}"));
            }
            filters.push("hwdownload".into());
            filters.push("format=nv12".into());
        }
        DecodeBackend::Vaapi => {
            args.extend([
                "-vaapi_device".into(),
                VAAPI_DEVICE.into(),
                "-hwaccel".into(),
                "vaapi".into(),
                "-hwaccel_output_format".into(),
                "vaapi".into(),
            ]);
            filters.push("hwdownload".into());
            filters.push("format=nv12".into());
            if needs_scale {
                filters.push(format!("scale={width}:{height}"));
            }
        }
        DecodeBackend::Software => {
            if needs_scale {
                filters.push(format!("scale={width}:{height}"));
            }
            filters.push("format=nv12".into());
        }
    }

    args.extend([
        "-stream_loop".into(),
        "-1".into(),
        "-i".into(),
        path.display().to_string(),
        "-an".into(),
        "-vf".into(),
        filters.join(","),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "nv12".into(),
        "pipe:1".into(),
    ]);
    args
}

/// Scale dimensions so the longest side is <= `max_side`, preserving aspect
/// ratio, with even width/height for rgba/yuv420 safety and >=2.
pub fn scale_dims(width: u32, height: u32, max_side: u32) -> (u32, u32) {
    let (w, h) = (width.max(1) as f64, height.max(1) as f64);
    let longest = w.max(h);
    let factor = if longest > max_side as f64 { max_side as f64 / longest } else { 1.0 };
    let even = |v: f64| -> u32 {
        let rounded = (v * factor).round() as u32;
        let even = if rounded >= 2 { rounded & !1 } else { 2 };
        even.max(2)
    };
    (even(w), even(h))
}

struct ReaderState {
    child: Option<Child>,
    thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
}

/// Bounded ring-like tail of ffmpeg stderr bytes so continuous draining never
/// grows unboundedly in memory while preserving recent diagnostic context.
struct StderrTail {
    buf: Vec<u8>,
}

impl StderrTail {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    fn push(&mut self, chunk: &[u8]) {
        if chunk.len() >= STDERR_TAIL_CAP {
            self.buf.clear();
            self.buf.extend_from_slice(&chunk[chunk.len() - STDERR_TAIL_CAP..]);
            return;
        }
        let excess = (self.buf.len() + chunk.len()).saturating_sub(STDERR_TAIL_CAP);
        if excess > 0 {
            self.buf.drain(..excess);
        }
        self.buf.extend_from_slice(chunk);
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.buf).trim().to_string()
    }
}

fn drain_stderr_loop(mut r: impl Read, tail: Arc<Mutex<StderrTail>>) {
    let mut tmp = [0u8; 1024];
    loop {
        match r.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                if let Ok(mut g) = tail.lock() {
                    g.push(&tmp[..n]);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

enum OpenFailure {
    /// Backend could not decode this input (exited or HW driver timed out) -> try next backend.
    TryNextBackend(String),
    /// Fatal setup failure or final-backend timeout -> abort without trying further backends.
    Fatal(String),
}

fn first_frame_timeout(backend: DecodeBackend) -> Duration {
    match backend {
        DecodeBackend::Cuda | DecodeBackend::Vaapi => HW_FIRST_FRAME_TIMEOUT,
        DecodeBackend::Software => FIRST_FRAME_TIMEOUT,
    }
}

fn timeout_failure(backend: DecodeBackend, path: &Path) -> OpenFailure {
    let msg = format!("timed out waiting for first frame ({backend:?}) from {}", path.display());
    match backend {
        DecodeBackend::Cuda | DecodeBackend::Vaapi => OpenFailure::TryNextBackend(msg),
        DecodeBackend::Software => OpenFailure::Fatal(msg),
    }
}

/// Live video player: owns the ffmpeg child, bounded frame channel, and
/// zero-allocation NV12 buffer recycle channel.
pub struct VideoSource {
    path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    frame_size: usize,
    rx: Option<Receiver<DecodedImage>>,
    recycle_tx: SyncSender<Vec<u8>>,
    state: ReaderState,
    reader_done: Arc<AtomicBool>,
    pipe_bytes: Arc<AtomicU64>,
    pipe_frames: Arc<AtomicU64>,
}

impl VideoSource {
    /// Probe the file, select the first working decode backend (`Cuda -> Vaapi
    /// -> Software`), and return the live source together with its first frame.
    pub fn open_with_first_frame(path: &Path) -> Result<(VideoSource, DecodedImage), String> {
        let (probe, color) = probe_video(path)?;
        let debug = std::env::var("HYPEREMIA_DEBUG").ok().as_deref() == Some("1");
        let mut last_err = String::new();
        for backend in BACKEND_ORDER {
            match Self::spawn_and_await_first(path, &probe, color, backend) {
                Ok(pair) => {
                    if debug {
                        eprintln!(
                            "hyperemia[debug] video opened {} with backend={backend:?} fps={:.2}",
                            path.display(),
                            pair.0.fps
                        );
                    }
                    return Ok(pair);
                }
                Err(OpenFailure::TryNextBackend(err)) => {
                    if debug {
                        eprintln!("hyperemia[debug] video backend={backend:?} failed ({err}); trying next");
                    }
                    last_err = err;
                }
                Err(OpenFailure::Fatal(err)) => return Err(err),
            }
        }
        Err(last_err)
    }

    fn spawn_and_await_first(
        path: &Path,
        probe: &VideoProbe,
        color: Nv12Color,
        backend: DecodeBackend,
    ) -> Result<(VideoSource, DecodedImage), OpenFailure> {
        let (width, height) = scale_dims(probe.width, probe.height, MAX_LONG_SIDE);
        let playback_fps = effective_fps(probe.fps);
        let ffmpeg = resolve_ffmpeg();
        let args = build_ffmpeg_args(path, probe, backend);
        let mut cmd = Command::new(&ffmpeg);
        cmd.args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null());
        let mut child = cmd
            .spawn()
            .map_err(|e| OpenFailure::Fatal(format!("cannot spawn ffmpeg ({ffmpeg}): {e}")))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| OpenFailure::Fatal("ffmpeg stdout unavailable".to_string()))?;
        let stderr = child.stderr.take();
        let stderr_tail = Arc::new(Mutex::new(StderrTail::new()));
        let stderr_thread = if let Some(se) = stderr {
            let tail_clone = Arc::clone(&stderr_tail);
            Some(
                std::thread::Builder::new()
                    .name("hyperemia-ffmpeg-stderr".into())
                    .spawn(move || drain_stderr_loop(se, tail_clone))
                    .map_err(|e| OpenFailure::Fatal(format!("cannot spawn stderr drainer: {e}")))?,
            )
        } else {
            None
        };
        let (tx, rx) = mpsc::sync_channel::<DecodedImage>(QUEUE_CAP);
        let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(RECYCLE_CAP);
        let frame_size = nv12_frame_size(width, height);
        let label = path.display().to_string();
        let reader_label = label.clone();
        let reader_done = Arc::new(AtomicBool::new(false));
        let done_flag = Arc::clone(&reader_done);
        let pipe_bytes = Arc::new(AtomicU64::new(0));
        let pipe_frames = Arc::new(AtomicU64::new(0));
        let reader_bytes = Arc::clone(&pipe_bytes);
        let reader_frames = Arc::clone(&pipe_frames);
        let thread = std::thread::Builder::new()
            .name("hyperemia-video-reader".into())
            .spawn(move || {
                reader_loop(
                    stdout,
                    stderr_tail,
                    tx,
                    recycle_rx,
                    width,
                    height,
                    frame_size,
                    color,
                    reader_label,
                    reader_bytes,
                    reader_frames,
                );
                done_flag.store(true, Ordering::Release);
            })
            .map_err(|e| OpenFailure::Fatal(format!("cannot spawn video reader: {e}")))?;
        let source = VideoSource {
            path: path.to_path_buf(),
            width,
            height,
            fps: playback_fps,
            frame_size,
            rx: Some(rx),
            recycle_tx,
            state: ReaderState { child: Some(child), thread: Some(thread), stderr_thread },
            reader_done,
            pipe_bytes,
            pipe_frames,
        };
        let first = match source.rx.as_ref().unwrap().recv_timeout(first_frame_timeout(backend)) {
            Ok(frame) => frame,
            Err(RecvTimeoutError::Timeout) => return Err(timeout_failure(backend, &source.path)),
            Err(RecvTimeoutError::Disconnected) => {
                return Err(OpenFailure::TryNextBackend(format!(
                    "ffmpeg ({backend:?}) exited before decoding a frame from {}",
                    source.path.display()
                )));
            }
        };
        Ok((source, first))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Wall-clock interval between consecutive decoded frames for 1.0x playback.
    pub fn frame_interval(&self) -> Duration {
        Duration::from_secs_f64(1.0 / self.fps.max(1.0))
    }

    /// True once the reader thread ended (ffmpeg EOF/error); last uploaded
    /// frame stays frozen in the renderer.
    pub fn is_finished(&self) -> bool {
        self.reader_done.load(Ordering::Acquire)
    }

    /// Cumulative `(bytes_read, frames_read)` consumed from the ffmpeg stdout pipe.
    pub fn pipe_stats(&self) -> (u64, u64) {
        (
            self.pipe_bytes.load(Ordering::Relaxed),
            self.pipe_frames.load(Ordering::Relaxed),
        )
    }

    /// Non-blocking: pop at most ONE pending frame. Popping one frame per
    /// `frame_interval()` keeps the bounded channel full and paces ffmpeg via
    /// pipe backpressure to exact 1.0x playback speed (draining the queue would
    /// cause fast-forward and ~2.6x wasted decode CPU).
    pub fn poll_next(&mut self) -> Option<DecodedImage> {
        self.rx.as_ref()?.try_recv().ok()
    }

    /// Return a previously consumed NV12 frame's buffer to the reader thread so
    /// steady-state playback allocates zero frame buffers per second.
    pub fn recycle_frame(&self, img: DecodedImage) {
        if let PixelData::Nv12(buf, _) = img.data {
            if buf.len() == self.frame_size {
                let _ = self.recycle_tx.try_send(buf);
            }
        }
    }
}

impl Drop for VideoSource {
    fn drop(&mut self) {
        // Drop the receiver first so the reader unblocks on a full queue.
        self.rx = None;
        if let Some(mut child) = self.state.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(thread) = self.state.thread.take() {
            let _ = thread.join();
        }
        if let Some(stderr_thread) = self.state.stderr_thread.take() {
            let _ = stderr_thread.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn reader_loop(
    mut stdout: impl Read,
    stderr_tail: Arc<Mutex<StderrTail>>,
    tx: SyncSender<DecodedImage>,
    recycle_rx: Receiver<Vec<u8>>,
    width: u32,
    height: u32,
    frame_size: usize,
    color: Nv12Color,
    label: String,
    pipe_bytes: Arc<AtomicU64>,
    pipe_frames: Arc<AtomicU64>,
) {
    let debug = std::env::var("HYPEREMIA_DEBUG").ok().as_deref() == Some("1");
    loop {
        let mut buf = recycle_rx
            .try_recv()
            .ok()
            .filter(|b| b.len() == frame_size)
            .unwrap_or_else(|| vec![0u8; frame_size]);
        if let Err(e) = read_exact_or_eof(&mut stdout, &mut buf, &pipe_bytes) {
            if debug {
                let err = stderr_tail.lock().map(|g| g.text()).unwrap_or_default();
                eprintln!(
                    "hyperemia[debug] video reader stopped for {label}: {e}; stderr={err}"
                );
            }
            return;
        }
        pipe_frames.fetch_add(1, Ordering::Relaxed);
        let frame = DecodedImage {
            width,
            height,
            path: label.clone(),
            data: PixelData::Nv12(buf, color),
        };
        if tx.send(frame).is_err() {
            return;
        }
    }
}

fn read_exact_or_eof(r: &mut impl Read, buf: &mut [u8], pipe_bytes: &AtomicU64) -> Result<(), String> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => return Err(format!("EOF after {filled}/{} bytes", buf.len())),
            Ok(n) => {
                filled += n;
                pipe_bytes.fetch_add(n as u64, Ordering::Relaxed);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

/// NV12 byte count for even dimensions: w*h luma + w*h/2 interleaved chroma.
pub fn nv12_frame_size(width: u32, height: u32) -> usize {
    let w = width.max(2) as usize;
    let h = height.max(2) as usize;
    w * h + (w * h) / 2
}

/// Run ffprobe and parse its CSV stream line.
fn probe_video(path: &Path) -> Result<(VideoProbe, Nv12Color), String> {
    let ffprobe = resolve_ffprobe();
    let output = Command::new(&ffprobe)
        .args([
            "-v", "error",
            "-select_streams", "v:0",
            "-show_entries", "stream=width,height,avg_frame_rate,r_frame_rate,pix_fmt,color_space,color_range",
            "-of", "default=noprint_wrappers=1",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run ffprobe ({ffprobe}): {e}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let msg = err.trim();
        return Err(format!(
            "ffprobe failed for {}: {}",
            path.display(),
            if msg.is_empty() { "no video stream" } else { msg }
        ));
    }
    let text = String::from_utf8_lossy(&output.stdout);
    parse_ffprobe_kv(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_normal_ffprobe_csv() {
        let probe = parse_ffprobe_csv("1920,1080,60/1,60/1\n").unwrap();
        assert_eq!(probe, VideoProbe { width: 1920, height: 1080, fps: 60.0 });
        let probe = parse_ffprobe_csv("1280,720,30000/1001,30/1\n").unwrap();
        assert_eq!(probe.width, 1280);
        assert!((probe.fps - 30000.0 / 1001.0).abs() < 1e-6);
    }

    #[test]
    fn parses_ffprobe_kv_color_matrix_and_range() {
        assert_eq!(parse_ffprobe_kv("width=1920\nheight=1080\npix_fmt=bgra\ncolor_range=unknown\ncolor_space=unknown\navg_frame_rate=10/1\n").unwrap().1, Nv12Color::Bt601Limited);
        assert_eq!(parse_ffprobe_kv("width=640\nheight=480\npix_fmt=yuv420p\ncolor_range=tv\ncolor_space=smpte170m\nr_frame_rate=30/1\n").unwrap().1, Nv12Color::Bt601Limited);
        assert_eq!(parse_ffprobe_kv("width=1280\nheight=720\npix_fmt=yuvj420p\ncolor_range=pc\ncolor_space=bt709\navg_frame_rate=30/1\n").unwrap().1, Nv12Color::Bt709Full);
        assert_eq!(parse_ffprobe_kv("width=3840\nheight=2160\npix_fmt=yuv420p\ncolor_range=tv\ncolor_space=bt2020nc\navg_frame_rate=30/1\n").unwrap().1, Nv12Color::Bt2020Limited);
    }

    #[test]
    fn zero_over_zero_fps_falls_back_to_30() {
        let probe = parse_ffprobe_csv("640,480,0/0,0/0\n").unwrap();
        assert_eq!((probe.width, probe.height), (640, 480));
        assert_eq!(probe.fps, DEFAULT_PARSE_FPS);
        let probe = parse_ffprobe_csv("640,480,0/0,24/1\n").unwrap();
        assert_eq!(probe.fps, 24.0);
    }

    #[test]
    fn rejects_malformed_ffprobe_csv() {
        assert!(parse_ffprobe_csv("").is_err());
        assert!(parse_ffprobe_csv("not-a-number,1080,30/1,30/1\n").is_err());
        assert!(parse_ffprobe_csv("1920\n").is_err());
        assert!(parse_ffprobe_csv("0,1080,30/1,30/1\n").is_err());
    }

    #[test]
    fn build_ffmpeg_args_handles_cuda_vaapi_and_software_backends() {
        let probe_60 = VideoProbe { width: 1920, height: 1080, fps: 60.0 };
        let cuda = build_ffmpeg_args(Path::new("clip.mp4"), &probe_60, DecodeBackend::Cuda).join(" ");
        assert!(cuda.contains("-hwaccel cuda -hwaccel_output_format cuda"), "cuda: {cuda}");
        assert!(cuda.contains("-vf fps=30,hwdownload,format=nv12"), "cuda filter: {cuda}");
        assert!(cuda.contains("-pix_fmt nv12"), "cuda pix_fmt: {cuda}");
        assert!(!cuda.contains("rgba"), "rgba pipe should be gone: {cuda}");

        // 4K CUDA scales on GPU (scale_cuda) BEFORE hwdownload — CPU scale before
        // hwdownload fails on cuda hwframes.
        let probe_4k = VideoProbe { width: 3840, height: 2160, fps: 30.0 };
        let cuda_4k = build_ffmpeg_args(Path::new("4k.mp4"), &probe_4k, DecodeBackend::Cuda).join(" ");
        assert!(
            cuda_4k.contains("-vf fps=30,scale_cuda=1920:1080,hwdownload,format=nv12"),
            "4K cuda must use scale_cuda before hwdownload: {cuda_4k}"
        );

        // 4K VAAPI downloads to NV12 BEFORE software scale.
        let vaapi_4k = build_ffmpeg_args(Path::new("4k.mp4"), &probe_4k, DecodeBackend::Vaapi).join(" ");
        assert!(vaapi_4k.contains("-hwaccel vaapi -hwaccel_output_format vaapi"), "vaapi: {vaapi_4k}");
        assert!(
            vaapi_4k.contains("-vf fps=30,hwdownload,format=nv12,scale=1920:1080"),
            "4K vaapi must hwdownload before scale: {vaapi_4k}"
        );

        // Software fallback never passes -hwaccel or hwdownload (works for GIF/CPU-only).
        let probe_24 = VideoProbe { width: 1280, height: 720, fps: 24.0 };
        let sw = build_ffmpeg_args(Path::new("anim.gif"), &probe_24, DecodeBackend::Software).join(" ");
        assert!(!sw.contains("-hwaccel"), "software must not set -hwaccel: {sw}");
        assert!(!sw.contains("hwdownload"), "software must not use hwdownload: {sw}");
        assert!(sw.contains("-vf fps=24,format=nv12"), "24fps native rate preserved: {sw}");
        let sw_4k = build_ffmpeg_args(Path::new("4k.gif"), &probe_4k, DecodeBackend::Software).join(" ");
        assert!(sw_4k.contains("-vf fps=30,scale=1920:1080,format=nv12"), "sw 4k: {sw_4k}");
    }

    #[test]
    fn effective_fps_preserves_low_rates_and_caps_high_rates() {
        assert_eq!(effective_fps(60.0), 30.0);
        assert_eq!(effective_fps(30.0), 30.0);
        assert_eq!(effective_fps(24.0), 24.0);
        assert_eq!(effective_fps(0.0), DEFAULT_PARSE_FPS);
        assert_eq!(effective_fps(f64::NAN), DEFAULT_PARSE_FPS);
    }

    #[test]
    fn poll_next_pops_one_frame_at_a_time_and_recycles_buffer() {
        let (tx, rx) = mpsc::sync_channel::<DecodedImage>(QUEUE_CAP);
        let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(RECYCLE_CAP);
        let frame_size = nv12_frame_size(4, 2);
        tx.send(DecodedImage { width: 4, height: 2, data: PixelData::Nv12(vec![1; frame_size], Nv12Color::Bt709Limited), path: "a".into() }).unwrap();
        tx.send(DecodedImage { width: 4, height: 2, data: PixelData::Nv12(vec![2; frame_size], Nv12Color::Bt709Limited), path: "a".into() }).unwrap();
        let mut src = VideoSource {
            path: PathBuf::from("a"),
            width: 4,
            height: 2,
            fps: 30.0,
            frame_size,
            rx: Some(rx),
            recycle_tx,
            state: ReaderState { child: None, thread: None, stderr_thread: None },
            reader_done: Arc::new(AtomicBool::new(false)),
            pipe_bytes: Arc::new(AtomicU64::new(0)),
            pipe_frames: Arc::new(AtomicU64::new(0)),
        };
        let f1 = src.poll_next().expect("first frame");
        let PixelData::Nv12(ref b1, _) = f1.data else { panic!("expected nv12") };
        assert_eq!(b1[0], 1, "poll_next must pop oldest single frame, not drain queue");
        src.recycle_frame(f1);
        let recycled = recycle_rx.try_recv().expect("buffer should be recycled");
        assert_eq!(recycled.len(), frame_size);

        let f2 = src.poll_next().expect("second frame must remain queued");
        let PixelData::Nv12(ref b2, _) = f2.data else { panic!("expected nv12") };
        assert_eq!(b2[0], 2);
        assert!(src.poll_next().is_none());
    }

    #[test]
    fn nv12_frame_size_matches_luma_plus_chroma() {
        assert_eq!(nv12_frame_size(1920, 1080), 1920 * 1080 + 1920 * 540);
        assert_eq!(nv12_frame_size(2, 2), 6);
    }

    #[test]
    fn scale_dims_caps_1920_and_keeps_even() {
        assert_eq!(scale_dims(3840, 2160, 1920), (1920, 1080));
        assert_eq!(scale_dims(1920, 1080, 1920), (1920, 1080));
        assert_eq!(scale_dims(1080, 1920, 1920), (1080, 1920));
        assert_eq!(scale_dims(1000, 1000, 1920), (1000, 1000));
        let (w, h) = scale_dims(3001, 1999, 1920);
        assert!(w <= 1920 && h <= 1920);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
        let (w, h) = scale_dims(1, 1, 1920);
        assert_eq!((w, h), (2, 2));
    }

    #[test]
    fn hw_timeout_falls_back_while_software_timeout_is_fatal() {
        let p = Path::new("clip.mp4");
        assert!(matches!(timeout_failure(DecodeBackend::Cuda, p), OpenFailure::TryNextBackend(_)));
        assert!(matches!(timeout_failure(DecodeBackend::Vaapi, p), OpenFailure::TryNextBackend(_)));
        assert!(matches!(timeout_failure(DecodeBackend::Software, p), OpenFailure::Fatal(_)));
    }

    #[test]
    fn resolve_nv12_color_covers_all_matrix_and_range_modes() {
        use Nv12Color::*;
        assert_eq!(resolve_nv12_color(1920, 1080, "yuv420p", "bt709", "tv"), Bt709Limited);
        assert_eq!(resolve_nv12_color(1920, 1080, "yuvj420p", "bt709", "pc"), Bt709Full);
        assert_eq!(resolve_nv12_color(640, 480, "yuv420p", "smpte170m", "tv"), Bt601Limited);
        assert_eq!(resolve_nv12_color(640, 480, "yuv420p", "smpte170m", "pc"), Bt601Full);
        assert_eq!(resolve_nv12_color(3840, 2160, "yuv420p", "bt2020nc", "tv"), Bt2020Limited);
        assert_eq!(resolve_nv12_color(3840, 2160, "yuv420p", "bt2020nc", "pc"), Bt2020Full);
        assert_eq!(resolve_nv12_color(1920, 1080, "bgra", "unknown", "unknown"), Bt601Limited);
        assert_eq!(resolve_nv12_color(1920, 1080, "yuv420p", "unknown", "unknown"), Bt709Limited);
        assert_eq!(resolve_nv12_color(640, 480, "yuv420p", "unknown", "unknown"), Bt601Limited);
    }

    #[test]
    fn drop_shuts_down_reader_and_recycles_idempotently() {
        let (tx, rx) = mpsc::sync_channel::<DecodedImage>(QUEUE_CAP);
        let (recycle_tx, _recycle_rx) = mpsc::sync_channel::<Vec<u8>>(RECYCLE_CAP);
        drop(tx);
        let src = VideoSource {
            path: PathBuf::from("x"),
            width: 2,
            height: 2,
            fps: 30.0,
            frame_size: nv12_frame_size(2, 2),
            rx: Some(rx),
            recycle_tx,
            state: ReaderState { child: None, thread: None, stderr_thread: None },
            reader_done: Arc::new(AtomicBool::new(false)),
            pipe_bytes: Arc::new(AtomicU64::new(0)),
            pipe_frames: Arc::new(AtomicU64::new(0)),
        };
        for _ in 0..(RECYCLE_CAP + 4) {
            src.recycle_frame(DecodedImage {
                width: 2,
                height: 2,
                path: "x".into(),
                data: PixelData::Nv12(vec![0u8; nv12_frame_size(2, 2)], Nv12Color::Bt709Limited),
            });
        }
        drop(src);
    }

    #[test]
    fn stderr_drainer_consumes_large_stream_and_caps_tail() {
        // 128 KiB exceeds Linux's 64 KiB pipe buffer; continuous drain must
        // finish without blocking and keep only the latest STDERR_TAIL_CAP bytes.
        let mut payload = vec![b'a'; 128 * 1024];
        payload.extend_from_slice(b"TAIL_MARKER");
        let tail = Arc::new(Mutex::new(StderrTail::new()));
        drain_stderr_loop(&payload[..], Arc::clone(&tail));
        let text = tail.lock().unwrap().text();
        assert_eq!(text.len(), STDERR_TAIL_CAP);
        assert!(text.ends_with("TAIL_MARKER"));
    }

    #[test]
    fn read_exact_counts_pipe_bytes_across_frames() {
        let data = [7u8; 18];
        let mut cursor = &data[..];
        let counter = AtomicU64::new(0);
        let mut frame = vec![0u8; 6];
        read_exact_or_eof(&mut cursor, &mut frame, &counter).unwrap();
        read_exact_or_eof(&mut cursor, &mut frame, &counter).unwrap();
        assert_eq!(counter.load(Ordering::Relaxed), 12);
    }
}

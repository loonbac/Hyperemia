//! Video wallpapers through an ffmpeg rawvideo pipe.
//!
//! `ffprobe` gives dimensions/fps; a bounded `sync_channel(2)` carries RGBA
//! frames from a reader thread so the render loop never blocks on the pipe.

use crate::modules::decode_image::DecodedImage;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

/// Maximum longest side after scaling (yuv420 output is kept even-sized).
pub const MAX_LONG_SIDE: u32 = 1920;
/// Normalized playback fps fed to the renderer.
pub const TARGET_FPS: u32 = 30;
/// Fallback when ffprobe reports `0/0` (unknown frame rate).
const DEFAULT_PARSE_FPS: f64 = 30.0;
/// How long `set` waits for the first video frame before failing.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounded frame queue depth (backpressure freezes decoding while paused).
const QUEUE_CAP: usize = 2;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoProbe {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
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
}

/// Live video player: owns the ffmpeg child and the bounded frame channel.
pub struct VideoSource {
    path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    rx: Option<Receiver<DecodedImage>>,
    state: ReaderState,
    reader_done: Arc<AtomicBool>,
}

impl VideoSource {
    /// Probe the file and spawn ffmpeg; does not wait for the first frame.
    pub fn open(path: &Path) -> Result<VideoSource, String> {
        let probe = probe_video(path)?;
        let (width, height) = scale_dims(probe.width, probe.height, MAX_LONG_SIDE);
        let ffmpeg = resolve_ffmpeg();
        let mut cmd = Command::new(&ffmpeg);
        cmd.args(["-v", "error", "-stream_loop", "-1", "-i"])
            .arg(path)
            .args([
                "-an",
                "-vf",
                &format!("fps={TARGET_FPS},scale={width}:{height}"),
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "pipe:1",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .stdin(Stdio::null());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("cannot spawn ffmpeg ({ffmpeg}): {e}"))?;
        let stdout = child.stdout.take().ok_or_else(|| "ffmpeg stdout unavailable".to_string())?;
        let stderr = child.stderr.take();
        let (tx, rx) = mpsc::sync_channel::<DecodedImage>(QUEUE_CAP);
        let frame_size = (width as usize) * (height as usize) * 4;
        let label = path.display().to_string();
        let reader_label = label.clone();
        let reader_done = Arc::new(AtomicBool::new(false));
        let done_flag = Arc::clone(&reader_done);
        let thread = std::thread::Builder::new()
            .name("hyperemia-video-reader".into())
            .spawn(move || {
                reader_loop(stdout, stderr, tx, width, height, frame_size, reader_label);
                done_flag.store(true, Ordering::Release);
            })
            .map_err(|e| format!("cannot spawn video reader: {e}"))?;
        Ok(VideoSource {
            path: path.to_path_buf(),
            width,
            height,
            fps: probe.fps,
            rx: Some(rx),
            state: ReaderState { child: Some(child), thread: Some(thread) },
            reader_done,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Block (bounded) for the first decoded frame; used once by `set`.
    pub fn first_frame(&mut self) -> Result<DecodedImage, String> {
        let Some(rx) = self.rx.as_ref() else {
            return Err("video source already consumed".to_string());
        };
        match rx.recv_timeout(FIRST_FRAME_TIMEOUT) {
            Ok(frame) => Ok(frame),
            Err(RecvTimeoutError::Timeout) => {
                Err(format!("timed out waiting for first frame from {}", self.path.display()))
            }
            Err(RecvTimeoutError::Disconnected) => {
                Err(format!("ffmpeg exited before decoding a frame from {}", self.path.display()))
            }
        }
    }

    /// True once the reader thread ended (ffmpeg EOF/error); last uploaded
    /// frame stays frozen in the renderer.
    pub fn is_finished(&self) -> bool {
        self.reader_done.load(Ordering::Acquire)
    }

    /// Non-blocking: return the newest pending frame, dropping stale queued
    /// ones. Never blocks the render loop. On EOF/error the channel closes
    /// and this returns None; the daemon keeps the last uploaded frame.
    pub fn poll_latest(&mut self) -> Option<DecodedImage> {
        let rx = self.rx.as_ref()?;
        let mut newest: Option<DecodedImage> = None;
        loop {
            match rx.try_recv() {
                Ok(frame) => newest = Some(frame),
                Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
            }
        }
        newest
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
    }
}

fn reader_loop(
    mut stdout: impl Read,
    mut stderr: Option<impl Read + Send>,
    tx: SyncSender<DecodedImage>,
    width: u32,
    height: u32,
    frame_size: usize,
    label: String,
) {
    let mut buf = vec![0u8; frame_size];
    let debug = std::env::var("HYPEREMIA_DEBUG").ok().as_deref() == Some("1");
    loop {
        if let Err(e) = read_exact_or_eof(&mut stdout, &mut buf) {
            if debug {
                let mut err = String::new();
                if let Some(se) = stderr.as_mut() {
                    let mut tmp = [0u8; 1024];
                    while let Ok(n) = se.read(&mut tmp) {
                        if n == 0 { break; }
                        err.push_str(&String::from_utf8_lossy(&tmp[..n]));
                    }
                }
                eprintln!(
                    "hyperemia[debug] video reader stopped for {label}: {e}; stderr={}",
                    err.trim()
                );
            }
            return;
        }
        let frame = DecodedImage { width, height, rgba: buf.clone(), path: label.clone() };
        if tx.send(frame).is_err() {
            return;
        }
    }
}

fn read_exact_or_eof(r: &mut impl Read, buf: &mut [u8]) -> Result<(), String> {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => return Err(format!("EOF after {filled}/{} bytes", buf.len())),
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

/// Run ffprobe and parse its CSV stream line.
fn probe_video(path: &Path) -> Result<VideoProbe, String> {
    let ffprobe = resolve_ffprobe();
    let output = Command::new(&ffprobe)
        .args([
            "-v", "error",
            "-select_streams", "v:0",
            "-show_entries", "stream=width,height,avg_frame_rate,r_frame_rate",
            "-of", "csv=p=0",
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
    parse_ffprobe_csv(&text)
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
}

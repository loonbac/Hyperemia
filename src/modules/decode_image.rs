//! Image decode (png/jpeg/webp) to RGBA8. The only place decoding lives.

use std::path::Path;

#[derive(Clone)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub path: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceKind {
    Still,
    Video,
}

/// Pure extension-based source kind detection. Every animated format
/// (including gif) goes through the ffmpeg pipe; stills use `load_rgba`.
pub fn source_kind(path: &Path) -> Option<SourceKind> {
    let ext = path.extension().and_then(|e| e.to_str())?.to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "webp" => Some(SourceKind::Still),
        "mp4" | "webm" | "mov" | "mkv" | "avi" | "gif" => Some(SourceKind::Video),
        _ => None,
    }
}

/// A loaded wallpaper source: decoded still or live video player.
pub enum LoadedSource {
    Still(DecodedImage),
    Video(crate::modules::video_source::VideoSource),
}

impl LoadedSource {
    /// Open either a still (decoded once) or a video (probed and spawned),
    /// returning the source plus its first frame. Errors propagate unchanged
    /// so the daemon can leave the previous wallpaper untouched.
    pub fn open_with_frame(path: &Path) -> Result<(LoadedSource, DecodedImage), String> {
        match source_kind(path) {
            Some(SourceKind::Still) => {
                let img = load_rgba(path)?;
                Ok((LoadedSource::Still(img.clone()), img))
            }
            Some(SourceKind::Video) => {
                let mut video = crate::modules::video_source::VideoSource::open(path)?;
                let first = video.first_frame()?;
                Ok((LoadedSource::Video(video), first))
            }
            None => Err(format!("cannot decode {}: unsupported file type", path.display())),
        }
    }

    pub fn path_string(&self) -> String {
        match self {
            LoadedSource::Still(img) => img.path.clone(),
            LoadedSource::Video(v) => v.path().display().to_string(),
        }
    }
}

pub fn load_rgba(path: &Path) -> Result<DecodedImage, String> {
    let img = image::open(path).map_err(|e| format!("cannot decode {}: {e}", path.display()))?;
    let rgba = img.to_rgba8();
    let (width, height) = (rgba.width(), rgba.height());
    Ok(DecodedImage {
        width,
        height,
        rgba: rgba.into_raw(),
        path: path.display().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_png_roundtrip() {
        let path = std::env::temp_dir().join(format!("hyperemia-img-{}.png", std::process::id()));
        let img = image::RgbaImage::from_pixel(3, 2, image::Rgba([10, 20, 30, 255]));
        img.save(&path).unwrap();
        let decoded = load_rgba(&path).unwrap();
        assert_eq!((decoded.width, decoded.height), (3, 2));
        assert_eq!(&decoded.rgba[0..4], &[10, 20, 30, 255]);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn source_kind_detects_stills_and_videos() {
        for name in ["a.png", "b.JPG", "c.jpeg", "d.webp"] {
            assert_eq!(source_kind(Path::new(name)), Some(SourceKind::Still), "{name}");
        }
        for name in ["a.mp4", "b.WEBM", "c.mov", "d.mkv", "e.avi", "f.gif"] {
            assert_eq!(source_kind(Path::new(name)), Some(SourceKind::Video), "{name}");
        }
        assert_eq!(source_kind(Path::new("notes.txt")), None);
        assert_eq!(source_kind(Path::new("noext")), None);
    }
}

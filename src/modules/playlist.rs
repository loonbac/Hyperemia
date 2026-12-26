//! Playlist over one directory: sorted image files, wrap-around by Blood index math.

use crate::modules::blood_ffi;
use std::path::{Path, PathBuf};

pub struct Playlist {
    pub dir: PathBuf,
    pub files: Vec<PathBuf>,
    pub current: Option<usize>,
}

fn is_image(path: &Path) -> bool {
    match path.extension().and_then(|e| e.to_str()) {
        Some(e) => matches!(e.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "webp"),
        None => false,
    }
}

impl Playlist {
    pub fn scan(dir: &Path) -> Playlist {
        let mut files = Vec::new();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() && is_image(&path) {
                    files.push(path);
                }
            }
        }
        files.sort();
        Playlist { dir: dir.to_path_buf(), files, current: None }
    }

    pub fn select(&mut self, path: &Path) {
        self.current = self.files.iter().position(|f| f == path);
    }

    pub fn next_path(&self) -> Option<PathBuf> {
        if self.files.is_empty() { return None; }
        let cur = self.current.unwrap_or(0) as u64;
        let idx = blood_ffi::next_index(cur, self.files.len() as u64) as usize;
        Some(self.files[idx].clone())
    }

    pub fn prev_path(&self) -> Option<PathBuf> {
        if self.files.is_empty() { return None; }
        let cur = self.current.unwrap_or(0) as u64;
        let idx = blood_ffi::prev_index(cur, self.files.len() as u64) as usize;
        Some(self.files[idx].clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn scan_sorts_images_and_wraps() {
        let dir = std::env::temp_dir().join(format!("hyperemia-playlist-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for name in ["b.jpg", "a.png", "notes.txt", "c.webp"] {
            fs::write(dir.join(name), b"x").unwrap();
        }
        let mut pl = Playlist::scan(&dir);
        assert_eq!(pl.files.len(), 3);
        pl.select(&dir.join("a.png"));
        assert_eq!(pl.next_path(), Some(dir.join("b.jpg")));
        assert_eq!(pl.prev_path(), Some(dir.join("c.webp")));
        let _ = fs::remove_dir_all(&dir);
    }
}

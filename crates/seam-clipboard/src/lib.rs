//! Cross-platform OS clipboard access, change monitoring, format conversion, and safe
//! file-transfer path sanitization for Seam.

mod promise;
pub use promise::FilePromise;
pub use seam_proto::PromisedEntry;

pub mod drag;
pub mod formats;
pub mod history;
pub mod marks;
pub mod mock;
pub mod origin;
pub mod sanitize;
pub mod x11_formats;

#[cfg(windows)]
pub mod windows;

#[cfg(target_os = "macos")]
pub mod macos;

#[cfg(target_os = "linux")]
pub mod x11;

use std::path::PathBuf;

use anyhow::Result;

pub use formats::{
    decode_dropfiles_wide, dib_to_png, encode_dropfiles_wide, format_cf_html, parse_cf_html,
    png_to_dib, validate_png_bytes,
};
pub use drag::{native_drag_backend, DragBackend, DragProbe, MockDrag, NoDrag};
pub use mock::MockClipboard;
pub use sanitize::{
    commit_staged_dir_dedup, commit_staged_entry, commit_staged_file_dedup, default_downloads_dir,
    hash_file_blake3, sanitize_entry_name, sanitize_filename_component, unique_destination_path,
    validate_and_sanitize_rel_path, SanitizeError, MAX_RELATIVE_PATH_DEPTH,
};

/// Maximum inline clipboard payload size (text / HTML / PNG image): 32 MiB.
pub const MAX_INLINE_CLIPBOARD_BYTES: usize = 32 * 1024 * 1024;

/// Default maximum total file-transfer size in MiB (2048 MiB = 2 GiB).
pub const DEFAULT_CLIPBOARD_MAX_FILE_MB: u32 = 2048;

/// Normalized cross-platform clipboard payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardContent {
    /// UTF-8 plain text, optionally accompanied by HTML markup so pasting into rich editors
    /// preserves formatting while plain-text targets still receive plain text.
    Text { plain: String, html: Option<String> },
    /// Raster image encoded as PNG bytes.
    Image { png: Vec<u8> },
    /// Local file and/or directory references (`CF_HDROP` on Windows, `public.file-url` on macOS).
    Files { paths: Vec<PathBuf> },
}

impl ClipboardContent {
    /// Approximate payload byte length for inline items (0 for `Files`, which are measured on disk).
    pub fn inline_len(&self) -> usize {
        match self {
            Self::Text { plain, html } => plain.len() + html.as_ref().map_or(0, String::len),
            Self::Image { png } => png.len(),
            Self::Files { .. } => 0,
        }
    }
}

/// What a read found: the content, and whether the program that copied it marked it as private
/// (see [`marks`]).
#[derive(Clone)]
pub struct MarkedContent {
    pub content: ClipboardContent,
    pub private: bool,
}

/// Compute a fast, OS-level BLAKE3 fingerprint of `content` for self-write echo suppression in
/// platform clipboard listeners.
///
/// - For `Text` and `Image`, hashes the full payload bytes.
/// - For `Files`, hashes sorted normalized paths plus lightweight `symlink_metadata` `(is_dir,
///   size, mtime)` without reading file bodies, so OS listener callbacks never block on multi-GB
///   files while still detecting in-place modifications.
pub fn quick_content_fingerprint(content: &ClipboardContent) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    match content {
        ClipboardContent::Text { plain, html } => {
            hasher.update(b"seam-clip-quick-fp-v1:text");
            hasher.update(&(plain.len() as u64).to_le_bytes());
            hasher.update(plain.as_bytes());
            match html {
                Some(h) => {
                    hasher.update(&[1]);
                    hasher.update(&(h.len() as u64).to_le_bytes());
                    hasher.update(h.as_bytes());
                }
                None => {
                    hasher.update(&[0]);
                }
            }
        }
        ClipboardContent::Image { png } => {
            hasher.update(b"seam-clip-quick-fp-v1:image");
            hasher.update(&(png.len() as u64).to_le_bytes());
            hasher.update(png);
        }
        ClipboardContent::Files { paths } => {
            hasher.update(b"seam-clip-quick-fp-v1:files");
            let mut entries: Vec<(String, u8, u64, u128)> = Vec::with_capacity(paths.len());
            for path in paths {
                let norm = normalize_path_for_fingerprint(path);
                let (kind_tag, len, mtime_nanos) = match std::fs::symlink_metadata(path) {
                    Ok(meta) => {
                        let tag = if meta.is_dir() {
                            2
                        } else if meta.is_file() {
                            1
                        } else {
                            3
                        };
                        let mtime = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map_or(0, |d| d.as_nanos());
                        (tag, meta.len(), mtime)
                    }
                    Err(_) => (0, 0, 0),
                };
                entries.push((norm, kind_tag, len, mtime_nanos));
            }
            entries.sort();
            hasher.update(&(entries.len() as u64).to_le_bytes());
            for (norm, kind_tag, len, mtime_nanos) in entries {
                hasher.update(&(norm.len() as u64).to_le_bytes());
                hasher.update(norm.as_bytes());
                hasher.update(&[kind_tag]);
                hasher.update(&len.to_le_bytes());
                hasher.update(&mtime_nanos.to_le_bytes());
            }
        }
    }
    *hasher.finalize().as_bytes()
}

fn normalize_path_for_fingerprint(path: &std::path::Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = resolved.to_string_lossy();
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    #[cfg(windows)]
    {
        stripped.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        stripped.to_string()
    }
}

/// Abstract OS clipboard backend (`Send + Sync`).
///
/// Implementations MUST suppress change notifications caused by [`ClipboardBackend::write`] so
/// Seam ignores its own clipboard writes and never triggers sync loops.
pub trait ClipboardBackend: Send + Sync {
    /// Read the current clipboard content, or `Ok(None)` if empty or only unsupported formats exist.
    fn read(&self) -> Result<Option<ClipboardContent>> {
        Ok(self.read_marked()?.map(|read| read.content))
    }

    /// Read the content together with the mark of the program that copied it. Where the two
    /// cannot be read in one step, a change in between must count as private.
    fn read_marked(&self) -> Result<Option<MarkedContent>>;

    /// Write `content` to the clipboard without triggering the `start_watch` callback.
    fn write(&self, content: &ClipboardContent) -> Result<()> {
        self.write_marked(content, false)
    }

    /// Write `content`; with `private`, together with this system's own marks that ask the
    /// system's history and clipboard managers not to keep it (see [`marks`]). A mark that cannot
    /// be set is an error, and the content is then not left on the clipboard without it.
    /// [`ClipboardBackend::read_marked`] reports such content as private.
    fn write_marked(&self, content: &ClipboardContent, private: bool) -> Result<()>;

    /// Publish a delayed file representation. A backend error requests eager delivery.
    fn offer_files(&self, _promise: std::sync::Arc<FilePromise>) -> Result<()> {
        anyhow::bail!("file promises unavailable on this backend")
    }

    /// Begin watching for external OS clipboard changes and invoke `on_change` on each external
    /// modification.
    fn start_watch(&self, on_change: Box<dyn Fn() + Send + Sync>) -> Result<()>;

    /// Stop watching for OS clipboard changes and join any background watcher thread.
    fn stop_watch(&self);
}

/// Construct the native OS clipboard backend for the current target.
pub fn native_backend() -> Box<dyn ClipboardBackend> {
    #[cfg(windows)]
    {
        Box::new(windows::WindowsClipboard::new())
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacOsClipboard::new())
    }
    // Linux: the X server's clipboard, which a GNOME Wayland session mirrors through XWayland.
    // Where there is no X server the clipboard is not shared; the inert backend keeps the rest
    // of Seam working.
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("DISPLAY").is_some_and(|d| !d.is_empty()) {
            match x11::X11Clipboard::new(None) {
                Ok(clipboard) => return Box::new(clipboard),
                Err(error) => tracing::warn!(%error, "the X11 clipboard is unavailable; the clipboard is not shared"),
            }
        } else {
            tracing::warn!("no X server (DISPLAY is not set); the clipboard is not shared");
        }
        Box::new(MockClipboard::new())
    }
    #[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
    {
        Box::new(MockClipboard::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_fingerprint_is_deterministic_order_independent_and_detects_changes() {
        let t1 = ClipboardContent::Text {
            plain: "hello".into(),
            html: Some("<b>hello</b>".into()),
        };
        let t2 = ClipboardContent::Text {
            plain: "hello".into(),
            html: None,
        };
        assert_eq!(quick_content_fingerprint(&t1), quick_content_fingerprint(&t1));
        assert_ne!(quick_content_fingerprint(&t1), quick_content_fingerprint(&t2));

        let img1 = ClipboardContent::Image {
            png: vec![1, 2, 3, 4],
        };
        let img2 = ClipboardContent::Image {
            png: vec![1, 2, 3, 5],
        };
        assert_eq!(
            quick_content_fingerprint(&img1),
            quick_content_fingerprint(&img1)
        );
        assert_ne!(
            quick_content_fingerprint(&img1),
            quick_content_fingerprint(&img2)
        );

        let tmp = std::env::temp_dir().join(format!(
            "seam-fp-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let f1 = tmp.join("a.txt");
        let f2 = tmp.join("b.txt");
        std::fs::write(&f1, b"alpha").unwrap();
        std::fs::write(&f2, b"beta").unwrap();

        let order_ab = ClipboardContent::Files {
            paths: vec![f1.clone(), f2.clone()],
        };
        let order_ba = ClipboardContent::Files {
            paths: vec![f2.clone(), f1.clone()],
        };
        // Order-independent for multi-file selections!
        assert_eq!(
            quick_content_fingerprint(&order_ab),
            quick_content_fingerprint(&order_ba)
        );

        // Changing file size changes the quick fingerprint.
        std::fs::write(&f1, b"alpha-modified-longer").unwrap();
        assert_ne!(
            quick_content_fingerprint(&order_ab),
            quick_content_fingerprint(&ClipboardContent::Files {
                paths: vec![f2.clone(), tmp.join("nonexistent.txt")],
            })
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }
}

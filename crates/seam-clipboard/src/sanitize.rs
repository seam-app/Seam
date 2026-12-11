//! Safe filename and relative-path sanitization plus Downloads/Seam collision resolution.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use thiserror::Error;

/// Maximum UTF-8 byte length for a single sanitized path component.
const MAX_COMPONENT_BYTES: usize = 200;

/// Maximum directory nesting depth for transferred relative paths.
pub const MAX_RELATIVE_PATH_DEPTH: usize = 32;

/// Maximum number of numbered collision slots scanned when checking for an identical existing
/// file or directory in `Downloads/Seam` before creating a new slot.
const MAX_DEDUP_SCAN: u32 = 64;

/// Streaming buffer size for BLAKE3 file hashing (256 KiB).
const HASH_BUF_BYTES: usize = 256 * 1024;

/// Process-wide lock serializing collision-free staging commits into destination directories.
static COMMIT_LOCK: Mutex<()> = Mutex::new(());

/// Errors raised when an untrusted transfer path violates security invariants.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SanitizeError {
    #[error("path is empty")]
    EmptyPath,

    #[error("path contains embedded NUL byte")]
    NullByte,

    #[error("absolute paths are forbidden: {0}")]
    AbsolutePath(String),

    #[error("path traversal component ('..' or '.') is forbidden: {0}")]
    Traversal(String),

    #[error("path component is empty after sanitization")]
    EmptyComponent,

    #[error("path nesting depth {depth} exceeds maximum {max}")]
    TooDeep { depth: usize, max: usize },
}

/// Default receive directory for clipboard file transfers:
/// - Windows: `%USERPROFILE%\Downloads\Seam`
/// - macOS: `~/Downloads/Seam`
pub fn default_downloads_dir() -> PathBuf {
    if let Some(dl) = dirs::download_dir() {
        return dl.join("Seam");
    }
    if let Some(home) = dirs::home_dir() {
        return home.join("Downloads").join("Seam");
    }
    PathBuf::from("Downloads").join("Seam")
}

/// Returns `true` if `name` (case-insensitive, comparing the stem before the first `.`) is a
/// reserved Windows DOS device name (`CON`, `PRN`, `AUX`, `NUL`, `CONIN$`, `CONOUT$`, `CLOCK$`,
/// `COM0`–`COM9`, `LPT0`–`LPT9`).
fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end();
    let upper = stem.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
    ) {
        return true;
    }
    upper.strip_prefix("COM").or_else(|| upper.strip_prefix("LPT"))
        .is_some_and(|digit| matches!(digit, "¹" | "²" | "³")
            || (digit.len() == 1 && digit.as_bytes()[0].is_ascii_digit()))
}

/// Sanitize a single filename/directory component (must not contain path separators, NUL, or
/// traversal). Replaces forbidden characters, trims trailing dots/spaces, neutralizes Windows
/// reserved device names, and truncates safely to `MAX_COMPONENT_BYTES` on a UTF-8 boundary.
pub fn sanitize_filename_component(raw: &str) -> Result<String, SanitizeError> {
    if raw.is_empty() {
        return Err(SanitizeError::EmptyComponent);
    }
    if raw.contains('\0') {
        return Err(SanitizeError::NullByte);
    }
    if raw == "." || raw == ".." {
        return Err(SanitizeError::Traversal(raw.to_string()));
    }
    if raw.contains('/') || raw.contains('\\') {
        return Err(SanitizeError::Traversal(raw.to_string()));
    }

    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let forbidden = ch.is_control()
            || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*');
        if forbidden {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }

    // Windows strips trailing dots and spaces, which can turn "CON .txt" or "foo." into reserved
    // or colliding names.
    let trimmed = cleaned.trim_end_matches([' ', '.']);
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err(SanitizeError::EmptyComponent);
    }

    let mut safe = if is_windows_reserved_name(trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed.to_string()
    };

    if safe.len() > MAX_COMPONENT_BYTES {
        safe = truncate_preserving_ext(&safe, MAX_COMPONENT_BYTES);
    }
    // Re-check after truncation in case truncation exposed trailing dot/space or reserved stem.
    let safe_trimmed = safe.trim_end_matches([' ', '.']).to_string();
    if safe_trimmed.is_empty() || safe_trimmed == "." || safe_trimmed == ".." {
        return Err(SanitizeError::EmptyComponent);
    }
    if is_windows_reserved_name(&safe_trimmed) {
        Ok(format!("_{safe_trimmed}"))
    } else {
        Ok(safe_trimmed)
    }
}

fn truncate_preserving_ext(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }
    if let Some((stem, ext)) = split_stem_ext(name) {
        if !ext.is_empty() && ext.len() + 2 < max_bytes {
            let max_stem = max_bytes - ext.len() - 1;
            let cut = floor_char_boundary(stem, max_stem);
            if cut > 0 {
                return format!("{}.{}", &stem[..cut], ext);
            }
        }
    }
    let cut = floor_char_boundary(name, max_bytes);
    name[..cut].to_string()
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut i = max_bytes;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Validate and sanitize an untrusted relative transfer path (with `/` separators).
///
/// Rejects:
/// - Empty paths or embedded NUL bytes
/// - Absolute paths (`/etc/passwd`, `\Windows`, `\\server\share`, `C:\foo`, `C:foo`)
/// - Any `.` or `..` traversal component
/// - Empty segments (e.g. `foo//bar` or trailing slash)
///
/// Returns a safe relative [`PathBuf`] guaranteed to stay strictly inside the target root.
pub fn validate_and_sanitize_rel_path(raw: &str) -> Result<PathBuf, SanitizeError> {
    if raw.is_empty() {
        return Err(SanitizeError::EmptyPath);
    }
    if raw.contains('\0') {
        return Err(SanitizeError::NullByte);
    }
    // Reject leading slashes/backslashes (POSIX absolute, Windows root-relative, UNC paths).
    if raw.starts_with('/') || raw.starts_with('\\') {
        return Err(SanitizeError::AbsolutePath(raw.to_string()));
    }
    // Reject Windows drive-letter prefixes such as `C:\foo`, `C:/foo`, or drive-relative `C:foo`.
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(SanitizeError::AbsolutePath(raw.to_string()));
    }

    let mut out = PathBuf::new();
    let mut depth = 0usize;
    for segment in raw.split(['/', '\\']) {
        if segment.is_empty() {
            return Err(SanitizeError::EmptyComponent);
        }
        if segment == "." || segment == ".." {
            return Err(SanitizeError::Traversal(raw.to_string()));
        }
        depth += 1;
        if depth > MAX_RELATIVE_PATH_DEPTH {
            return Err(SanitizeError::TooDeep {
                depth,
                max: MAX_RELATIVE_PATH_DEPTH,
            });
        }
        let clean = sanitize_filename_component(segment)?;
        out.push(clean);
    }

    if out.as_os_str().is_empty() {
        return Err(SanitizeError::EmptyPath);
    }
    Ok(out)
}

/// Best-effort single-entry name sanitizer (never fails; falls back to `"file"`).
pub fn sanitize_entry_name(raw: &str) -> String {
    let base = raw
        .rsplit(['/', '\\'])
        .find(|s| !s.is_empty() && *s != "." && *s != "..")
        .unwrap_or("file");
    sanitize_filename_component(base).unwrap_or_else(|_| "file".to_string())
}

/// Split `name` into `(stem, ext)` where dotfiles like `.env` have no extension (`(".env", "")`).
fn split_stem_ext(name: &str) -> Option<(&str, &str)> {
    let dot = name.rfind('.')?;
    if dot == 0 || dot + 1 >= name.len() {
        return None;
    }
    Some((&name[..dot], &name[dot + 1..]))
}

/// Build the `n`-th collision candidate for `name` (`n == 0` → `name`; `n >= 1` → `"stem (n).ext"`
/// or `"name (n)"`).
fn collision_candidate(name: &str, n: u32) -> String {
    if n == 0 {
        return name.to_string();
    }
    match split_stem_ext(name) {
        Some((stem, ext)) => format!("{stem} ({n}).{ext}"),
        None => format!("{name} ({n})"),
    }
}

/// Returns `true` if *any* filesystem entry (including a dangling symlink) occupies `path`.
#[inline]
fn path_occupied(path: &Path) -> bool {
    match fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(err) => err.kind() != io::ErrorKind::NotFound,
    }
}

// A destination selected as free can be occupied before the rename.
#[cfg(target_os = "macos")]
pub(crate) fn rename_to_free_path(src: &Path, dst: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let src = CString::new(src.as_os_str().as_bytes())?;
    let dst = CString::new(dst.as_os_str().as_bytes())?;
    if unsafe { libc::renamex_np(src.as_ptr(), dst.as_ptr(), libc::RENAME_EXCL) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn rename_to_free_path(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::MoveFileW;
    // canonicalize supplies the extended path prefix for long staging paths.
    let src = fs::canonicalize(src)?;
    let dst = fs::canonicalize(dst.parent().ok_or(io::ErrorKind::InvalidInput)?)?
        .join(dst.file_name().ok_or(io::ErrorKind::InvalidInput)?);
    let wide = |p: &Path| p.as_os_str().encode_wide().chain(Some(0)).collect::<Vec<_>>();
    let (src, dst) = (wide(&src), wide(&dst));
    unsafe { MoveFileW(PCWSTR(src.as_ptr()), PCWSTR(dst.as_ptr())) }
        .map_err(|err| io::Error::from_raw_os_error(err.code().0 & 0xffff))
}

#[cfg(not(any(windows, target_os = "macos")))]
use fs::rename as rename_to_free_path;

/// Choose a non-colliding path inside `dest_dir` for `name`, appending `" (1)"`, `" (2)"`, ...
/// before any file extension when a file, directory, or symlink already exists.
pub fn unique_destination_path(dest_dir: &Path, name: &str) -> PathBuf {
    let safe_name = sanitize_entry_name(name);
    for n in 0u32..100_000 {
        let candidate = dest_dir.join(collision_candidate(&safe_name, n));
        if !path_occupied(&candidate) {
            return candidate;
        }
    }
    // Extreme fallback: incorporate a timestamp-like nonce.
    let fallback = format!(
        "{safe_name} ({})",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis())
    );
    dest_dir.join(fallback)
}

/// Move a verified staged file or directory into `dest_dir` under `name`, resolving collisions
/// with `" (1)"`, `" (2)"`, ... without overwriting any existing file, directory, or symlink.
pub fn commit_staged_entry(
    staged_path: &Path,
    dest_dir: &Path,
    name: &str,
) -> io::Result<PathBuf> {
    let _guard = COMMIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    fs::create_dir_all(dest_dir)?;
    let safe_name = sanitize_entry_name(name);
    let staged_is_file = fs::symlink_metadata(staged_path)?.is_file();

    for n in 0u32..100_000 {
        let target = dest_dir.join(collision_candidate(&safe_name, n));
        if path_occupied(&target) {
            continue;
        }
        // For regular files, `hard_link` + `remove_file` is strictly non-overwriting on both Unix
        // and Windows (atomically returns AlreadyExists if anything, including a broken symlink,
        // raced into `target`), unlike Unix `rename` which silently clobbers existing files/links.
        if staged_is_file {
            match fs::hard_link(staged_path, &target) {
                Ok(()) => {
                    let _ = fs::remove_file(staged_path);
                    return Ok(target);
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists || path_occupied(&target) => {
                    continue;
                }
                Err(_) => {
                    // Fall through to rename if filesystem doesn't support hard links or crosses devices.
                }
            }
        }
        match rename_to_free_path(staged_path, &target) {
            Ok(()) => return Ok(target),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists || path_occupied(&target) => {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("exhausted collision slots for {safe_name}"),
    ))
}

/// Compute the streaming BLAKE3 digest of a regular file on disk without following symlinks.
pub fn hash_file_blake3(path: &Path) -> io::Result<[u8; 32]> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; HASH_BUF_BYTES];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

/// Commit a verified staged regular file into `dest_dir` under `name`, **reusing** any existing
/// identical file (same size and BLAKE3 hash, never following symlinks) at `name` or `name (n)`
/// instead of creating duplicate copies.
///
/// If an existing entry has different content, preserves it untouched and commits into the next
/// free `"name (n).ext"` slot.
pub fn commit_staged_file_dedup(
    staged_path: &Path,
    dest_dir: &Path,
    name: &str,
    expected_size: u64,
    expected_blake3: &[u8; 32],
) -> io::Result<PathBuf> {
    let _guard = COMMIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    fs::create_dir_all(dest_dir)?;
    let safe_name = sanitize_entry_name(name);

    // 1. Check existing candidate slots for an identical regular file (same size + BLAKE3).
    for n in 0u32..MAX_DEDUP_SCAN {
        let candidate = dest_dir.join(collision_candidate(&safe_name, n));
        let Ok(meta) = fs::symlink_metadata(&candidate) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_file() || meta.len() != expected_size {
            continue;
        }
        if let Ok(existing_hash) = hash_file_blake3(&candidate) {
            if existing_hash == *expected_blake3 {
                let _ = fs::remove_file(staged_path);
                return Ok(candidate);
            }
        }
    }

    // 2. No identical existing file found: commit to first unoccupied slot without overwriting.
    for n in 0u32..100_000 {
        let target = dest_dir.join(collision_candidate(&safe_name, n));
        if path_occupied(&target) {
            continue;
        }
        match fs::hard_link(staged_path, &target) {
            Ok(()) => {
                let _ = fs::remove_file(staged_path);
                return Ok(target);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists || path_occupied(&target) => {
                continue;
            }
            Err(_) => {}
        }
        match rename_to_free_path(staged_path, &target) {
            Ok(()) => return Ok(target),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists || path_occupied(&target) => {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("exhausted collision slots for {safe_name}"),
    ))
}

/// Commit a verified staged directory into `dest_dir` under `name`, **reusing** an existing
/// directory at `name` or `name (n)` whose entire relative file tree matches `expected_entries`
/// `(rel_path_inside_dir, is_dir, size, blake3_hash)` identically (never following symlinks).
pub fn commit_staged_dir_dedup(
    staged_path: &Path,
    dest_dir: &Path,
    name: &str,
    expected_entries: &[(PathBuf, bool, u64, [u8; 32])],
) -> io::Result<PathBuf> {
    let _guard = COMMIT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    fs::create_dir_all(dest_dir)?;
    let safe_name = sanitize_entry_name(name);

    // 1. Check existing candidate directories for an exact content match.
    for n in 0u32..MAX_DEDUP_SCAN {
        let candidate = dest_dir.join(collision_candidate(&safe_name, n));
        let Ok(meta) = fs::symlink_metadata(&candidate) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        if dir_matches_manifest(&candidate, expected_entries) {
            let _ = fs::remove_dir_all(staged_path);
            return Ok(candidate);
        }
    }

    // 2. No identical existing directory found: move into first unoccupied slot.
    for n in 0u32..100_000 {
        let target = dest_dir.join(collision_candidate(&safe_name, n));
        if path_occupied(&target) {
            continue;
        }
        match rename_to_free_path(staged_path, &target) {
            Ok(()) => return Ok(target),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists || path_occupied(&target) => {
                continue;
            }
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("exhausted collision slots for {safe_name}"),
    ))
}

fn dir_matches_manifest(
    root: &Path,
    expected_entries: &[(PathBuf, bool, u64, [u8; 32])],
) -> bool {
    let mut expected: HashMap<PathBuf, (bool, u64, [u8; 32])> =
        HashMap::with_capacity(expected_entries.len());
    for (rel, is_dir, size, hash) in expected_entries {
        if rel.as_os_str().is_empty() {
            continue;
        }
        expected.insert(rel.clone(), (*is_dir, *size, *hash));
    }

    let mut actual_files: Vec<(PathBuf, [u8; 32])> = Vec::new();
    let mut matched = 0usize;
    let mut stack: Vec<(PathBuf, PathBuf)> = vec![(root.to_path_buf(), PathBuf::new())];

    while let Some((disk_dir, rel_dir)) = stack.pop() {
        let Ok(read_dir) = fs::read_dir(&disk_dir) else {
            return false;
        };
        for entry_res in read_dir {
            let Ok(entry) = entry_res else {
                return false;
            };
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                return false;
            };
            if meta.file_type().is_symlink() {
                return false;
            }
            let rel = if rel_dir.as_os_str().is_empty() {
                PathBuf::from(entry.file_name())
            } else {
                rel_dir.join(entry.file_name())
            };
            let Some(&(exp_is_dir, exp_size, exp_hash)) = expected.get(&rel) else {
                return false;
            };
            if meta.is_dir() != exp_is_dir {
                return false;
            }
            if meta.is_dir() {
                matched += 1;
                stack.push((path, rel));
            } else if meta.is_file() {
                if meta.len() != exp_size {
                    return false;
                }
                matched += 1;
                actual_files.push((path, exp_hash));
            } else {
                return false;
            }
        }
    }

    if matched != expected.len() {
        return false;
    }

    // All paths, types, and sizes matched; now verify file contents via BLAKE3.
    for (disk_path, exp_hash) in actual_files {
        match hash_file_blake3(&disk_path) {
            Ok(h) if h == exp_hash => {}
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn occupied_destination_survives_exclusive_publication() {
        let dir = std::env::temp_dir().join(format!("seam-rename-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let src = dir.join("incoming");
        let dst = dir.join("existing");
        fs::write(&src, b"new").unwrap();
        fs::write(&dst, b"keep").unwrap();
        assert!(rename_to_free_path(&src, &dst).is_err());
        assert_eq!(fs::read(&src).unwrap(), b"new");
        assert_eq!(fs::read(&dst).unwrap(), b"keep");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rejects_traversal_and_absolute_paths() {
        assert!(matches!(
            validate_and_sanitize_rel_path(""),
            Err(SanitizeError::EmptyPath)
        ));
        assert!(matches!(
            validate_and_sanitize_rel_path("a\0b.txt"),
            Err(SanitizeError::NullByte)
        ));
        assert!(matches!(
            validate_and_sanitize_rel_path("/etc/passwd"),
            Err(SanitizeError::AbsolutePath(_))
        ));
        assert!(matches!(
            validate_and_sanitize_rel_path("\\Windows\\System32\\cmd.exe"),
            Err(SanitizeError::AbsolutePath(_))
        ));
        assert!(matches!(
            validate_and_sanitize_rel_path("\\\\server\\share\\file.txt"),
            Err(SanitizeError::AbsolutePath(_))
        ));
        assert!(matches!(
            validate_and_sanitize_rel_path("C:\\Users\\evil.exe"),
            Err(SanitizeError::AbsolutePath(_))
        ));
        assert!(matches!(
            validate_and_sanitize_rel_path("d:relative.txt"),
            Err(SanitizeError::AbsolutePath(_))
        ));
        assert!(matches!(
            validate_and_sanitize_rel_path("../secret.txt"),
            Err(SanitizeError::Traversal(_))
        ));
        assert!(matches!(
            validate_and_sanitize_rel_path("dir/../../escape.txt"),
            Err(SanitizeError::Traversal(_))
        ));
        assert!(matches!(
            validate_and_sanitize_rel_path("./file.txt"),
            Err(SanitizeError::Traversal(_))
        ));
        assert!(matches!(
            validate_and_sanitize_rel_path("dir//file.txt"),
            Err(SanitizeError::EmptyComponent)
        ));
    }

    #[test]
    fn sanitizes_windows_reserved_names_and_special_chars() {
        for name in ["COM¹.txt", "lpt²", "Com³.tar.gz"] {
            assert_eq!(sanitize_entry_name(name), format!("_{name}"));
        }
        assert_eq!(
            validate_and_sanitize_rel_path("CON").unwrap(),
            PathBuf::from("_CON")
        );
        assert_eq!(
            validate_and_sanitize_rel_path("con.txt").unwrap(),
            PathBuf::from("_con.txt")
        );
        assert_eq!(
            validate_and_sanitize_rel_path("NUL.tar.gz").unwrap(),
            PathBuf::from("_NUL.tar.gz")
        );
        assert_eq!(
            validate_and_sanitize_rel_path("LPT1.doc").unwrap(),
            PathBuf::from("_LPT1.doc")
        );
        assert_eq!(
            validate_and_sanitize_rel_path("com9").unwrap(),
            PathBuf::from("_com9")
        );
        assert_eq!(
            validate_and_sanitize_rel_path("PRN... ").unwrap(),
            PathBuf::from("_PRN")
        );
        assert_eq!(
            validate_and_sanitize_rel_path("folder/a:b*c?d<e>f|g\"h.txt").unwrap(),
            PathBuf::from("folder").join("a_b_c_d_e_f_g_h.txt")
        );
        assert_eq!(
            validate_and_sanitize_rel_path("report.pdf...  ").unwrap(),
            PathBuf::from("report.pdf")
        );
        // Non-reserved similar names are untouched.
        assert_eq!(
            validate_and_sanitize_rel_path("CONSOLE.log").unwrap(),
            PathBuf::from("CONSOLE.log")
        );
        assert_eq!(
            validate_and_sanitize_rel_path("привіт 🚀.png").unwrap(),
            PathBuf::from("привіт 🚀.png")
        );
        // Additional DOS reserved device names.
        assert_eq!(
            validate_and_sanitize_rel_path("CONIN$.txt").unwrap(),
            PathBuf::from("_CONIN$.txt")
        );
        assert_eq!(
            validate_and_sanitize_rel_path("conout$").unwrap(),
            PathBuf::from("_conout$")
        );
        assert_eq!(
            validate_and_sanitize_rel_path("CLOCK$.dat").unwrap(),
            PathBuf::from("_CLOCK$.dat")
        );
        // Excessive nesting depth rejected cleanly.
        let too_deep = vec!["a"; MAX_RELATIVE_PATH_DEPTH + 1].join("/");
        assert!(matches!(
            validate_and_sanitize_rel_path(&too_deep),
            Err(SanitizeError::TooDeep { .. })
        ));
    }

    #[test]
    fn collision_resolution_appends_numbered_suffix() {
        let tmp = std::env::temp_dir().join(format!(
            "seam-sanitize-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp).unwrap();

        let p0 = unique_destination_path(&tmp, "photo.png");
        assert_eq!(p0, tmp.join("photo.png"));
        fs::write(&p0, b"0").unwrap();

        let p1 = unique_destination_path(&tmp, "photo.png");
        assert_eq!(p1, tmp.join("photo (1).png"));
        fs::write(&p1, b"1").unwrap();

        let p2 = unique_destination_path(&tmp, "photo.png");
        assert_eq!(p2, tmp.join("photo (2).png"));

        // Folders and extensionless names.
        let d0 = unique_destination_path(&tmp, "Project");
        assert_eq!(d0, tmp.join("Project"));
        fs::create_dir_all(&d0).unwrap();
        let d1 = unique_destination_path(&tmp, "Project");
        assert_eq!(d1, tmp.join("Project (1)"));

        // Dotfiles preserve leading dot without treating entire name as extension.
        let h0 = unique_destination_path(&tmp, ".env");
        assert_eq!(h0, tmp.join(".env"));
        fs::write(&h0, b"x").unwrap();
        let h1 = unique_destination_path(&tmp, ".env");
        assert_eq!(h1, tmp.join(".env (1)"));

        // Atomic commit moves staged file cleanly into next free collision slot.
        let staged = tmp.join(".seam-staged-test");
        fs::write(&staged, b"new").unwrap();
        let committed = commit_staged_entry(&staged, &tmp, "photo.png").unwrap();
        assert_eq!(committed, tmp.join("photo (2).png"));
        assert_eq!(fs::read(&committed).unwrap(), b"new");
        assert!(!staged.exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn commit_staged_file_dedup_reuses_identical_file_and_preserves_distinct_files() {
        let tmp = std::env::temp_dir().join(format!(
            "seam-dedup-file-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp).unwrap();

        let payload_a = b"30MB video payload alpha";
        let hash_a = *blake3::hash(payload_a).as_bytes();
        let payload_b = b"different video payload beta!";
        let hash_b = *blake3::hash(payload_b).as_bytes();

        // 1. First arrival creates `clip.mp4`.
        let staged1 = tmp.join(".staged-1");
        fs::write(&staged1, payload_a).unwrap();
        let p1 = commit_staged_file_dedup(
            &staged1,
            &tmp,
            "clip.mp4",
            payload_a.len() as u64,
            &hash_a,
        )
        .unwrap();
        assert_eq!(p1, tmp.join("clip.mp4"));
        assert!(!staged1.exists());

        // 2. Identical copy arriving again MUST reuse `clip.mp4` and NOT create `clip (1).mp4`!
        let staged2 = tmp.join(".staged-2");
        fs::write(&staged2, payload_a).unwrap();
        let p2 = commit_staged_file_dedup(
            &staged2,
            &tmp,
            "clip.mp4",
            payload_a.len() as u64,
            &hash_a,
        )
        .unwrap();
        assert_eq!(p2, tmp.join("clip.mp4"));
        assert!(!staged2.exists());
        assert!(!tmp.join("clip (1).mp4").exists());

        // 3. Different content with same name MUST NOT overwrite `clip.mp4`; creates `clip (1).mp4`.
        let staged3 = tmp.join(".staged-3");
        fs::write(&staged3, payload_b).unwrap();
        let p3 = commit_staged_file_dedup(
            &staged3,
            &tmp,
            "clip.mp4",
            payload_b.len() as u64,
            &hash_b,
        )
        .unwrap();
        assert_eq!(p3, tmp.join("clip (1).mp4"));
        assert_eq!(fs::read(tmp.join("clip.mp4")).unwrap(), payload_a);
        assert_eq!(fs::read(tmp.join("clip (1).mp4")).unwrap(), payload_b);

        // 4. Receiving payload_b again MUST reuse `clip (1).mp4` and NOT create `clip (2).mp4`!
        let staged4 = tmp.join(".staged-4");
        fs::write(&staged4, payload_b).unwrap();
        let p4 = commit_staged_file_dedup(
            &staged4,
            &tmp,
            "clip.mp4",
            payload_b.len() as u64,
            &hash_b,
        )
        .unwrap();
        assert_eq!(p4, tmp.join("clip (1).mp4"));
        assert!(!tmp.join("clip (2).mp4").exists());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn commit_staged_dir_dedup_reuses_identical_directory_and_splits_modified() {
        let tmp = std::env::temp_dir().join(format!(
            "seam-dedup-dir-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&tmp).unwrap();

        let a_bytes = b"hello";
        let b_bytes = b"nested";
        let manifest = vec![
            (
                PathBuf::from("a.txt"),
                false,
                a_bytes.len() as u64,
                *blake3::hash(a_bytes).as_bytes(),
            ),
            (PathBuf::from("sub"), true, 0, [0u8; 32]),
            (
                PathBuf::from("sub").join("b.txt"),
                false,
                b_bytes.len() as u64,
                *blake3::hash(b_bytes).as_bytes(),
            ),
        ];

        let make_staged = |tag: &str, b_content: &[u8]| {
            let s = tmp.join(format!(".staged-{tag}"));
            fs::create_dir_all(s.join("sub")).unwrap();
            fs::write(s.join("a.txt"), a_bytes).unwrap();
            fs::write(s.join("sub").join("b.txt"), b_content).unwrap();
            s
        };

        // First commit creates `Notes`.
        let s1 = make_staged("1", b_bytes);
        let d1 = commit_staged_dir_dedup(&s1, &tmp, "Notes", &manifest).unwrap();
        assert_eq!(d1, tmp.join("Notes"));
        assert!(!s1.exists());

        // Identical directory reuses `Notes` without creating `Notes (1)`.
        let s2 = make_staged("2", b_bytes);
        let d2 = commit_staged_dir_dedup(&s2, &tmp, "Notes", &manifest).unwrap();
        assert_eq!(d2, tmp.join("Notes"));
        assert!(!s2.exists());
        assert!(!tmp.join("Notes (1)").exists());

        // Modified directory creates `Notes (1)`.
        let b_mod = b"nested-v2";
        let manifest_mod = vec![
            (
                PathBuf::from("a.txt"),
                false,
                a_bytes.len() as u64,
                *blake3::hash(a_bytes).as_bytes(),
            ),
            (PathBuf::from("sub"), true, 0, [0u8; 32]),
            (
                PathBuf::from("sub").join("b.txt"),
                false,
                b_mod.len() as u64,
                *blake3::hash(b_mod).as_bytes(),
            ),
        ];
        let s3 = make_staged("3", b_mod);
        let d3 = commit_staged_dir_dedup(&s3, &tmp, "Notes", &manifest_mod).unwrap();
        assert_eq!(d3, tmp.join("Notes (1)"));

        let _ = fs::remove_dir_all(&tmp);
    }
}

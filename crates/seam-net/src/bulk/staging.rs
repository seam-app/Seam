//! Startup cleanup of orphaned `.seam-incoming-<uuid>` staging directories left behind by a
//! crash or force-kill (SEAM-08-16).

use std::fs;
use std::path::Path;
use std::time::SystemTime;

const STAGING_PREFIX: &str = ".seam-incoming-";
const MAX_SWEEP_DEPTH: usize = 64;

/// Returns `true` iff `name` is an exact Seam staging directory name (`.seam-incoming-<uuid>`).
fn is_seam_staging_dir_name(name: &str) -> bool {
    let Some(suffix) = name.strip_prefix(STAGING_PREFIX) else {
        return false;
    };
    // Canonical hyphenated UUID is 36 ASCII characters; parsing ensures we never match arbitrary
    // user-created folders that merely share a prefix.
    suffix.len() == 36 && uuid::Uuid::parse_str(suffix).is_ok()
}

/// Remove a directory tree without ever following symbolic links or Windows junctions.
fn remove_dir_no_follow(dir: &Path, depth: usize) -> std::io::Result<()> {
    if depth > MAX_SWEEP_DEPTH {
        return Err(std::io::Error::other("staging sweep depth limit exceeded"));
    }
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let child_meta = fs::symlink_metadata(&path)?;
        let ft = child_meta.file_type();
        if ft.is_symlink() {
            // Unlink the symlink itself without traversing its target.
            if fs::remove_file(&path).is_err() {
                let _ = fs::remove_dir(&path);
            }
        } else if ft.is_dir() {
            remove_dir_no_follow(&path, depth + 1)?;
        } else {
            fs::remove_file(&path)?;
        }
    }
    fs::remove_dir(dir)
}

/// Sweep orphaned `.seam-incoming-<uuid>` staging directories in `downloads_dir` whose
/// modification time is strictly earlier than `started_before`.
///
/// Safety guarantees:
/// - Only removes entries whose name matches `.seam-incoming-<uuid>`.
/// - Never follows symbolic links or directory junctions (at top level or inside staging dirs).
/// - Never touches directories modified at or after `started_before` (transfers in progress).
/// - Best-effort: ignores I/O errors on individual entries (e.g. locked files).
///
/// Returns the number of stale staging directories removed.
pub fn sweep_stale_incoming_dirs(downloads_dir: &Path, started_before: SystemTime) -> usize {
    let Ok(entries) = fs::read_dir(downloads_dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !is_seam_staging_dir_name(name_str) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            continue;
        }
        let Ok(modified) = meta.modified() else {
            continue;
        };
        if modified >= started_before {
            continue;
        }
        match remove_dir_no_follow(&path, 0) {
            Ok(()) => {
                removed += 1;
            }
            Err(err) => {
                tracing::debug!(path = %path.display(), error = %err, "skipped stale staging dir during startup sweep");
            }
        }
    }
    if removed > 0 {
        tracing::info!(
            removed,
            "swept orphaned .seam-incoming-* staging directories on startup"
        );
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use uuid::Uuid;

    #[test]
    fn sweep_removes_only_stale_seam_staging_dirs_and_preserves_others() {
        let base = std::env::temp_dir().join(format!("seam-sweep-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&base).unwrap();

        // 1. Stale Seam staging dir with nested content -> MUST be removed.
        let stale_dir = base.join(format!(".seam-incoming-{}", Uuid::new_v4()));
        fs::create_dir_all(stale_dir.join("sub")).unwrap();
        fs::write(stale_dir.join("sub").join("partial.bin"), b"1234").unwrap();

        // 2. Non-Seam directories/files -> MUST be preserved.
        let user_dir = base.join("MyFolder");
        fs::create_dir_all(&user_dir).unwrap();
        fs::write(user_dir.join("keep.txt"), b"keep").unwrap();

        let bogus_prefix_dir = base.join(".seam-incoming-not-a-uuid");
        fs::create_dir_all(&bogus_prefix_dir).unwrap();

        let staging_file = base.join(format!(".seam-incoming-{}", Uuid::new_v4()));
        fs::write(&staging_file, b"regular file").unwrap();

        // Cutoff in the future relative to stale_dir, then create an "in-progress" dir after a brief pause.
        let cutoff = SystemTime::now() + Duration::from_secs(10);
        // Actually test in-progress by using a second sweep with cutoff in the past.
        let past_cutoff = SystemTime::now()
            .checked_sub(Duration::from_secs(60))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        assert_eq!(
            sweep_stale_incoming_dirs(&base, past_cutoff),
            0,
            "directories newer than cutoff (in progress) must not be touched"
        );
        assert!(stale_dir.exists());

        // Now sweep with cutoff after stale_dir's mtime.
        assert_eq!(sweep_stale_incoming_dirs(&base, cutoff), 1);
        assert!(!stale_dir.exists(), "stale staging dir must be removed");
        assert!(user_dir.join("keep.txt").exists(), "user dir must be preserved");
        assert!(bogus_prefix_dir.exists(), "non-UUID prefix dir must be preserved");
        assert!(staging_file.exists(), "regular file must be preserved");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sweep_never_follows_symlinked_staging_dir_or_inner_symlink() {
        let base = std::env::temp_dir().join(format!("seam-sweep-sym-{}", Uuid::new_v4()));
        let victim = base.join("victim-outside");
        fs::create_dir_all(&victim).unwrap();
        let victim_file = victim.join("precious.txt");
        fs::write(&victim_file, b"do not delete").unwrap();

        let downloads = base.join("downloads");
        fs::create_dir_all(&downloads).unwrap();

        let top_symlink = downloads.join(format!(".seam-incoming-{}", Uuid::new_v4()));
        let staged_with_inner = downloads.join(format!(".seam-incoming-{}", Uuid::new_v4()));
        fs::create_dir_all(&staged_with_inner).unwrap();
        let inner_symlink = staged_with_inner.join("escape");

        #[cfg(unix)]
        let sym_ok = std::os::unix::fs::symlink(&victim, &top_symlink).is_ok()
            && std::os::unix::fs::symlink(&victim, &inner_symlink).is_ok();
        #[cfg(windows)]
        let sym_ok = std::os::windows::fs::symlink_dir(&victim, &top_symlink).is_ok()
            && std::os::windows::fs::symlink_dir(&victim, &inner_symlink).is_ok();

        let cutoff = SystemTime::now() + Duration::from_secs(10);
        let removed = sweep_stale_incoming_dirs(&downloads, cutoff);
        if sym_ok {
            // Top-level symlink skipped; staged_with_inner removed without touching victim!
            assert_eq!(removed, 1);
            assert!(
                fs::symlink_metadata(&top_symlink).is_ok(),
                "top-level symlink must be skipped, never followed"
            );
            assert!(!staged_with_inner.exists());
            assert!(
                victim_file.exists(),
                "symlink target outside staging dir must never be deleted"
            );
        }

        let _ = fs::remove_dir_all(&base);
    }
}

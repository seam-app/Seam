//! What a disk can still take: free space, and the largest single file (FAT32 stops at 4 GiB).
//! Asked before a drag is accepted, behind a trait so that tests can give any answer.
//!
//! Windows: run by the tests on this PC. macOS and Linux: type-checked only.

use std::path::Path;

/// The largest file FAT32 holds: 4 GiB less one byte.
pub const FAT32_MAX_FILE_BYTES: u64 = u32::MAX as u64;

pub trait DiskProbe: Send + Sync {
    /// Bytes this user can still write under `dir`. `None`: not known, and then not a reason
    /// to refuse.
    fn free_bytes(&self, dir: &Path) -> Option<u64>;
    /// The largest single file the file system of `dir` holds, when it has such a limit.
    fn max_file_bytes(&self, dir: &Path) -> Option<u64>;
}

/// The real disk.
#[derive(Debug, Default)]
pub struct SystemDisk;

/// `dir` may not exist yet (`Downloads/Seam` is made on first use): ask its nearest ancestor.
fn existing(dir: &Path) -> Option<&Path> {
    dir.ancestors().find(|p| p.is_dir())
}

#[cfg(windows)]
mod sys {
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(dir: *const u16, free_to_caller: *mut u64, total: *mut u64, free: *mut u64) -> i32;
        fn GetVolumePathNameW(file: *const u16, root: *mut u16, len: u32) -> i32;
        fn GetVolumeInformationW(
            root: *const u16,
            name: *mut u16,
            name_len: u32,
            serial: *mut u32,
            max_component: *mut u32,
            flags: *mut u32,
            fs_name: *mut u16,
            fs_name_len: u32,
        ) -> i32;
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain(std::iter::once(0)).collect()
    }

    pub fn free_bytes(dir: &Path) -> Option<u64> {
        let dir = wide(dir);
        let mut free = 0u64;
        // SAFETY: `dir` is NUL-terminated and outlives the call; the out pointer is valid.
        let ok = unsafe { GetDiskFreeSpaceExW(dir.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) };
        (ok != 0).then_some(free)
    }

    pub fn file_system(dir: &Path) -> Option<String> {
        let dir = wide(dir);
        let mut root = [0u16; 512];
        let mut name = [0u16; 64];
        // SAFETY: both buffers are valid for the lengths given and `dir` is NUL-terminated.
        unsafe {
            if GetVolumePathNameW(dir.as_ptr(), root.as_mut_ptr(), root.len() as u32) == 0 {
                return None;
            }
            let ok = GetVolumeInformationW(
                root.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                name.as_mut_ptr(),
                name.len() as u32,
            );
            if ok == 0 {
                return None;
            }
        }
        let len = name.iter().position(|c| *c == 0).unwrap_or(name.len());
        Some(String::from_utf16_lossy(&name[..len]))
    }
}

#[cfg(unix)]
mod sys {
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    fn stat(dir: &Path) -> Option<libc::statfs> {
        let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        // SAFETY: `path` is NUL-terminated and `stat` is a plain struct the call fills.
        unsafe {
            let mut stat: libc::statfs = std::mem::zeroed();
            (libc::statfs(path.as_ptr(), &mut stat) == 0).then_some(stat)
        }
    }

    pub fn free_bytes(dir: &Path) -> Option<u64> {
        let stat = stat(dir)?;
        #[allow(clippy::unnecessary_cast)]
        Some((stat.f_bavail as u64).saturating_mul(stat.f_bsize as u64))
    }

    #[cfg(target_os = "macos")]
    pub fn file_system(dir: &Path) -> Option<String> {
        let stat = stat(dir)?;
        let name: Vec<u8> = stat.f_fstypename.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
        // macOS calls FAT12, FAT16 and FAT32 alike "msdos".
        Some(if name == b"msdos" { "FAT32".into() } else { String::from_utf8_lossy(&name).into_owned() })
    }

    #[cfg(not(target_os = "macos"))]
    pub fn file_system(dir: &Path) -> Option<String> {
        const MSDOS_SUPER_MAGIC: i64 = 0x4d44;
        let stat = stat(dir)?;
        #[allow(clippy::unnecessary_cast)]
        Some(if stat.f_type as i64 == MSDOS_SUPER_MAGIC { "FAT32".into() } else { String::new() })
    }
}

#[cfg(not(any(windows, unix)))]
mod sys {
    use std::path::Path;

    pub fn free_bytes(_dir: &Path) -> Option<u64> {
        None
    }

    pub fn file_system(_dir: &Path) -> Option<String> {
        None
    }
}

impl DiskProbe for SystemDisk {
    fn free_bytes(&self, dir: &Path) -> Option<u64> {
        sys::free_bytes(existing(dir)?)
    }

    fn max_file_bytes(&self, dir: &Path) -> Option<u64> {
        let name = sys::file_system(existing(dir)?)?;
        // "FAT" is FAT12 and FAT16, whose files are smaller still; exFAT has no such limit.
        (name.eq_ignore_ascii_case("FAT32") || name.eq_ignore_ascii_case("FAT")).then_some(FAT32_MAX_FILE_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_real_disk_answers_for_a_folder_that_does_not_exist_yet() {
        let dir = std::env::temp_dir().join("seam-disk-probe-missing").join("deeper");
        let free = SystemDisk.free_bytes(&dir);
        #[cfg(any(windows, unix))]
        assert!(free.is_some_and(|bytes| bytes > 0), "the temp folder's disk has free space");
        let _ = free;
        // Whatever the file system is, the answer is no limit or FAT's.
        assert!(matches!(SystemDisk.max_file_bytes(&dir), None | Some(FAT32_MAX_FILE_BYTES)));
        assert_eq!(FAT32_MAX_FILE_BYTES, 4 * 1024 * 1024 * 1024 - 1);
    }
}

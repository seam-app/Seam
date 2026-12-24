//! Export only validated diagnostic fields. No engine state, logger locks or raw lines.
use crate::clipboard::disk_space::{DiskProbe, SystemDisk};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use time::OffsetDateTime;

type Reply<T> = Result<T, &'static str>;
const LIMIT: u64 = 16 << 20;
const DIR: &str = "Seam-logs";

#[derive(Clone, Copy)]
enum Schema {
    Link,
    Overlay,
    Return,
    Audio,
    Update,
    Input,
}
use Schema::*;

// Current before previous. Opening them in that order avoids missing the
// current generation if a rotation takes place during the snapshot.
const SOURCES: &[(&str, Schema)] = &[
    ("link-quality.tsv", Link),
    ("link-quality.previous.tsv", Link),
    ("pointer-overlay.tsv", Overlay),
    ("pointer-overlay.previous.tsv", Overlay),
    ("cursor-return.tsv", Return),
    ("cursor-return.previous.tsv", Return),
    ("audio-delay.tsv", Audio),
    ("audio-delay.previous.tsv", Audio),
    ("update-log.tsv", Update),
    ("update-log.previous.tsv", Update),
    ("input-gauges.tsv", Input),
    ("input-gauges.previous.tsv", Input),
];

impl Schema {
    fn header(self) -> String {
        match self {
            Link => crate::link_diagnostics::COLUMNS.join("\t"),
            Overlay => crate::overlay_diagnostics::COLUMNS.join("\t"),
            Return => seam_platform::standstill::ReturnRow::COLUMNS.join("\t"),
            Audio => "unix_s\trole\tcapture_us\tencode_us\thalf_rtt_us\texcess_transit_us\tqueue_us\tmix_us\tfifo_us\tdevice_us\tstale_frames\tfifo_expired_pairs\tgap_frames\trequest_pairs\treserve_ms".into(),
            Update => "unix_ms\tevent\tfrom\tto\trunning\texe\televated\tdetail".into(),
            Input => crate::input_gauges::HEADER.trim_end().into(),
        }
    }
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn version(s: &str) -> bool {
    let core = if let Some((core, tag)) = s.split_once('-') {
        if !tag
            .split_once('.')
            .is_some_and(|(kind, n)| matches!(kind, "alpha" | "beta" | "rc") && digits(n))
        {
            return false;
        }
        core
    } else {
        s
    };
    core.split('.').count() == 3 && core.split('.').all(digits)
}

fn valid(schema: Schema, key: &str, s: &str) -> bool {
    if s == "-" {
        return true;
    }
    match (schema, key) {
        (Update, "from" | "to" | "running") => version(s),
        (Update, "detail") => {
            matches!(s, "other" | "task-failed")
                || s.strip_prefix("os-error-").is_some_and(|n| {
                    digits(n.strip_prefix('-').unwrap_or(n)) && n.parse::<i32>().is_ok()
                })
                || s.strip_prefix("io-")
                    .is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_alphabetic()))
        }
        (Update, "exe") => matches!(
            s,
            "default"
                | "custom"
                | "programFiles"
                | "temp"
                | "loose"
                | "applications"
                | "appImage"
                | "other"
        ),
        (Update, "event") => matches!(
            s,
            "start" | "launch-failed" | "blocked" | "install-failed" | "applied" | "not-applied"
        ),
        (Audio, "role") => matches!(s, "tx" | "rx"),
        (Return, "watch_end") => matches!(s, "time" | "new_grab" | "emergency"),
        (Return, "repair_end") => matches!(
            s,
            "followed"
                | "expired"
                | "carry_limit"
                | "new_grab"
                | "emergency_release"
                | "refused"
                | "unclear"
                | "button"
        ),
        (Overlay, "event") => matches!(
            s,
            "armed"
                | "disarmed"
                | "reshown"
                | "hidden"
                | "shown"
                | "uncovered"
                | "raised"
                | "still_covered"
                | "replaced"
                | "refreshed"
                | "recreated"
        ),
        (Overlay, "reason") => matches!(
            s,
            "shutdown"
                | "input_blocked"
                | "cursor_elsewhere"
                | "no_peer"
                | "focus_unsettled"
                | "cursor_here"
                | "disarmed"
                | "cursor_unreadable"
                | "switched_off"
                | "os_draws_pointer"
                | "mouse_present"
                | "no_image_idle"
                | "hidden_by_system"
                | "paint_failed"
                | "paint_recovered"
                | "cover_gone"
                | "covered"
                | "unknown_window"
                | "other_window"
                | "system_surface"
                | "moved_by_system"
                | "forced"
                | "no_mouse"
                | "system_change"
                | "window_gone"
                | "create_failed"
                | "create_recovered"
        ),
        _ => digits(s.strip_prefix('-').unwrap_or(s)),
    }
}

#[cfg(windows)]
fn no_redirect(file: &File, directory: bool) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::*;
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
    let handle = file.as_raw_handle();
    // SAFETY: both queries borrow a live handle and write only their sized output.
    unsafe {
        if GetFileInformationByHandle(handle, &mut info) == 0 {
            return Err(io::Error::last_os_error());
        }
        if info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            if GetFileInformationByHandleEx(
                handle,
                FileAttributeTagInfo,
                (&raw mut tag).cast(),
                std::mem::size_of_val(&tag) as u32,
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            // IsReparseTagNameSurrogate includes junctions and symlinks, not cloud placeholders.
            if tag.ReparseTag & 0x2000_0000 != 0 {
                return Ok(false);
            }
        }
    }
    Ok(directory || info.nNumberOfLinks == 1)
}

fn source(path: &Path) -> Reply<(File, u64)> {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.read(true).open(path).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            "absent"
        } else {
            "refused"
        }
    })?;
    let meta = file.metadata().map_err(|_| "refused")?;
    if !meta.is_file() {
        return Err("refused");
    }
    #[cfg(windows)]
    if !no_redirect(&file, false).map_err(|_| "refused")? {
        return Err("refused");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err("refused");
        }
    }
    Ok((file, meta.len()))
}

fn code(err: io::Error) -> &'static str {
    match err.kind() {
        io::ErrorKind::PermissionDenied => "no-access",
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => "disk-full",
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => "no-folder",
        _ => "failed",
    }
}

fn folder(downloads: Option<&Path>, create: bool) -> Reply<PathBuf> {
    let dir = downloads
        .filter(|p| p.is_absolute())
        .ok_or("no-folder")?
        .join(DIR);
    if create {
        match fs::create_dir(&dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(code(e)),
            _ => {}
        }
    }
    if !fs::symlink_metadata(&dir).map_err(code)?.is_dir() {
        return Err("no-folder");
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::*;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
            .open(&dir)
            .map_err(code)?;
        if !no_redirect(&file, true).map_err(code)? {
            return Err("no-folder");
        }
    }
    Ok(dir)
}

// Only retain one bounded line, even when a damaged writer never adds a newline.
fn line(reader: &mut impl BufRead, bytes: &mut Vec<u8>) -> io::Result<Option<u64>> {
    bytes.clear();
    let mut size = 0u64;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            return Ok(None);
        } // Ignore a torn tail.
        let end = buf.iter().position(|&b| b == b'\n');
        let n = end.unwrap_or(buf.len());
        let keep = n.min(1025 - bytes.len());
        bytes.extend_from_slice(&buf[..keep]);
        reader.consume(n + usize::from(end.is_some()));
        size += n as u64;
        if end.is_some() {
            if size <= 1025 && bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
            return Ok(Some(size + 1));
        }
    }
}

#[derive(Default)]
struct Counts {
    rows: u64,
    dropped: u64,
    trimmed: u64,
}

fn section(
    source: File,
    size: u64,
    schema: Schema,
    budget: u64,
    out: &mut impl Write,
) -> io::Result<Counts> {
    let mut reader = BufReader::with_capacity(65536, source.take(size));
    let mut bytes = Vec::with_capacity(1025);
    let mut counts = Counts::default();
    let Some(mut offset) = line(&mut reader, &mut bytes)? else {
        return Ok(counts);
    };
    let known = schema.header();
    let mut keys = Vec::new();
    if let Some(header) = std::str::from_utf8(&bytes)
        .ok()
        .filter(|s| !s.is_empty() && s.len() <= 1024)
    {
        for (i, key) in header.split('\t').enumerate() {
            let safe = known
                .split('\t')
                .find(|&k| k == key)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("col_{}", i + 1));
            keys.push(safe);
        }
        writeln!(out, "{}", keys.join("\t"))?;
    } else {
        counts.dropped += 1;
    }
    let mut clean = String::with_capacity(2048);
    while let Some(n) = line(&mut reader, &mut bytes)? {
        let remaining = size - offset;
        offset += n;
        let Some(row) = std::str::from_utf8(&bytes).ok().filter(|s| s.len() <= 1024) else {
            counts.dropped += 1;
            continue;
        };
        if row.split('\t').count() != keys.len() || row.split('\t').any(str::is_empty) {
            counts.dropped += 1;
            continue;
        }
        if remaining > budget {
            counts.trimmed += 1;
            continue;
        }
        clean.clear();
        for (i, (key, field)) in keys.iter().zip(row.split('\t')).enumerate() {
            if i > 0 {
                clean.push('\t');
            }
            clean.push_str(if valid(schema, key, field) {
                field
            } else {
                "?"
            });
        }
        writeln!(out, "{clean}")?;
        counts.rows += 1;
    }
    Ok(counts)
}

struct Snapshot {
    name: &'static str,
    schema: Schema,
    file: Reply<(File, u64)>,
}

fn snapshot(root: &Path) -> Vec<Snapshot> {
    SOURCES
        .iter()
        .map(|&(name, schema)| Snapshot {
            name,
            schema,
            file: source(&root.join(name)),
        })
        .collect()
}

fn render(out: &mut impl Write, sources: Vec<Snapshot>, stamp: &str) -> Reply<usize> {
    writeln!(
        out,
        "# Seam {} {} UTC {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        stamp
    )
    .map_err(code)?;
    // Reserve 16 KiB per file for the worst expanded header and counts.
    // Share spare room among oversized logs, keeping each log's tail.
    let mut room = LIMIT - (SOURCES.len() as u64 * 16384);
    let mut sizes: Vec<_> = sources
        .iter()
        .filter_map(|s| s.file.as_ref().ok().map(|f| f.1))
        .collect();
    sizes.sort_unstable();
    let files = sizes.len();
    let mut cap = room;
    for (i, size) in sizes.into_iter().enumerate() {
        cap = room / (files - i) as u64;
        if size > cap {
            break;
        }
        room -= size;
    }
    let mut data = false;
    for Snapshot { name, schema, file } in sources {
        let (file, size) = match file {
            Ok(opened) => opened,
            Err(status) => {
                writeln!(out, "# {name} {status} rows=0 dropped=0").map_err(code)?;
                continue;
            }
        };
        writeln!(out, "# {name}").map_err(code)?;
        let counts = section(file, size, schema, cap, out).map_err(code)?;
        data |= counts.rows + counts.dropped > 0;
        writeln!(
            out,
            "# {name} rows={} dropped={} trimmed_oldest={}",
            counts.rows, counts.dropped, counts.trimmed
        )
        .map_err(code)?;
    }
    if !data {
        return Err("nothing");
    }
    writeln!(out, "# end").map_err(code)?;
    Ok(files)
}

fn stamp(now: OffsetDateTime) -> String {
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}Z",
        now.year(),
        now.month() as u8,
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

#[derive(Debug, serde::Serialize)]
pub struct Saved {
    pub path: String,
    pub files: usize,
    pub bytes: u64,
}

fn write_new(
    dir: &Path,
    stamp: &str,
    write: impl FnOnce(&mut BufWriter<File>) -> Reply<usize>,
) -> Reply<Saved> {
    let mut count = 0;
    for entry in fs::read_dir(dir).map_err(code)? {
        let name = entry.map_err(code)?.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("Seam-logs-") && name.ends_with(".txt") {
            count += 1;
            if count >= 20 {
                return Err("too-many");
            }
        }
    }
    if SystemDisk
        .free_bytes(dir)
        .is_some_and(|bytes| bytes < LIMIT)
    {
        return Err("disk-full");
    }
    for i in 1..=9 {
        let suffix = if i == 1 {
            String::new()
        } else {
            format!("-{i}")
        };
        let name = format!("Seam-logs-{stamp}{suffix}.txt");
        let path = dir.join(&name);
        let file = match File::create_new(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(code(e)),
        };
        let mut out = BufWriter::with_capacity(65536, file);
        let result = write(&mut out).and_then(|files| {
            out.flush().map_err(code)?;
            let bytes = out.get_ref().metadata().map_err(code)?.len();
            Ok(Saved {
                path: format!("{DIR}/{name}"),
                files,
                bytes,
            })
        });
        drop(out);
        if result.is_err() {
            let _ = fs::remove_file(path);
        }
        return result;
    }
    Err("failed")
}

#[derive(Default)]
struct State {
    started: Option<Instant>,
    last_downloads: Option<PathBuf>,
}
static STATE: Mutex<State> = Mutex::new(State {
    started: None,
    last_downloads: None,
});

fn save(
    state: &Mutex<State>,
    root: &Path,
    downloads: impl FnOnce() -> Option<PathBuf>,
    now: OffsetDateTime,
) -> Reply<Saved> {
    let mut guard = state.try_lock().map_err(|_| "busy")?;
    if guard
        .started
        .is_some_and(|start| start.elapsed() < Duration::from_secs(10))
    {
        return Err("too-soon");
    }
    guard.started = Some(Instant::now());
    let stamp = stamp(now);
    let downloads = downloads();
    let dir = folder(downloads.as_deref(), true)?;
    let result = write_new(&dir, &stamp, |out| render(out, snapshot(root), &stamp));
    if result.is_ok() {
        guard.last_downloads = downloads;
    }
    if matches!(result, Err("too-many")) {
        guard.last_downloads = None;
    }
    result
}

/// Uses the same settings root as the bridge, independent of engine startup.
pub fn save_diagnostics() -> Reply<Saved> {
    let root = crate::default_config_dir();
    #[cfg(debug_assertions)]
    let root = std::env::var_os("SEAM_DEBUG_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or(root);
    save(&STATE, &root, dirs::download_dir, OffsetDateTime::now_utc())
}

fn show(
    state: &Mutex<State>,
    downloads: impl FnOnce() -> Option<PathBuf>,
    launch: impl FnOnce(&Path) -> Reply<()>,
) -> Reply<()> {
    let last = state.try_lock().map_err(|_| "busy")?.last_downloads.clone();
    let downloads = last.or_else(downloads);
    launch(&folder(downloads.as_deref(), false)?)
}

pub fn show_diagnostics_folder(launch: impl FnOnce(&Path) -> Reply<()>) -> Reply<()> {
    show(&STATE, dirs::download_dir, launch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    const MARK: &str = "planted-person";
    const STAMP: &str = "20261224T120000Z";
    fn export(root: &Path) -> (Saved, String) {
        let dir = folder(Some(root), true).unwrap();
        let result = write_new(&dir, STAMP, |out| render(out, snapshot(root), STAMP)).unwrap();
        let text = fs::read_to_string(root.join(&result.path)).unwrap();
        assert!(text.ends_with("# end\n"));
        assert_eq!(result.bytes as usize, text.len());
        assert!(!text.contains(MARK));
        assert!(!text.contains(root.to_string_lossy().as_ref()));
        assert!(!serde_json::to_string(&result).unwrap().contains(MARK));
        (result, text)
    }

    #[test]
    fn only_fixed_sources_and_valid_fields_leave_the_folder() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join(MARK);
        fs::create_dir(&root).unwrap();
        for name in [
            "config.json",
            "identity.json",
            "focus-trace.log",
            "link-quality.tsv.bak",
            "update-restart.json",
        ] {
            fs::write(root.join(name), MARK).unwrap();
        }
        let mut bad = format!("unix_s\t{MARK}\n1\t-2\n2\t{MARK}\textra\n3\t{MARK}\n4\t127.0.0.1\n")
            .into_bytes();
        bad.extend_from_slice(b"5\t\xff\n");
        bad.extend(vec![b'1'; 1 << 20]);
        bad.extend_from_slice(b"\n7\t8");
        fs::write(root.join("link-quality.tsv"), bad).unwrap();
        fs::write(
            root.join("update-log.tsv"),
            format!(
                "{}\n1\t{MARK}\t0.8.6-somename\thttps://{MARK}\t0.8.6\tunknown\t-\t/{MARK}\n",
                Update.header()
            ),
        )
        .unwrap();
        let (result, text) = export(&root);
        assert_eq!(result.path, format!("{DIR}/Seam-logs-{STAMP}.txt"));
        assert_eq!(result.files, 2);
        assert!(
            text.contains("unix_s\tcol_2\n1\t-2\n3\t?\n4\t?\n# link-quality.tsv rows=3 dropped=3")
        );
        assert!(text.contains("1\t?\t?\t?\t0.8.6\t?\t-\t?\n"));
        assert!(text.contains("# cursor-return.tsv absent rows=0 dropped=0"));
        for secret in ["127.0.0.1", "somename", "unknown", "https://"] {
            assert!(!text.contains(secret));
        }
    }

    #[test]
    fn hard_link_and_directory_are_refused() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("marker"), "unix_s\n123456789\n").unwrap();
        fs::hard_link(root.join("marker"), root.join("link-quality.tsv")).unwrap();
        fs::create_dir(root.join("audio-delay.tsv")).unwrap();
        fs::write(root.join("input-gauges.tsv"), "unix_s\n11\n").unwrap();
        let (saved, text) = export(root);
        assert_eq!(saved.files, 1);
        assert!(!text.contains("123456789"));
        assert!(text.contains("# link-quality.tsv refused rows=0 dropped=0"));
        assert!(text.contains("# audio-delay.tsv refused rows=0 dropped=0"));
        assert!(text.contains("# cursor-return.tsv absent rows=0 dropped=0"));
    }

    #[cfg(windows)]
    #[test]
    fn exclusively_locked_file_is_refused() {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("input-gauges.tsv"), "unix_s\n11\n").unwrap();
        let path = root.join("link-quality.tsv");
        fs::write(&path, "unix_s\n123456789\n").unwrap();
        let _locked = OpenOptions::new().read(true).share_mode(0).open(path).unwrap();
        let (saved, text) = export(root);
        assert_eq!(saved.files, 1);
        assert!(!text.contains("123456789"));
        assert!(text.contains("# link-quality.tsv refused rows=0 dropped=0"));
    }

    #[cfg(unix)]
    #[test]
    fn fifo_is_not_read() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("audio-delay.tsv");
        let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: a valid, terminated temporary path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(matches!(source(&path), Err("refused")));
    }

    #[test]
    #[cfg_attr(windows, ignore = "requires Developer Mode or symbolic link privilege")]
    fn symlink_sources_are_refused() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        fs::write(root.join("marker"), "unix_s\n123456789\n").unwrap();
        #[cfg(unix)]
        use std::os::unix::fs::symlink;
        #[cfg(windows)]
        use std::os::windows::fs::symlink_file as symlink;
        symlink(root.join("marker"), root.join("link-quality.tsv")).unwrap();
        fs::write(root.join("input-gauges.tsv"), "unix_s\n11\n").unwrap();
        let (saved, text) = export(root);
        assert_eq!(saved.files, 1);
        assert!(!text.contains("123456789"));
        assert!(text.contains("# link-quality.tsv refused rows=0 dropped=0"));
    }

    // Directory junctions need no symlink privilege. Build a mount-point
    // REPARSE_DATA_BUFFER only for the two new temporary test directories.
    #[cfg(windows)]
    fn junction(target: &Path, link: impl AsRef<Path>) -> io::Result<()> {
        use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        };
        use windows_sys::Win32::System::IO::DeviceIoControl;
        let link = link.as_ref();
        fs::create_dir(link)?;
        let handle = OpenOptions::new()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(link)?;
        let name: Vec<u16> = r"\??\"
            .encode_utf16()
            .chain(target.as_os_str().encode_wide())
            .collect();
        let bytes = u16::try_from(name.len() * 2).unwrap();
        let mut data = vec![3u16, 0xa000, bytes + 12, 0, 0, bytes, bytes + 2, 0];
        data.extend(name);
        data.extend([0, 0]);
        // SAFETY: the synchronous request borrows a live directory handle
        // and a buffer sized to include both terminating wide zeros.
        let ok = unsafe {
            DeviceIoControl(
                handle.as_raw_handle(),
                0x900a4,
                data.as_ptr().cast(),
                (data.len() * 2) as u32,
                std::ptr::null_mut(),
                0,
                &mut 0,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[test]
    fn redirected_downloads_allowed_but_redirected_child_refused() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let downloads = root.join("downloads");
        let redirected = root.join("redirected");
        let outside = root.join("outside");
        fs::create_dir(&redirected).unwrap();
        fs::create_dir(&outside).unwrap();
        #[cfg(windows)]
        use self::junction as symlink;
        #[cfg(unix)]
        use std::os::unix::fs::symlink;
        symlink(&redirected, &downloads).unwrap();
        assert!(folder(Some(&downloads), true).is_ok());
        fs::remove_dir(redirected.join(DIR)).unwrap();
        symlink(&outside, redirected.join(DIR)).unwrap();
        for create in [false, true] {
            assert_eq!(folder(Some(&downloads), create).unwrap_err(), "no-folder");
        }
        assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
    }

    #[test]
    fn snapshot_ignores_appends_and_survives_rotation() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let path = root.join("link-quality.tsv");
        fs::write(&path, "unix_s\n11\n2").unwrap();
        let previous = root.join("link-quality.previous.tsv");
        fs::write(&previous, "unix_s\n7\n").unwrap();
        let files = snapshot(root);
        let mut logger = OpenOptions::new().append(true).open(&path).unwrap();
        logger.write_all(b"2\n").unwrap();
        fs::remove_file(&previous).unwrap();
        fs::rename(&path, &previous).unwrap();
        fs::write(&path, "unix_s\n33\n").unwrap();
        let mut out = Vec::new();
        render(&mut out, files, STAMP).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("unix_s\n11\n#"));
        assert!(text.contains("unix_s\n7\n#"));
        assert_eq!(fs::read_to_string(previous).unwrap(), "unix_s\n11\n22\n");
        assert_eq!(fs::read_to_string(path).unwrap(), "unix_s\n33\n");
    }

    #[test]
    fn folder_after_restart_or_too_many_is_rechecked_without_creation() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let state = Mutex::new(State::default());
        let downloads = || Some(root.to_owned());
        let check = |path: &Path| {
            assert_eq!(path, root.join(DIR));
            Ok(())
        };
        assert_eq!(show(&state, downloads, |_| panic!()), Err("no-folder"));
        assert!(!root.join(DIR).exists());
        assert_eq!(folder(None, true), Err("no-folder"));
        assert_eq!(folder(Some(Path::new(".")), true), Err("no-folder"));
        let dir = folder(Some(root), true).unwrap();
        show(&state, downloads, check).unwrap();
        for i in 0..20 {
            fs::write(
                dir.join(format!("Seam-logs-20261224T1200{i:02}Z.txt")),
                "kept",
            )
            .unwrap();
        }
        assert_eq!(
            save(&state, root, downloads, OffsetDateTime::UNIX_EPOCH).unwrap_err(),
            "too-many"
        );
        show(&state, downloads, check).unwrap();
        assert_eq!(fs::read_dir(dir).unwrap().count(), 20);
    }

    #[test]
    fn concurrent_save_cooldown_collision_and_write_failure() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let state = Mutex::new(State::default());
        let downloads = || Some(root.to_owned());
        let now = OffsetDateTime::UNIX_EPOCH;
        let save_now = || save(&state, root, downloads, now);
        fs::write(root.join("audio-delay.tsv"), "unix_s\n1\n").unwrap();
        let first = save(
            &state,
            root,
            || {
                assert_eq!(save_now().unwrap_err(), "busy");
                downloads()
            },
            now,
        )
        .unwrap();
        assert_eq!(first.path, "Seam-logs/Seam-logs-19700101T000000Z.txt");
        assert_eq!(save_now().unwrap_err(), "too-soon");
        show(
            &state,
            || panic!(),
            |p| {
                assert_eq!(p, root.join(DIR));
                Ok(())
            },
        )
        .unwrap();
        let dir = root.join(DIR);
        for i in 2..=9 {
            let saved =
                write_new(&dir, &stamp(now), |out| render(out, snapshot(root), STAMP)).unwrap();
            assert!(saved.path.ends_with(&format!("-{i}.txt")));
        }
        assert_eq!(
            write_new(&dir, &stamp(now), |_| panic!()).unwrap_err(),
            "failed"
        );
        let error = write_new(&dir, STAMP, |out| {
            out.write_all(&[0; 128 * 1024]).unwrap();
            Err(code(io::Error::new(io::ErrorKind::StorageFull, MARK)))
        })
        .unwrap_err();
        assert_eq!(error, "disk-full");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 9);
        assert!(fs::read_to_string(root.join(first.path))
            .unwrap()
            .ends_with("# end\n"));
        assert_eq!(
            write_new(&dir, STAMP, |out| render(out, vec![], STAMP)).unwrap_err(),
            "nothing"
        );
        assert_eq!(fs::read_dir(dir).unwrap().count(), 9);
    }

    #[test]
    fn full_size_bundle_and_newest_rows_under_cap() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        for &(name, schema) in SOURCES {
            let mut file = BufWriter::new(File::create(root.join(name)).unwrap());
            let header = schema.header();
            let row = sample(schema, &header);
            writeln!(file, "{header}").unwrap();
            let size = match schema {
                Link => 4 << 20,
                Return => 512 << 10,
                Audio | Update => 64 << 10,
                _ => 1 << 20,
            };
            for _ in 0..(size - header.len() - 1) / (row.len() + 1) {
                writeln!(file, "{row}").unwrap();
            }
        }
        let now = Instant::now();
        let saved = save(
            &Mutex::new(State::default()),
            root,
            || Some(root.to_owned()),
            OffsetDateTime::UNIX_EPOCH,
        )
        .unwrap();
        println!(
            "full size: {} files, {} bytes, {:?}",
            saved.files,
            saved.bytes,
            now.elapsed()
        );
        assert!(saved.bytes > 13 << 20 && saved.bytes <= LIMIT);
        let mut file = BufWriter::new(File::create(root.join("link-quality.tsv")).unwrap());
        writeln!(file, "unix_s\n12345678").unwrap();
        let line = "9".repeat(1000);
        for _ in 0..18000 {
            writeln!(file, "{line}").unwrap();
        }
        writeln!(file, "87654321").unwrap();
        drop(file);
        let (saved, text) = export(root);
        assert!(saved.bytes <= LIMIT);
        assert!(text.contains("\n87654321\n"));
        assert!(!text.contains("\n12345678\n"));
        assert!(text
            .lines()
            .any(|l| l.contains("trimmed_oldest=") && !l.ends_with("=0")));
    }

    fn sample(schema: Schema, header: &str) -> String {
        header
            .split('\t')
            .map(|key| match (schema, key) {
                (Link, "udp_qos_result") => "-1",
                (Update, "event") => "start",
                (Update, "from" | "running") => "0.8.6-beta.4",
                (Update, "to") => "0.8.6",
                (Update, "exe") => "programFiles",
                (Update, "detail") => "os-error-5",
                (Overlay, "event") => "armed",
                (Overlay, "reason") => "cursor_here",
                (Audio, "role") => "tx",
                (Return, "watch_end") => "time",
                (Return, "repair_end") => "new_grab",
                _ => "1",
            })
            .collect::<Vec<_>>()
            .join("\t")
    }

    #[test]
    fn all_writers_and_older_link_header_round_trip() {
        // These two writers keep private string literals in other modules.
        for (schema, writer) in [
            (Audio, include_str!("audio/diagnostics.rs")),
            (
                Update,
                include_str!("../../../app/src-tauri/src/update_attempt.rs"),
            ),
        ] {
            assert!(writer.contains(&format!("{:?}", schema.header() + "\n")));
        }
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let mut expected = vec![];
        for &(name, schema) in SOURCES {
            let mut header = schema.header();
            if name == "link-quality.previous.tsv" {
                header = header.split('\t').take(34).collect::<Vec<_>>().join("\t");
            }
            let data = format!("{header}\n{}\n", sample(schema, &header));
            fs::write(root.join(name), &data).unwrap();
            expected.push(data);
        }
        let (_, text) = export(root);
        for data in expected {
            assert!(text.contains(&data));
        }
        for (schema, key, words) in [
            (Update, "event", "start launch-failed blocked install-failed applied not-applied"),
            (Update, "exe", "default custom programFiles temp loose applications appImage other"),
            (Update, "detail", "- other task-failed os-error-5 io-NotFound"),
            (Update, "from", "1.2.3 1.2.3-alpha.0 1.2.3-beta.12 1.2.3-rc.1"),
            (Audio, "role", "rx tx"),
            (Return, "watch_end", "time new_grab emergency"),
            (Return, "repair_end", "- followed expired carry_limit new_grab emergency_release refused unclear button"),
            (Overlay, "event", "armed disarmed reshown hidden shown uncovered raised still_covered replaced refreshed recreated"),
            (Overlay, "reason", "shutdown input_blocked cursor_elsewhere no_peer focus_unsettled cursor_here disarmed cursor_unreadable switched_off os_draws_pointer mouse_present no_image_idle hidden_by_system paint_failed paint_recovered cover_gone covered unknown_window other_window system_surface moved_by_system forced no_mouse system_change window_gone create_failed create_recovered"),
        ] {
            for word in words.split_whitespace() { assert!(valid(schema, key, word), "{word}"); }
        }
    }

    #[test]
    fn fixed_list_and_capabilities() {
        let files: Vec<_> = SOURCES.iter().map(|s| s.0).collect();
        assert_eq!(
            files,
            [
                "link-quality.tsv",
                "link-quality.previous.tsv",
                "pointer-overlay.tsv",
                "pointer-overlay.previous.tsv",
                "cursor-return.tsv",
                "cursor-return.previous.tsv",
                "audio-delay.tsv",
                "audio-delay.previous.tsv",
                "update-log.tsv",
                "update-log.previous.tsv",
                "input-gauges.tsv",
                "input-gauges.previous.tsv"
            ]
        );
        let caps: serde_json::Value = serde_json::from_str(include_str!(
            "../../../app/src-tauri/capabilities/main.json"
        ))
        .unwrap();
        assert_eq!(
            caps,
            serde_json::json!({"identifier":"main","description":"Local Seam desktop controls","windows":["main"],"permissions":[
                "core:event:allow-listen","core:event:allow-unlisten","core:window:allow-start-dragging","core:window:allow-minimize",
                "core:window:allow-is-visible","core:window:allow-toggle-maximize","core:window:allow-close","core:window:allow-internal-toggle-maximize"
            ]})
        );
    }
}

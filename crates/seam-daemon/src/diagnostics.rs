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
    #[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
    Crossing,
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
    #[cfg(any(windows, target_os = "macos"))]
    (crate::crossing_diagnostics::CURRENT, Crossing),
    #[cfg(any(windows, target_os = "macos"))]
    (crate::crossing_diagnostics::PREVIOUS, Crossing),
];

impl Schema {
    fn header(self) -> String {
        match self {
            Link => crate::link_diagnostics::header().trim_end().into(),
            Overlay => crate::overlay_diagnostics::COLUMNS.join("\t"),
            Return => seam_platform::standstill::ReturnRow::COLUMNS.join("\t"),
            Audio => "unix_s\trole\tcapture_us\tencode_us\thalf_rtt_us\texcess_transit_us\tqueue_us\tmix_us\tfifo_us\tdevice_us\tstale_frames\tfifo_expired_pairs\tgap_frames\trequest_pairs\treserve_ms".into(),
            Update => "unix_ms\tevent\tfrom\tto\trunning\texe\televated\tdetail".into(),
            Input => crate::input_gauges::HEADER.trim_end().into(),
            Crossing => crate::crossing_diagnostics::COLUMNS.join("\t"),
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

// The Windows updater has always formatted non-OS errors as io-<ErrorKind Debug>.
// Unknown future kinds stay private until added here.
const IO_ERROR_KINDS: &[&str] = &[
    "NotFound", "PermissionDenied", "ConnectionRefused", "ConnectionReset",
    "HostUnreachable", "NetworkUnreachable", "ConnectionAborted", "NotConnected",
    "AddrInUse", "AddrNotAvailable", "NetworkDown", "BrokenPipe",
    "AlreadyExists", "WouldBlock", "NotADirectory", "IsADirectory",
    "DirectoryNotEmpty", "ReadOnlyFilesystem", "FilesystemLoop", "StaleNetworkFileHandle",
    "InvalidInput", "InvalidData", "TimedOut", "WriteZero",
    "StorageFull", "NotSeekable", "QuotaExceeded", "FileTooLarge",
    "ResourceBusy", "ExecutableFileBusy", "Deadlock", "CrossesDevices",
    "TooManyLinks", "InvalidFilename", "ArgumentListTooLong", "Interrupted",
    "Unsupported", "UnexpectedEof", "OutOfMemory", "InProgress",
    "TooManyOpenFiles", "InputOutputError", "Other", "Uncategorized",
];

fn valid(schema: Schema, key: &str, s: &str) -> bool {
    if matches!(schema, Crossing) {
        return crate::crossing_diagnostics::valid(key, s);
    }
    if matches!(schema, Link) {
        match key {
            "peer_udp_report" => return matches!(s, "0" | "1" | "2"),
            "udp_port_changed" => return matches!(s, "-1" | "0" | "1"),
            "if_kind" => return s == "-1" || matches!(s.as_bytes(), [b'1'..=b'8']),
            "tcp_kind" | "udp_kind" => return s == "-1" || matches!(s.as_bytes(), [b'1'..=b'9']),
            _ => {}
        }
    }
    if (matches!(schema, Link) && seam_net::gauges::COLUMNS.contains(&key))
        || (matches!(schema, Input) && matches!(key, "gap_max_us_all" | "gap_over_250ms_n" | "open_gap_us" | "grab_reports_n"))
    {
        return s == "-1" || (digits(s) && s.parse::<u64>().is_ok());
    }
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
                || s.strip_prefix("io-").is_some_and(|kind| IO_ERROR_KINDS.contains(&kind))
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
    open_diagnostic(path, false)
}

pub(crate) fn open_diagnostic(path: &Path, append: bool) -> Reply<(File, u64)> {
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
    let file = options.read(true).append(append).open(path).map_err(|err| {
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

// Allow all current link counters to reach their widest 64-bit decimal
// representation at once. Only the trusted schema determines the bound.
const LINK_ROW_LIMIT: usize =
    (crate::link_diagnostics::COLUMNS.len() + seam_net::gauges::COLUMNS.len()) * 21 - 1;
const _: () = assert!(LINK_ROW_LIMIT <= 4096);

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
        let keep = n.min(4097 - bytes.len());
        bytes.extend_from_slice(&buf[..keep]);
        reader.consume(n + usize::from(end.is_some()));
        size += n as u64;
        if end.is_some() {
            if size <= 4097 && bytes.last() == Some(&b'\r') {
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
    let mut bytes = Vec::with_capacity(4097);
    let mut counts = Counts::default();
    let Some(mut offset) = line(&mut reader, &mut bytes)? else {
        return Ok(counts);
    };
    let known = schema.header();
    let mut keys = Vec::new();
    if let Some(header) = std::str::from_utf8(&bytes)
        .ok()
        .filter(|s| {
            if matches!(schema, Crossing) {
                // Only the complete previous schema can accompany the current file.
                return *s == known || known.strip_suffix("\tlarge_pre\tlarge_post") == Some(*s);
            }
            !s.is_empty() && (s.len() <= 1024 || (matches!(schema, Link) && s.len() <= 4096
                && known.strip_prefix(*s).is_some_and(|rest| rest.is_empty() || rest.starts_with('\t'))))
        })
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
    let row_limit = if matches!(schema, Link) { LINK_ROW_LIMIT } else { 1024 };
    let mut clean = String::with_capacity(row_limit);
    while let Some(n) = line(&mut reader, &mut bytes)? {
        let remaining = size - offset;
        offset += n;
        let Some(row) = std::str::from_utf8(&bytes).ok().filter(|s| s.len() <= row_limit) else {
            counts.dropped += 1;
            continue;
        };
        if row.split('\t').count() != keys.len() || row.split('\t').any(str::is_empty) {
            counts.dropped += 1;
            continue;
        }
        if matches!(schema, Crossing) && !crate::crossing_diagnostics::consistent(row) {
            counts.dropped += 1;
            continue;
        }
        if remaining > budget {
            counts.trimmed += 1;
            continue;
        }
        clean.clear();
        let departure = matches!(schema, Crossing) && row.split('\t').nth(8) != Some("-");
        for (i, (key, field)) in keys.iter().zip(row.split('\t')).enumerate() {
            if i > 0 {
                clean.push('\t');
            }
            // An audio stream can bring an idle link within one key of a rounding boundary.
            // Withhold mixed totals in every exported schema, including rotated files.
            let withheld = matches!(schema, Link)
                && (key.starts_with("col_")
                    || matches!(key.as_str(), "tx_pkts" | "rx_pkts" | "tx_ctrl_bytes"));
            let missing = departure && field == "-" && matches!(key.as_str(), "rule" | "reports");
            if withheld || missing || !valid(schema, key, field) {
                clean.push('?');
                continue;
            }
            clean.push_str(field);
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
    writeln!(out, "# Withheld: tx_pkts, rx_pkts, tx_ctrl_bytes and unidentified link columns (col_N). ? in these columns is not a fault.")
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
    fn crossing_record_sources_only_on_supported_platforms() {
        let enabled = cfg!(any(windows, target_os = "macos"));
        for name in ["cursor-crossing.tsv", "cursor-crossing.previous.tsv"] {
            assert_eq!(SOURCES.iter().any(|&(file, _)| file == name), enabled);
        }
    }

    #[test]
    fn crossing_record_large_counts_require_known_order_and_canonical_values() {
        let header = Crossing.header();
        let sample = sample(Crossing, &header);
        let mut row: Vec<_> = sample.split('\t').collect();
        for (pre, before, after, expected) in [
            ("-", "-", "-", true),
            ("-", "0", "0", false),
            ("0", "0", "5", true),
            ("0", "1", "0", false),
            ("4", "5", "1", false),
            ("5", "5", "5", true),
            ("1000", "5", "0", true),
            ("1001", "5", "0", false),
        ] {
            row[6] = pre;
            row[27] = before;
            row[28] = after;
            assert_eq!(crate::crossing_diagnostics::consistent(&row.join("\t")), expected);
        }
        row[6] = "7";
        for i in [27, 28] {
            for bad in ["-", "6", "-1", "01", "+1", "5.0", MARK] {
                row[i] = bad;
                assert!(!crate::crossing_diagnostics::consistent(&row.join("\t")));
            }
            row[i] = "1";
        }
    }

    #[test]
    fn crossing_record_rejects_partial_or_invalid_endpoints() {
        let header = Crossing.header();
        let sample = sample(Crossing, &header);
        let mut fields: Vec<_> = sample.split('\t').collect();
        for range in [13..17, 17..21] {
            for i in range.clone() {
                for bad in ["-", MARK, "01", "999"] {
                    fields[i] = bad;
                    assert!(!crate::crossing_diagnostics::consistent(&fields.join("\t")));
                }
                fields[i] = "1";
            }
            fields[range].fill("-");
            assert!(crate::crossing_diagnostics::consistent(&fields.join("\t")));
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn crossing_record_exports_only_exact_complete_versions() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let current = Crossing.header();
        let old = current.strip_suffix("\tlarge_pre\tlarge_post").unwrap();
        let current_row = sample(Crossing, &current);
        let old_row = sample(Crossing, old);
        let path = root.join(crate::crossing_diagnostics::CURRENT);
        let previous = root.join(crate::crossing_diagnostics::PREVIOUS);
        for (file, header, row, mixed) in [
            (&path, current.as_str(), &current_row, &old_row),
            (&previous, old, &old_row, &current_row),
        ] {
            let mut data = format!("{header}\n{row}\n{mixed}\n");
            for (i, value) in [(13, "-"), (19, MARK), (25, "2"), (26, "3")] {
                let mut bad: Vec<_> = row.split('\t').collect();
                bad[i] = value;
                data.push_str(&bad.join("\t"));
                data.push('\n');
            }
            fs::write(file, data).unwrap();
        }
        let (_, text) = export(root);
        for header in [old, current.as_str()] {
            assert!(text.lines().any(|line| line == header));
        }
        for row in [&old_row, &current_row] {
            assert_eq!(text.lines().filter(|line| *line == row).count(), 1);
        }
        // Invalid early_doubt is redacted. Bad tuples, inconsistent early
        // counts and a different schema's row must be rejected altogether.
        assert_eq!(text.matches("rows=2 dropped=4").count(), 2);
        assert_eq!(text.lines().filter(|line| line.split('\t').nth(26) == Some("?")).count(), 2);

        for bad in [
            old.trim_end_matches("\tearly_doubt").to_owned(),
            format!("{old}\tlarge_pre"),
            format!("{current}\tmore"),
            old.replace("park\towed", "owed\tpark"),
            current.replace("large_pre\tlarge_post", "large_post\tlarge_pre"),
        ] {
            let data = format!("{bad}\n{}\n", sample(Crossing, &bad));
            fs::write(&path, &data).unwrap();
            fs::write(&previous, &data).unwrap();
            let (_, text) = export(root);
            assert!(!text.contains("unix_ms\tarrived"));
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn crossing_record_refuses_reordered_columns_and_inconsistent_arrival_only_rows() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path();
        let header = Crossing.header();
        let path = root.join(crate::crossing_diagnostics::CURRENT);
        let mut arrival = ["-"; crate::crossing_diagnostics::COLUMNS.len()];
        arrival[..7].copy_from_slice(&["100", "1", "-", "500", "2", "2", "0"]);
        arrival[21..].copy_from_slice(&["0", "3", "0", "0", "4", "2", "0", "1"]);
        let good = arrival.join("\t");
        let mut data = format!("{header}\n{good}\n");
        for col in [7, 9, 10, 11, 12, 17, 18, 19, 20, 21, 22, 23, 24] {
            let mut bad = arrival;
            bad[col] = MARK;
            data.push_str(&(bad.join("\t") + "\n"));
        }
        for early in ["-", "0"] {
            let mut bad = arrival;
            bad[25] = early;
            bad[26] = "1";
            data.push_str(&(bad.join("\t") + "\n"));
        }
        let mut excess = arrival;
        excess[7..10].copy_from_slice(&["7","7","3"]);
        data.push_str(&(excess.join("\t") + "\n"));
        arrival[5] = "3";
        data.push_str(&(arrival.join("\t") + "\n"));
        arrival[8] = "9";
        data.push_str(&(arrival.join("\t") + "\n"));
        fs::write(&path, data).unwrap();
        let (_, text) = export(root);
        assert!(text.contains(&good));
        assert!(text.contains("rows=3 dropped=16"));
        assert!(text.contains("100\t1\t-\t500\t2\t?\t0\t?\t9\t?"));
        assert!(text.contains("100\t1\t-\t500\t2\t?\t0"));
        for bad in [header.replace("park\towed", "owed\tpark"), header.replace("owed", MARK)] {
            fs::write(&path, format!("{bad}\n{good}\n")).unwrap();
            fs::write(root.join("audio-delay.tsv"), "unix_s\n1\n").unwrap();
            let (_, text) = export(root);
            assert!(!text.contains(&good));
        }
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
            text.contains("unix_s\tcol_2\n1\t?\n3\t?\n4\t?\n# link-quality.tsv rows=3 dropped=3")
        );
        assert!(text.contains("1\t?\t?\t?\t0.8.6\t?\t-\t?\n"));
        assert!(text.contains("# cursor-return.tsv absent rows=0 dropped=0"));
        for secret in ["127.0.0.1", "somename", "unknown", "https://"] {
            assert!(!text.contains(secret));
        }
    }

    #[test]
    fn gauge_missing_link_header_withholds_every_unidentified_field() {
        let tmp = TempDir::new().unwrap();
        for name in ["link-quality.tsv", "link-quality.previous.tsv"] {
            fs::write(tmp.path().join(name), "123\t456\t789\n124\t457\t790\n").unwrap();
        }
        let (_, text) = export(tmp.path());
        assert_eq!(text.matches("col_1\tcol_2\tcol_3\n?\t?\t?\n").count(), 2);
    }

    #[test]
    fn gauge_damaged_link_header_withholds_unknown_fields_only_on_links() {
        let tmp = TempDir::new().unwrap();
        for name in ["link-quality.tsv", "link-quality.previous.tsv", "audio-delay.tsv"] {
            fs::write(tmp.path().join(name), "unix_s\ttx_pktx\tcol_3\n5\t457\t790\n").unwrap();
        }
        let (_, text) = export(tmp.path());
        assert_eq!(text.matches("unix_s\tcol_2\tcol_3\n5\t?\t?\n").count(), 2);
        assert!(text.contains("unix_s\tcol_2\tcol_3\n5\t457\t790\n"));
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
                Crossing => 256 << 10,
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
                (Crossing, "dx" | "dy") => "10",
                _ => "1",
            })
            .collect::<Vec<_>>()
            .join("\t")
    }

    #[test]
    fn gauge_exports_preserve_only_the_new_numeric_columns() {
        for (schema, key) in [(Link, "late_rtt_max_us"), (Input, "gap_max_us_all")] {
            assert!(schema.header().split('\t').any(|k| k == key));
            assert!(valid(schema, key, "-1"));
            assert!(valid(schema, key, "2000000"));
            for bad in ["-2", "1.3", "text", "42 ", "-", "18446744073709551616"] {
                assert!(!valid(schema, key, bad));
            }
        }
    }

    #[test]
    fn gauge_udp_export_only_allows_counts_and_flags() {
        for key in ["udp_ka_tx_n", "udp_replay_n", "transport_age_us", "tx_pong_no_n"] {
            assert!(Link.header().split('\t').any(|k| k == key));
            assert!(valid(Link, key, "2000000"));
            assert!(!valid(Link, key, "2e6"));
        }
        for s in ["0", "1", "-1"] {
            assert!(valid(Link, "udp_port_changed", s));
        }
        assert!(!valid(Link, "udp_port_changed", "2"));
    }

    #[test]
    fn gauge_path_export_rejects_addresses_and_unassigned_codes() {
        for (key, limit) in [("tcp_kind",9), ("udp_kind",9), ("if_kind",8)] {
            assert!(Link.header().split('\t').any(|k| k == key));
            assert!(valid(Link,key,"-1"));
            assert!(valid(Link,key,&limit.to_string()));
            assert!(!valid(Link,key,&(limit+1).to_string()));
            for bad in ["0", "127.0.0.1", "::1", "wifi", "001", "4294967295"] {
                assert!(!valid(Link,key,bad));
            }
        }
    }

    #[test]
    fn gauge_wide_link_rows_keep_numbers_and_report_oversize_drops() {
        let tmp = TempDir::new().unwrap();
        let header = Link.header();
        assert!(header.len() > 1024 && header.len() <= 4096);
        // Allow long durations, ten digits for ordinary counters and narrower flags.
        let row = header
            .split('\t')
            .map(|key| match key {
                "transport" | "tcp_kind" | "udp_kind" | "if_kind" | "peer_udp_report" => "2",
                "awdl_rhythm" | "awdl_session" | "udp_port_changed" => "1",
                "udp_qos_result" => "-1",
                "udp_qos_class" => "33",
                "udp_latency_policy" => "4",
                key if key.ends_with("_us") => "123456789012",
                _ => "1234567890",
            })
            .collect::<Vec<_>>()
            .join("\t");
        assert!(row.len() > 1024);
        let full = format!("{}{row}", "0".repeat(LINK_ROW_LIMIT - row.len()));
        let over = format!("0{full}");
        let invalid = row.replacen("1234567890", MARK, 1);
        let timestamp = |schema: Schema| schema.header().split('\t').next().unwrap().to_owned();
        for &(name, schema) in SOURCES {
            let data = if matches!(schema, Link) {
                format!("{header}\n{row}\n{full}\n{over}\n{invalid}\n")
            } else {
                format!("{}\n{}\n{}\n", timestamp(schema), "1".repeat(1024), "1".repeat(1025))
            };
            fs::write(tmp.path().join(name), data).unwrap();
        }
        let (_, text) = export(tmp.path());
        let row = saved_link_row(&header, &row);
        let full = saved_link_row(&header, &full);
        let filtered = row.replacen("1234567890", "?", 1);
        for &(name, schema) in SOURCES {
            let expected = if matches!(schema, Link) {
                format!("{header}\n{row}\n{full}\n{filtered}\n# {name} rows=3 dropped=1")
            } else if matches!(schema, Crossing) {
                // A timestamp alone is not a valid crossing header. Count it and both rows.
                format!("# {name} rows=0 dropped=3")
            } else {
                format!("{}\n{}\n# {name} rows=1 dropped=1", timestamp(schema), "1".repeat(1024))
            };
            assert!(text.contains(&expected), "{name}");
        }
    }

    #[test]
    fn gauge_link_columns_are_motion_only_and_append_the_retirement_count() {
        let header = Link.header();
        assert!(!header.contains("checkpoint_") && !header.contains("queue_peak"));
        assert!(header.ends_with("\tretired_ping_n\tpeer_udp_report\tcall_duration_sum_us"));
        assert!(valid(Link, "retired_ping_n", "12"));
        assert!(!valid(Link, "retired_ping_n", "text"));
    }

    #[test]
    fn gauge_export_accepts_only_complete_long_header_prefixes() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("prefix.tsv");
        let known = Link.header();
        let prefix = known.rsplit_once('\t').unwrap().0;
        assert!(prefix.len() > 1024);
        for (header, accepted) in [
            (prefix.to_string(), true),
            (prefix[..prefix.len() - 1].to_string(), false),
            (format!("{prefix}\tunknown"), false),
            (format!("{prefix}\t"), false),
        ] {
            let data = format!("{header}\n{}\n", sample(Link, &header));
            fs::write(&path, &data).unwrap();
            let mut out = Vec::new();
            let counts = section(File::open(&path).unwrap(), data.len() as u64, Link, u64::MAX, &mut out).unwrap();
            assert_eq!(counts.rows, u64::from(accepted));
            if accepted {
                let row = saved_link_row(&header, &sample(Link, &header));
                assert_eq!(out, format!("{header}\n{row}\n").as_bytes());
            } else {
                assert!(out.is_empty());
            }
        }
    }

    #[test]
    fn gauge_update_detail_refuses_free_text_after_io_prefix() {
        assert!(!valid(Update, "detail", "io-UnknownWord"));
        for kind in IO_ERROR_KINDS {
            assert!(valid(Update, "detail", &format!("io-{kind}")));
        }
        for kind in [io::ErrorKind::InvalidData, io::ErrorKind::NotFound, io::ErrorKind::PermissionDenied,
                     io::ErrorKind::WriteZero, io::ErrorKind::Other] {
            assert!(valid(Update, "detail", &format!("io-{kind:?}")));
        }
    }

    fn saved_link_row(header: &str, row: &str) -> String {
        header.split('\t').zip(row.split('\t')).map(|(key, value)| match key {
            "tx_pkts" | "rx_pkts" | "tx_ctrl_bytes" => "?",
            _ => value,
        }).collect::<Vec<_>>().join("\t")
    }

    #[test]
    fn gauge_export_withholds_key_counts_with_or_without_audio_in_both_link_schemas() {
        let dir = TempDir::new().unwrap();
        let current = Link.header();
        let beta5 = crate::link_diagnostics::COLUMNS.join("\t");
        let mut files = Vec::new();
        for (name, header) in [("link-quality.tsv", &current), ("link-quality.previous.tsv", &beta5)] {
            let example = sample(Link, header);
            let mut data = format!("{header}\n");
            let mut expected = data.clone();
            for base in [18, 118, 119, 120, 121, 122, 123, 124, 125, 126, 127] {
                let mut reference = None;
                for count in [0, 1, 10, 20, 40, 60] {
                    let row = header.split('\t').zip(example.split('\t')).map(|(key, value)| match key {
                        "tx_pkts" | "rx_pkts" => (base + count).to_string(),
                        "tx_ctrl_bytes" => (256 + count * 48).to_string(),
                        "tx_audio_bytes" if base >= 118 => "32000".to_owned(),
                        "tx_input_bytes" | "rx_udp_bytes" => "360".to_owned(),
                        _ => value.to_owned(),
                    }).collect::<Vec<_>>().join("\t");
                    data.push_str(&format!("{row}\n"));
                    let saved = reference.get_or_insert_with(|| saved_link_row(header, &row));
                    expected.push_str(&format!("{saved}\n"));
                }
            }
            let path = dir.path().join(name);
            fs::write(&path, &data).unwrap();
            files.push((path, data, expected));
        }
        let (_, text) = export(dir.path());
        for (path, original, expected) in files {
            assert_eq!(fs::read_to_string(path).unwrap(), original);
            assert!(text.contains(&expected), "exported counts differed");
        }
        assert!(text.contains("# Withheld: tx_pkts, rx_pkts, tx_ctrl_bytes and unidentified link columns (col_N). ? in these columns is not a fault."));
    }

    #[test]
    fn gauge_export_withholds_even_negative_missing_and_invalid_link_totals() {
        let dir = TempDir::new().unwrap();
        let header = "tx_ctrl_bytes\trx_pkts\ttx_pkts\ttx_input_bytes\trx_udp_bytes";
        let data = format!("{header}\n-\t-1\tbad\t123\t456\n4200\t255\t129\t123\t456\n");
        fs::write(dir.path().join("link-quality.previous.tsv"), data).unwrap();
        let (_, text) = export(dir.path());
        assert!(text.contains(&format!("{header}\n?\t?\t?\t123\t456\n?\t?\t?\t123\t456\n")));
    }

    #[test]
    fn gauge_peer_udp_report_and_call_duration_sum_have_fixed_formats() {
        assert!(Link.header().ends_with("\tretired_ping_n\tpeer_udp_report\tcall_duration_sum_us"));
        assert!(valid(Link, "call_duration_sum_us", "450"));
        assert!(!valid(Link, "call_duration_sum_us", "other"));
        for s in ["0", "1", "2"] { assert!(valid(Link, "peer_udp_report", s)); }
        for s in ["3", "-1", "text", "01"] { assert!(!valid(Link, "peer_udp_report", s)); }
    }

    #[test]
    fn gauge_exports_include_age() {
        assert!(Link.header().split('\t').any(|k| k == "rx_to_call_max_us"));
        assert!(!valid(Link, "rx_to_call_max_us", "name"));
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
            if matches!(schema, Link) {
                let row = saved_link_row(&header, &sample(schema, &header));
                expected.push(format!("{header}\n{row}\n"));
            } else {
                expected.push(data);
            }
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
                "input-gauges.previous.tsv",
                #[cfg(any(windows, target_os = "macos"))]
                "cursor-crossing.tsv",
                #[cfg(any(windows, target_os = "macos"))]
                "cursor-crossing.previous.tsv"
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

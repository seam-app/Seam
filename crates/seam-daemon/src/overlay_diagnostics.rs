//! Always-on trail of the pointer overlay (the cursor Seam draws on a Windows computer without a
//! pointing device): one row in `pointer-overlay.tsv` each time it is armed, disarmed, shown,
//! hidden, raised or recreated, with the reason. When the owner reports "the pointer vanished at
//! 14:32", the rows around that time say which part let go.
//!
//! Callers only push into a small in-memory list; the safety loop hands the list to the
//! `seam-overlay-log` thread, the only one that touches the file. Rotates once to
//! `pointer-overlay.previous.tsv`. Rows hold fixed words and numbers only: no window titles,
//! class names, device names or addresses.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread::JoinHandle;

use seam_platform::PointerOverlayEvent;

pub(crate) const FILE_NAME: &str = "pointer-overlay.tsv";
pub(crate) const PREVIOUS_FILE_NAME: &str = "pointer-overlay.previous.tsv";
/// Roughly 20 000 rows per file.
const LIMIT: u64 = 1024 * 1024;
/// Most rows kept in memory between two flushes.
const MAX_PENDING: usize = 512;

/// Column names, in row order. `-` stands for "no reading belonged to this event".
pub(crate) const COLUMNS: [&str; 7] = [
    "unix_ms",
    "event",
    "reason",
    "os_showing",
    "mouse_present",
    "has_image",
    "n",
];

#[derive(Default)]
struct WriterState {
    tx: Option<flume::Sender<Vec<PointerOverlayEvent>>>,
    thread: Option<JoinHandle<()>>,
    closed: bool,
}

/// Bounded, best-effort writer for `pointer-overlay.tsv`.
pub(crate) struct OverlayLog {
    dir: PathBuf,
    pending: Mutex<Vec<PointerOverlayEvent>>,
    writer: Mutex<WriterState>,
}

impl OverlayLog {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            pending: Mutex::new(Vec::new()),
            writer: Mutex::new(WriterState::default()),
        }
    }

    /// Remember one engine-side event. Never blocks on the disk: safe on the input threads.
    pub(crate) fn note(&self, event: &'static str, reason: &'static str, n: u32) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.len() < MAX_PENDING {
            pending.push(PointerOverlayEvent::now(event, reason, n));
        }
    }

    /// Hand everything noted so far, together with the platform's own events, to the writer
    /// thread in time order. The thread starts with the first row, so a computer whose overlay
    /// never does anything creates neither a thread nor a file.
    pub(crate) fn flush(&self, platform: Vec<PointerOverlayEvent>) {
        let mut rows = std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()));
        rows.extend(platform);
        if rows.is_empty() {
            return;
        }
        rows.sort_by_key(|row| row.unix_ms);
        let mut st = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return;
        }
        if st.tx.is_none() {
            let dir = self.dir.clone();
            let (tx, rx) = flume::bounded::<Vec<PointerOverlayEvent>>(16);
            let Ok(handle) = std::thread::Builder::new()
                .name("seam-overlay-log".into())
                .spawn(move || {
                    let mut file = None;
                    for batch in rx {
                        for row in batch {
                            if append(&dir, &mut file, row, LIMIT).is_err() {
                                file = None;
                            }
                        }
                    }
                })
            else {
                return;
            };
            st.tx = Some(tx);
            st.thread = Some(handle);
        }
        if let Some(ref tx) = st.tx {
            let _ = tx.try_send(rows);
        }
    }

    /// Write the queued rows and stop the writer thread, which closes the file.
    pub(crate) fn shutdown(&self) {
        let thread = {
            let mut st = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            st.closed = true;
            st.tx.take();
            st.thread.take()
        };
        if let Some(handle) = thread {
            let _ = handle.join();
        }
    }
}

impl Drop for OverlayLog {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub(crate) fn header() -> String {
    let mut line = COLUMNS.join("\t");
    line.push('\n');
    line
}

fn format_row(row: PointerOverlayEvent) -> String {
    let flag = |value: Option<bool>| match value {
        Some(true) => "1",
        Some(false) => "0",
        None => "-",
    };
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
        row.unix_ms,
        row.event,
        row.reason,
        flag(row.os_showing),
        flag(row.mouse_present),
        flag(row.has_image),
        row.n
    )
}

fn append(
    dir: &Path,
    state: &mut Option<(File, u64)>,
    row: PointerOverlayEvent,
    limit: u64,
) -> io::Result<()> {
    let path = dir.join(FILE_NAME);
    if state.is_none() {
        // A file written by a version with other columns is put aside, so that every row of a
        // file matches its header.
        let other_columns = File::open(&path).is_ok_and(|file| {
            let mut first = String::new();
            let _ = io::BufRead::read_line(&mut io::BufReader::new(file), &mut first);
            !first.is_empty() && first != header()
        });
        if other_columns {
            rotate(dir, &path)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = file.metadata()?.len();
        *state = Some((file, size));
    }
    let line = format_row(row);
    if state.as_ref().is_some_and(|(_, size)| size + line.len() as u64 > limit) {
        state.take();
        rotate(dir, &path)?;
        *state = Some((File::create(&path)?, 0));
    }
    let Some((file, size)) = state.as_mut() else {
        return Ok(());
    };
    if *size == 0 {
        let header = header();
        file.write_all(header.as_bytes())?;
        *size = header.len() as u64;
    }
    file.write_all(line.as_bytes())?;
    *size += line.len() as u64;
    Ok(())
}

/// Make the current file the previous one, replacing the older previous file.
fn rotate(dir: &Path, path: &Path) -> io::Result<()> {
    let previous = dir.join(PREVIOUS_FILE_NAME);
    match fs::remove_file(&previous) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    fs::rename(path, previous)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("seam-overlay-{tag}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn event(unix_ms: u64, event: &'static str, reason: &'static str) -> PointerOverlayEvent {
        PointerOverlayEvent {
            unix_ms,
            ..PointerOverlayEvent::now(event, reason, 0)
        }
    }

    /// Every field is a number, `-`, or a lower-case word: nothing free-form can reach the file.
    fn assert_plain_rows(content: &str) -> usize {
        let mut lines = content.lines();
        assert_eq!(lines.next(), Some(header().trim_end()));
        let mut rows = 0;
        for row in lines {
            rows += 1;
            let cols: Vec<&str> = row.split('\t').collect();
            assert_eq!(cols.len(), COLUMNS.len(), "{row:?}");
            assert!(cols[0].parse::<u64>().is_ok());
            for word in &cols[1..3] {
                assert!(
                    !word.is_empty() && word.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                    "{word:?}"
                );
            }
            for flag in &cols[3..6] {
                assert!(matches!(*flag, "0" | "1" | "-"), "{flag:?}");
            }
            assert!(cols[6].parse::<u32>().is_ok());
        }
        rows
    }

    #[test]
    fn creates_no_file_until_something_happens() {
        let dir = temp_dir("idle");
        let log = OverlayLog::new(dir.clone());
        log.flush(Vec::new());
        log.shutdown();
        assert!(!dir.join(FILE_NAME).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn engine_and_window_events_land_in_time_order_with_their_readings() {
        let dir = temp_dir("order");
        let log = OverlayLog::new(dir.clone());
        log.note("armed", "cursor_here", 0);
        let mut shown = event(u64::MAX, "shown", "no_mouse");
        shown.os_showing = Some(false);
        shown.mouse_present = Some(false);
        shown.has_image = Some(true);
        // The window's events were stamped earlier than the engine's but arrive in the same flush.
        log.flush(vec![event(5, "hidden", "os_draws_pointer"), shown]);
        log.note("disarmed", "no_peer", 0);
        log.flush(Vec::new());
        log.shutdown();
        // After shutdown nothing is written any more.
        log.note("armed", "cursor_here", 0);
        log.flush(Vec::new());

        let content = fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        assert_eq!(assert_plain_rows(&content), 4);
        let rows: Vec<Vec<&str>> = content.lines().skip(1).map(|l| l.split('\t').collect()).collect();
        assert_eq!(rows[0][..3], ["5", "hidden", "os_draws_pointer"]);
        assert_eq!(rows[0][3..], ["-", "-", "-", "0"]);
        assert_eq!(rows[1][1..3], ["armed", "cursor_here"]);
        assert_eq!(rows[2][1..], ["shown", "no_mouse", "0", "0", "1", "0"]);
        assert_eq!(rows[3][1..3], ["disarmed", "no_peer"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotates_once_and_puts_a_file_with_other_columns_aside() {
        let dir = temp_dir("rotate");
        fs::write(dir.join(FILE_NAME), "unix_ms\tevent\n1\tshown\n").unwrap();
        let row = event(1_700_000_000_000, "raised", "covered");
        let limit = header().len() as u64 + 3 * format_row(row).len() as u64;
        let mut state = None;
        append(&dir, &mut state, row, limit).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join(PREVIOUS_FILE_NAME)).unwrap(),
            "unix_ms\tevent\n1\tshown\n"
        );
        for _ in 0..7 {
            append(&dir, &mut state, row, limit).unwrap();
        }
        drop(state);
        // Eight rows with three per file: the oldest file is gone, 3 + 2 rows remain.
        let previous = fs::read_to_string(dir.join(PREVIOUS_FILE_NAME)).unwrap();
        let current = fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        assert_eq!(assert_plain_rows(&previous), 3);
        assert_eq!(assert_plain_rows(&current), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_stays_bounded_when_nothing_flushes() {
        let dir = temp_dir("bounded");
        let log = OverlayLog::new(dir.clone());
        for _ in 0..MAX_PENDING + 100 {
            log.note("armed", "cursor_here", 0);
        }
        assert_eq!(log.pending.lock().unwrap().len(), MAX_PENDING);
        let _ = fs::remove_dir_all(&dir);
    }
}

//! Always-on trail of the cursor coming home: one row in `cursor-return.tsv` for every release
//! of this computer's own grab, saying what the pointer's reports did in the second after it
//! (`seam_platform::standstill::ReturnRow`). When the owner reports "the cursor froze at the
//! border at 14:32", the row of that time says whether the cursor stood still while the hand
//! moved, for how long, whether the hand had to pause, and what the repair did.
//!
//! Only macOS produces rows today. The capture backend fills a row in its own thread without
//! touching a file; the safety loop takes the finished rows and hands them to the
//! `seam-return-log` thread, the only one that touches the file. Rotates once to
//! `cursor-return.previous.tsv`. Rows hold numbers and fixed words only: no positions, no keys,
//! no names of programs, devices or computers.
//! The separate cursor-crossing log records coarse edge and movement classes on focus returns.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread::JoinHandle;

use seam_platform::standstill::ReturnRow;

pub(crate) const FILE_NAME: &str = "cursor-return.tsv";
pub(crate) const PREVIOUS_FILE_NAME: &str = "cursor-return.previous.tsv";
/// Roughly 8 000 rows per file.
const LIMIT: u64 = 512 * 1024;

#[derive(Default)]
struct WriterState {
    tx: Option<flume::Sender<Vec<ReturnRow>>>,
    thread: Option<JoinHandle<()>>,
    closed: bool,
}

/// Bounded, best-effort writer for `cursor-return.tsv`.
pub(crate) struct ReturnLog {
    dir: PathBuf,
    writer: Mutex<WriterState>,
}

impl ReturnLog {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self { dir, writer: Mutex::new(WriterState::default()) }
    }

    /// Hand finished rows to the writer thread. The thread starts with the first row, so a
    /// computer that never releases a grab creates neither a thread nor a file.
    pub(crate) fn flush(&self, rows: Vec<ReturnRow>) {
        if rows.is_empty() {
            return;
        }
        let mut st = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return;
        }
        if st.tx.is_none() {
            let dir = self.dir.clone();
            let (tx, rx) = flume::bounded::<Vec<ReturnRow>>(16);
            let Ok(handle) = std::thread::Builder::new()
                .name("seam-return-log".into())
                .spawn(move || {
                    let mut file = None;
                    for batch in rx {
                        for row in batch {
                            if append(&dir, &mut file, &row, LIMIT).is_err() {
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

impl Drop for ReturnLog {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub(crate) fn header() -> String {
    let mut line = ReturnRow::COLUMNS.join("\t");
    line.push('\n');
    line
}

fn append(dir: &Path, state: &mut Option<(File, u64)>, row: &ReturnRow, limit: u64) -> io::Result<()> {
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
    let mut line = row.to_tsv();
    line.push('\n');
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
        let dir = std::env::temp_dir().join(format!("seam-return-{tag}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn row(unix_ms: u64) -> ReturnRow {
        ReturnRow { released_unix_ms: unix_ms, reports: 40, ..ReturnRow::default() }
    }

    fn rows_of(content: &str) -> usize {
        let mut lines = content.lines();
        assert_eq!(lines.next(), Some(header().trim_end()));
        lines
            .inspect(|line| assert_eq!(line.split('\t').count(), ReturnRow::COLUMNS.len(), "{line:?}"))
            .count()
    }

    #[test]
    fn creates_no_file_until_a_grab_was_released() {
        let dir = temp_dir("idle");
        let log = ReturnLog::new(dir.clone());
        log.flush(Vec::new());
        log.shutdown();
        assert!(!dir.join(FILE_NAME).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rows_reach_the_file_under_one_header_and_nothing_is_written_after_shutdown() {
        let dir = temp_dir("rows");
        let log = ReturnLog::new(dir.clone());
        log.flush(vec![row(1), row(2)]);
        log.flush(vec![row(3)]);
        log.shutdown();
        log.flush(vec![row(4)]);
        let content = fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        assert_eq!(rows_of(&content), 3);
        assert!(content.lines().nth(3).unwrap().starts_with("3\t"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotates_once_and_puts_a_file_with_other_columns_aside() {
        let dir = temp_dir("rotate");
        fs::write(dir.join(FILE_NAME), "unix_ms\told\n1\t2\n").unwrap();
        let one = row(1_700_000_000_000);
        let limit = header().len() as u64 + 3 * (one.to_tsv().len() as u64 + 1);
        let mut state = None;
        append(&dir, &mut state, &one, limit).unwrap();
        assert_eq!(fs::read_to_string(dir.join(PREVIOUS_FILE_NAME)).unwrap(), "unix_ms\told\n1\t2\n");
        for _ in 0..7 {
            append(&dir, &mut state, &one, limit).unwrap();
        }
        drop(state);
        // Eight rows with three per file: the oldest file is gone, 3 + 2 rows remain.
        assert_eq!(rows_of(&fs::read_to_string(dir.join(PREVIOUS_FILE_NAME)).unwrap()), 3);
        assert_eq!(rows_of(&fs::read_to_string(dir.join(FILE_NAME)).unwrap()), 2);
        let _ = fs::remove_dir_all(&dir);
    }
}

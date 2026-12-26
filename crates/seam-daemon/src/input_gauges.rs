//! One numeric sample per active second. The safety loop can sleep for 1.5 s, so the
//! writer owns the clock. Producers never wait for it or touch the file.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) const FILE_NAME: &str = "input-gauges.tsv";
pub(crate) const PREVIOUS_FILE_NAME: &str = "input-gauges.previous.tsv";
const LIMIT: u64 = 1024 * 1024;
pub(crate) const HEADER: &str = concat!(
    "unix_s\treports\tdrift_reparks\tother_reparks\tcorrected\tdropped",
    "\tgap_max_us_le_250ms\ttap_max_us\trepark_max_us\tdoubted",
    "\ttravel_max_units\ttravel_steps\tleft_again",
    "\tgap_max_us_all\tgap_over_250ms_n\topen_gap_us\tgrab_reports_n\n"
);

#[derive(Default)]
struct Steps {
    doubted: AtomicU64,
    // High word: count. Low word: largest magnitude and its flag, preferring a step
    // that left on ties. A sample must never separate a step from its count.
    travel: AtomicU64,
}

impl Steps {
    #[cfg(test)]
    fn take(&self, unix_s: u64, tap: [u64; 8]) -> Option<String> {
        self.take_with_gaps(unix_s, tap, [-1, 0, -1, 0])
    }

    fn take_with_gaps(&self, unix_s: u64, tap: [u64; 8], gaps: [i64; 4]) -> Option<String> {
        let doubted = self.doubted.swap(0, Relaxed);
        let travel = self.travel.swap(0, Relaxed);
        let count = travel >> 32;
        let largest = travel & u64::from(u32::MAX);
        if gaps == [-1, 0, -1, 0] && tap == [0; 8] && doubted == 0 && count == 0 && largest == 0 {
            return None;
        }
        let [reports, drift, other, corrected, dropped, gap, callback, repark] = tap;
        let [all, over, open, grabbed] = gaps;
        Some(format!(
            "{unix_s}\t{reports}\t{drift}\t{other}\t{corrected}\t{dropped}\t{gap}\t{callback}\t{repark}\t{doubted}\t{}\t{count}\t{}\t{all}\t{over}\t{open}\t{grabbed}\n",
            largest >> 1, largest & 1
        ))
    }
}

struct Writer {
    stop: flume::Sender<()>,
    thread: JoinHandle<()>,
}

pub(crate) struct InputGauges {
    steps: Arc<Steps>,
    writer: Mutex<Option<Writer>>,
}

impl InputGauges {
    pub(crate) fn new(dir: PathBuf) -> Self {
        seam_platform::warp::start_gap_clock();
        let steps = Arc::new(Steps::default());
        let source = steps.clone();
        let (stop, rx) = flume::bounded(1);
        let writer = std::thread::Builder::new()
            .name("seam-input-gauges".into())
            .spawn(move || {
                let mut file = None;
                loop {
                    let now = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default();
                    let wait =
                        Duration::from_secs(1) - Duration::from_nanos(now.subsec_nanos().into());
                    let done =
                        !matches!(rx.recv_timeout(wait), Err(flume::RecvTimeoutError::Timeout));
                    if let Some(line) =
                        source.take_with_gaps(now.as_secs(), seam_platform::warp::take_tap_gauges(), seam_platform::warp::take_capture_gaps())
                    {
                        if append(&dir, &mut file, &line, LIMIT).is_err() {
                            file = None;
                        }
                    }
                    if done {
                        break;
                    }
                }
            })
            .ok()
            .map(|thread| Writer { stop, thread });
        Self {
            steps,
            writer: Mutex::new(writer),
        }
    }

    pub(crate) fn note_travel_step(&self, units: f64, left_again: bool) {
        let magnitude = (units.abs().round() as u32).min(u32::MAX >> 1);
        let step = (magnitude << 1) | u32::from(left_again);
        let _ = self.steps.travel.try_update(Relaxed, Relaxed, |old| {
            let count = (old >> 32) + 1;
            Some((count << 32) | u64::from(step.max(old as u32)))
        });
    }

    pub(crate) fn note_doubted(&self) {
        self.steps.doubted.fetch_add(1, Relaxed);
    }

    pub(crate) fn shutdown(&self) {
        let writer = self.writer.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(Writer { stop, thread }) = writer {
            drop(stop);
            let _ = thread.join();
        }
    }
}

impl Drop for InputGauges {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn append(dir: &Path, state: &mut Option<(File, u64)>, line: &str, limit: u64) -> io::Result<()> {
    let path = dir.join(FILE_NAME);
    if state.is_none() {
        let mut file = OpenOptions::new().create(true).read(true).append(true).open(&path)?;
        let mut size = file.metadata()?.len();
        if size != 0 {
            let mut first = Vec::new();
            BufReader::new((&file).take(LIMIT)).read_until(b'\n', &mut first)?;
            if first != HEADER.as_bytes() {
                drop(file);
                // A short write of the header must not evict a good previous file.
                if first.ends_with(b"\n") {
                    rotate(dir, &path)?;
                }
                file = File::create(&path)?;
                size = 0;
            } else if size < limit {
                // Keep a torn row separate so the next complete row remains readable.
                file.seek(SeekFrom::End(-1))?;
                let mut last = [0];
                file.read_exact(&mut last)?;
                if last[0] != b'\n' {
                    file.write_all(b"\n")?;
                    size += 1;
                }
            }
        }
        *state = Some((file, size));
    }
    if state
        .as_ref()
        .is_some_and(|(_, size)| size + line.len() as u64 > limit)
    {
        state.take();
        rotate(dir, &path)?;
        *state = Some((File::create(&path)?, 0));
    }
    let Some((file, size)) = state.as_mut() else {
        return Ok(());
    };
    if *size == 0 {
        let header = HEADER;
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
        let dir = std::env::temp_dir().join(format!("seam-gauges-{tag}-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn drains_each_update_once_even_during_sampling() {
        let steps = Steps::default();
        assert_eq!(steps.take(0, [0; 8]), None);
        std::thread::scope(|scope| {
            let producer = scope.spawn(|| {
                for _ in 0..50_000 {
                    steps.doubted.fetch_add(1, Relaxed);
                }
            });
            let mut total = 0u64;
            loop {
                let done = producer.is_finished();
                if let Some(line) = steps.take(1, [0; 8]) {
                    total += line.split('\t').nth(9).unwrap().parse::<u64>().unwrap();
                }
                if done {
                    break;
                }
            }
            assert_eq!(total, 50_000);
            assert_eq!(steps.take(2, [0; 8]), None);
        });
    }

    #[test]
    fn largest_step_keeps_its_own_flag() {
        let log = InputGauges { steps: Arc::default(), writer: Mutex::new(None) };
        log.note_travel_step(12.0, false);
        log.note_travel_step(11.0, true);
        log.note_doubted();
        assert!(log.steps.take(1, [0; 8]).unwrap().ends_with("\t1\t12\t2\t0\t-1\t0\t-1\t0\n"));
        assert_eq!(log.steps.take(2, [0; 8]), None);
    }

    #[test]
    fn writer_flushes_numbers_and_skips_idle_seconds() {
        let dir = temp_dir("writer");
        InputGauges::new(dir.clone()).shutdown();
        assert!(!dir.join(FILE_NAME).exists());
        let log = InputGauges::new(dir.clone());
        log.note_travel_step(-91.7, true);
        log.shutdown();
        let content = fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        let row = content.strip_prefix(HEADER).unwrap().trim_end();
        assert_eq!(
            row.split('\t').count(),
            HEADER.trim_end().split('\t').count()
        );
        assert!(row.split('\t').all(|n| n.parse::<i64>().is_ok()));
        assert!(row.ends_with("\t92\t1\t1\t-1\t0\t-1\t0"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn truncated_header_preserves_previous_file() {
        let dir = temp_dir("header");
        let line = Steps::default().take(1, [1; 8]).unwrap();
        let good = format!("{HEADER}{line}");
        fs::write(dir.join(PREVIOUS_FILE_NAME), &good).unwrap();
        for prefix in ["", "unix", HEADER.trim_end()] {
            fs::write(dir.join(FILE_NAME), prefix).unwrap();
            append(&dir, &mut None, &line, LIMIT).unwrap();
            assert_eq!(fs::read_to_string(dir.join(PREVIOUS_FILE_NAME)).unwrap(), good);
            assert_eq!(fs::read_to_string(dir.join(FILE_NAME)).unwrap(), good);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn truncated_row_is_separated_on_reopen() {
        let dir = temp_dir("tail");
        let line = Steps::default().take(1, [1; 8]).unwrap();
        fs::write(dir.join(FILE_NAME), format!("{HEADER}1\t2")).unwrap();
        append(&dir, &mut None, &line, LIMIT).unwrap();
        assert_eq!(fs::read_to_string(dir.join(FILE_NAME)).unwrap(), format!("{HEADER}1\t2\n{line}"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rotates_once_and_puts_other_columns_aside() {
        let dir = temp_dir("rotation");
        fs::write(dir.join(FILE_NAME), "old\n").unwrap();
        let mut state = None;
        let line = Steps::default().take(1, [1; 8]).unwrap();
        let limit = (HEADER.len() + 2 * line.len()) as u64;
        for i in 0..5 {
            append(&dir, &mut state, &line, limit).unwrap();
            if i == 0 {
                assert_eq!(
                    fs::read_to_string(dir.join(PREVIOUS_FILE_NAME)).unwrap(),
                    "old\n"
                );
            }
        }
        drop(state);
        assert_eq!(
            fs::metadata(dir.join(PREVIOUS_FILE_NAME)).unwrap().len(),
            limit
        );
        assert_eq!(
            fs::metadata(dir.join(FILE_NAME)).unwrap().len(),
            limit - line.len() as u64
        );
        fs::remove_dir_all(dir).unwrap();
    }
}

//! One bounded, best-effort channel per engine. Only the logger owns file handles.
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use std::time::{SystemTime, UNIX_EPOCH};

const LIMIT: u64 = 64 * 1024;
const HEADER: &str = "unix_s\trole\tcapture_us\tencode_us\thalf_rtt_us\texcess_transit_us\tqueue_us\tmix_us\tfifo_us\tdevice_us\tstale_frames\tfifo_expired_pairs\tgap_frames\trequest_pairs\treserve_ms\n";

#[derive(Clone, Copy, Default)]
pub(super) struct Sample {
    pub tx: bool,
    pub capture: u64,
    pub encode: u64,
    pub half_rtt: u64,
    pub queue: u64,
    pub excess: u64,
    pub mix: u64,
    pub device: u64,
    pub fifo: u64,
    pub stale: u64,
    pub expired_pairs: u64,
    pub gap_frames: u64,
    /// Last device request in 48 kHz stereo pairs (480 is one 10 ms mixer period).
    pub request_pairs: u64,
    pub reserve_ms: u64,
}

#[derive(Default)]
pub(super) struct DelayLog {
    dir: Option<PathBuf>,
    writer: OnceLock<Option<flume::Sender<Sample>>>,
}

impl DelayLog {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir: Some(dir),
            ..Self::default()
        }
    }

    // Called on worker startup, outside the capture/mix threads.
    pub fn sender(&self) -> Option<flume::Sender<Sample>> {
        let dir = self.dir.as_ref()?;
        self.writer
            .get_or_init(|| {
                let dir = dir.clone();
                let (tx, rx) = flume::bounded(8);
                std::thread::Builder::new()
                    .name("seam-delay-log".into())
                    .spawn(move || {
                        let mut file = None;
                        for sample in rx {
                            if append(&dir, &mut file, sample, LIMIT).is_err() {
                                file = None;
                            }
                        }
                    })
                    .ok()?;
                Some(tx)
            })
            .clone()
    }
}

fn append(
    dir: &Path,
    state: &mut Option<(File, u64)>,
    sample: Sample,
    limit: u64,
) -> io::Result<()> {
    let path = dir.join("audio-delay.tsv");
    if state.is_none() {
        // A file written by a version with fewer columns keeps its own header.
        if fs::read_to_string(&path).is_ok_and(|text| !text.is_empty() && !text.starts_with(HEADER))
        {
            rotate(dir, &path)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = file.metadata()?.len();
        *state = Some((file, size));
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let role = if sample.tx { "tx" } else { "rx" };
    let line = format!(
        "{timestamp}\t{role}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
        sample.capture,
        sample.encode,
        sample.half_rtt,
        sample.excess,
        sample.queue,
        sample.mix,
        sample.fifo,
        sample.device,
        sample.stale,
        sample.expired_pairs,
        sample.gap_frames,
        sample.request_pairs,
        sample.reserve_ms
    );
    if state.as_ref().unwrap().1 + line.len() as u64 > limit {
        state.take();
        rotate(dir, &path)?;
        *state = Some((File::create(&path)?, 0));
    }
    let (file, size) = state.as_mut().unwrap();
    if *size == 0 {
        file.write_all(HEADER.as_bytes())?;
        *size = HEADER.len() as u64;
    }
    file.write_all(line.as_bytes())?;
    *size += line.len() as u64;
    Ok(())
}

fn rotate(dir: &Path, path: &Path) -> io::Result<()> {
    let previous = dir.join("audio-delay.previous.tsv");
    match fs::remove_file(&previous) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    fs::rename(path, previous)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_with_an_older_header_is_set_aside_before_new_rows_are_written() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let old = "unix_s\trole\tcapture_us\n1\ttx\t2\n";
        fs::write(dir.join("audio-delay.tsv"), old).unwrap();
        let sample = Sample {
            request_pairs: 512,
            reserve_ms: 90,
            ..Sample::default()
        };
        append(&dir, &mut None, sample, LIMIT).unwrap();
        let previous = fs::read_to_string(dir.join("audio-delay.previous.tsv")).unwrap();
        assert_eq!(previous, old);
        let text = fs::read_to_string(dir.join("audio-delay.tsv")).unwrap();
        assert!(text.starts_with(HEADER));
        assert!(text.trim_end().ends_with("\t512\t90"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn rotates_existing_logs_with_only_fixed_numeric_columns() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let mut state = None;
        for i in 0..100 {
            append(
                &dir,
                &mut state,
                Sample {
                    queue: i,
                    gap_frames: i * 2,
                    ..Sample::default()
                },
                240,
            )
            .unwrap();
            if i == 50 {
                state = None;
            }
        }
        drop(state);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        for file in fs::read_dir(&dir).unwrap() {
            let text = fs::read_to_string(file.unwrap().path()).unwrap();
            assert!(text.len() <= 240 && text.starts_with(HEADER));
            for line in text.lines().skip(1) {
                let fields: Vec<_> = line.split_whitespace().collect();
                assert_eq!(fields.len(), 15);
                assert_eq!(fields[1], "rx");
                assert!(fields[2..].iter().all(|v| v.parse::<u64>().is_ok()));
                let q: u64 = fields[6].parse().unwrap();
                let gaps: u64 = fields[12].parse().unwrap();
                assert_eq!(gaps, q * 2);
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }
}

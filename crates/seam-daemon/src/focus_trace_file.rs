//! The `seam_focus` trace of the installed app, for the people who work on Seam.
//!
//! The app has no log output of its own, so with `SEAM_TRACE_FOCUS=1` the trace lines went
//! nowhere unless the engine ran under `seam-cli`. With that variable set, and only then, the
//! app writes them to `focus-trace.log` in the configuration folder, with one previous file.
//! Without the variable nothing is installed and nothing is written. The owner is never asked
//! for this: what a person needs to report is in `cursor-return.tsv`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::EnvFilter;

pub const FILE_NAME: &str = "focus-trace.log";
pub const PREVIOUS_FILE_NAME: &str = "focus-trace.previous.log";
/// Per file. A busy minute of crossings is a few hundred lines.
const LIMIT: u64 = 4 * 1024 * 1024;

fn asked() -> bool {
    std::env::var("SEAM_TRACE_FOCUS")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
}

/// A file that starts over when it reaches `limit`, keeping the one before it.
struct BoundedFile {
    dir: PathBuf,
    limit: u64,
    open: Option<(File, u64)>,
}

impl BoundedFile {
    fn write_line(&mut self, bytes: &[u8]) -> io::Result<()> {
        let path = self.dir.join(FILE_NAME);
        if self.open.is_none() {
            fs::create_dir_all(&self.dir)?;
            let file = OpenOptions::new().create(true).append(true).open(&path)?;
            let size = file.metadata()?.len();
            self.open = Some((file, size));
        }
        if self.open.as_ref().is_some_and(|(_, size)| size + bytes.len() as u64 > self.limit) {
            self.open = None;
            let previous = self.dir.join(PREVIOUS_FILE_NAME);
            match fs::remove_file(&previous) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            fs::rename(&path, previous)?;
            self.open = Some((File::create(&path)?, 0));
        }
        if let Some((file, size)) = self.open.as_mut() {
            file.write_all(bytes)?;
            *size += bytes.len() as u64;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct TraceWriter(Arc<Mutex<BoundedFile>>);

impl Write for TraceWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // A trace must never stop the program: a line that cannot be written is dropped.
        let mut file = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if file.write_line(bytes).is_err() {
            file.open = None;
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for TraceWriter {
    type Writer = TraceWriter;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// With `SEAM_TRACE_FOCUS=1`: write the `seam_focus` lines to `focus-trace.log` in the
/// configuration folder from now on. Returns whether that was set up. Call once, at start.
pub fn start_focus_trace_file_if_asked() -> bool {
    if !asked() {
        return false;
    }
    let writer = TraceWriter(Arc::new(Mutex::new(BoundedFile {
        dir: crate::default_config_dir(),
        limit: LIMIT,
        open: None,
    })));
    tracing_subscriber::fmt()
        .with_writer(writer)
        .with_ansi(false)
        .with_env_filter(EnvFilter::new("warn,seam_focus=info"))
        .try_init()
        .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_trace_file_starts_over_at_its_limit_and_keeps_one_previous_file() {
        let dir = std::env::temp_dir().join(format!("seam-focus-trace-{}", uuid::Uuid::new_v4()));
        let mut file = BoundedFile { dir: dir.clone(), limit: 25, open: None };
        for i in 0..7 {
            file.write_line(format!("line {i:04}\n").as_bytes()).unwrap();
        }
        drop(file);
        // Ten bytes a line, two lines a file: of seven lines the last three remain.
        assert_eq!(fs::read_to_string(dir.join(PREVIOUS_FILE_NAME)).unwrap(), "line 0004\nline 0005\n");
        assert_eq!(fs::read_to_string(dir.join(FILE_NAME)).unwrap(), "line 0006\n");
        let _ = fs::remove_dir_all(&dir);
    }
}

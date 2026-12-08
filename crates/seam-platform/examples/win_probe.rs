//! Probe binary for the Windows `seam-platform` backend.
//!
//! Lists all active displays, prints permission status and current cursor position, then captures
//! and logs mouse/keyboard events for 5 seconds (or `--duration <secs>`) WITHOUT grabbing the
//! cursor.

#[cfg(not(windows))]
fn main() {
    eprintln!("win_probe is only supported on Windows.");
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    let mut duration_secs: u64 = 5;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--list-only" => duration_secs = 0,
            "--duration" => {
                if let Some(val) = args.next() {
                    duration_secs = val.parse()?;
                }
            }
            _ => {}
        }
    }

    seam_platform::init_process();

    let perms = seam_platform::permissions();
    println!(
        "Permissions: can_operate={} elevated={} note={:?}",
        perms.can_operate(),
        perms.elevated,
        perms.note
    );

    let (displays, mut capture, inject) = seam_platform::backend();
    let list = displays.list();
    println!("Displays ({}):", list.len());
    for d in &list {
        println!(
            "  id=0x{:08X} name={:?} pos=({}, {}) size={}x{} scale={:.2} primary={}",
            d.id, d.name, d.local_x, d.local_y, d.width, d.height, d.scale, d.primary
        );
    }

    let (cur_disp, cur_x, cur_y) = inject.cursor_pos();
    println!(
        "Cursor: display=0x{:08X} local=({:.1}, {:.1})",
        cur_disp, cur_x, cur_y
    );

    if duration_secs == 0 {
        return Ok(());
    }

    println!("Capturing input for {duration_secs}s (passthrough, no grab)...");
    let count = Arc::new(AtomicUsize::new(0));
    let count_cb = Arc::clone(&count);
    capture.start(Box::new(move |ev| {
        let n = count_cb.fetch_add(1, Ordering::Relaxed) + 1;
        // Print up to 100 events verbatim so stdout stays responsive during rapid mouse motion.
        if n <= 100 {
            println!("  [{n}] {ev:?}");
        }
        false
    }))?;

    std::thread::sleep(Duration::from_secs(duration_secs));
    capture.stop();

    println!(
        "Capture stopped cleanly (observed {} events).",
        count.load(Ordering::Relaxed)
    );
    Ok(())
}

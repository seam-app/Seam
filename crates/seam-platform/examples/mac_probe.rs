//! Interactive macOS hardware probe for `seam-platform`.
//!
//! Prints TCC permissions, active displays, and current cursor position, watches for display
//! reconfiguration, and logs captured input events for 5 seconds (pass-through — never suppresses
//! input unless `--test-grab` is explicitly passed).
//!
//! Run on macOS:
//! ```sh
//! cargo run -p seam-platform --example mac_probe
//! cargo run -p seam-platform --example mac_probe -- --request-permissions
//! cargo run -p seam-platform --example mac_probe -- --seconds 10
//! cargo run -p seam-platform --example mac_probe -- --test-grab
//! ```

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("mac_probe is only supported on macOS (target_os = \"macos\").");
}

#[cfg(target_os = "macos")]
fn main() -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use seam_platform::{backend, permissions, request_permissions, CapturedEvent};

    let mut seconds: u64 = 5;
    let mut do_request_perms = false;
    let mut test_grab = false;

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--request-permissions" => do_request_perms = true,
            "--test-grab" => test_grab = true,
            "--seconds" => {
                if let Some(val) = args.next() {
                    seconds = val.parse().unwrap_or(5);
                }
            }
            "--help" | "-h" => {
                println!(
                    "Usage: mac_probe [--request-permissions] [--seconds N] [--test-grab]\n\
                     \n\
                     Options:\n\
                       --request-permissions  Trigger macOS Accessibility & Input Monitoring prompts\n\
                       --seconds N            Duration to capture and log events (default: 5)\n\
                       --test-grab            Engage grab mode for 2s to test cursor hiding & Ctrl+Option+Shift+Esc"
                );
                return Ok(());
            }
            other => {
                eprintln!("Unknown argument: {other} (try --help)");
            }
        }
    }

    println!("=== Seam macOS Platform Probe ===");

    if do_request_perms {
        println!("Requesting Accessibility and Input Monitoring permissions...");
        request_permissions();
    }

    let perms = permissions();
    println!("Permissions:");
    println!("  accessibility    : {}", perms.accessibility);
    println!("  input_monitoring : {}", perms.input_monitoring);
    println!("  can_operate      : {}", perms.can_operate());
    if let Some(ref note) = perms.note {
        println!("  note             : {note}");
    }

    let (displays, mut capture, inject) = backend();

    let display_list = displays.list();
    println!("\nActive displays ({}):", display_list.len());
    for d in &display_list {
        println!(
            "  id={:#010x} ({}) name={:?} pos=({}, {}) size={}x{} scale={:.2} primary={}",
            d.id, d.id, d.name, d.local_x, d.local_y, d.width, d.height, d.scale, d.primary
        );
    }

    let (cur_disp, cur_x, cur_y) = inject.cursor_pos();
    println!(
        "\nInitial cursor: display={cur_disp:#010x} ({cur_disp}) local=({cur_x:.1}, {cur_y:.1})"
    );

    displays.watch(Box::new(|| {
        println!("[display-watch] Display configuration changed!");
    }));

    if !perms.can_operate() {
        eprintln!(
            "\nWARNING: Missing TCC permissions — attempting capture.start() anyway to verify error handling."
        );
    }

    let start = Instant::now();
    let count = Arc::new(AtomicU64::new(0));
    let count_cb = Arc::clone(&count);
    let suppress_in_grab = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let suppress_cb = Arc::clone(&suppress_in_grab);

    capture.start(Box::new(move |ev: CapturedEvent| {
        let n = count_cb.fetch_add(1, Ordering::Relaxed) + 1;
        let elapsed_ms = start.elapsed().as_millis();
        println!("[{elapsed_ms:6} ms] #{n:4} {ev:?}");
        suppress_cb.load(Ordering::Relaxed)
    }))?;

    if test_grab {
        println!(
            "\nGrab test active for 2 s (cursor hidden/frozen). Press Ctrl+Option+Shift+Esc to test emergency ungrab early..."
        );
        suppress_in_grab.store(true, Ordering::Release);
        capture.set_grab(true);
        std::thread::sleep(Duration::from_secs(2));
        suppress_in_grab.store(false, Ordering::Release);
        capture.set_grab(false);
        println!("Grab test ended (cursor restored).");
    }

    println!(
        "\nCapturing input events for {seconds} s (move mouse, click, scroll, type keys/modifiers)..."
    );
    std::thread::sleep(Duration::from_secs(seconds));

    capture.stop();
    let total = count.load(Ordering::Relaxed);
    println!("\nCapture stopped cleanly. Total events logged: {total}");
    Ok(())
}

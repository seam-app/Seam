//! The X11 clipboard against a real X server: two independent clients of the same server, and
//! `xclip` as a third program that Seam did not write.
//!
//! They write the clipboard, so they never use the session's own display: they run only on the
//! server named by `SEAM_X11_TEST_DISPLAY`, which CI points at a throw-away `Xvfb`.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::*;

static SERVER: Mutex<()> = Mutex::new(());

/// An X server started without `-noreset` starts over when its last client leaves, and refuses
/// connections while it does. One connection that stays for the whole run prevents that between
/// two tests.
static STAY: std::sync::OnceLock<RustConnection> = std::sync::OnceLock::new();

fn test_display() -> Option<String> {
    match std::env::var("SEAM_X11_TEST_DISPLAY") {
        Ok(display) if !display.is_empty() => {
            STAY.get_or_init(|| x11rb::connect(Some(&display)).expect("the test X server").0);
            Some(display)
        }
        _ => {
            assert!(
                std::env::var("SEAM_REQUIRE_LINUX_TESTS").is_err(),
                "SEAM_X11_TEST_DISPLAY is not set but the Linux tests are required"
            );
            eprintln!("skipped: SEAM_X11_TEST_DISPLAY is not set");
            None
        }
    }
}

fn wait_until(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    true
}

/// A real PNG of about 1.4 MiB that does not compress: many pieces in either direction.
fn large_png() -> Vec<u8> {
    let (width, height) = (600u32, 600u32);
    let mut state = 0x2545_F491_4F6C_DD1Du64;
    let pixels: Vec<u8> = (0..width * height * 4)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer.write_image_data(&pixels).unwrap();
    }
    assert!(out.len() > 8 * INCR_THRESHOLD, "the test image must need many pieces");
    out
}

fn xclip(display: &str, args: &[&str], stdin: Option<&[u8]>) -> Vec<u8> {
    let mut child = Command::new("xclip")
        .args(["-selection", "clipboard"])
        .args(args)
        .env("DISPLAY", display)
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(if stdin.is_some() { Stdio::null() } else { Stdio::piped() })
        .stderr(Stdio::null())
        .spawn()
        .expect("xclip is installed on the test machine");
    if let Some(bytes) = stdin {
        child.stdin.take().unwrap().write_all(bytes).unwrap();
        // It takes the clipboard and leaves a copy of itself in the background as the owner.
        child.wait().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        return Vec::new();
    }
    child.wait_with_output().unwrap().stdout
}

#[test]
fn text_html_images_and_files_pass_between_two_programs() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let a = X11Clipboard::new(Some(&display)).unwrap();
    let b = X11Clipboard::new(Some(&display)).unwrap();

    let text = ClipboardContent::Text { plain: "Привіт, world — 你好".into(), html: Some("<b>Привіт</b>, world".into()) };
    a.write(&text).unwrap();
    assert_eq!(b.read().unwrap(), Some(text.clone()));
    assert_eq!(a.read().unwrap(), Some(text), "the owner reads its own content back");

    let plain = ClipboardContent::Text { plain: "only text".into(), html: None };
    b.write(&plain).unwrap();
    assert_eq!(a.read().unwrap(), Some(plain));

    // Larger than one request, so it travels in pieces in both roles.
    let image = ClipboardContent::Image { png: large_png() };
    a.write(&image).unwrap();
    assert_eq!(b.read().unwrap(), Some(image.clone()));
    b.write(&image).unwrap();
    assert_eq!(a.read().unwrap(), Some(image));

    let dir = std::env::temp_dir().join(format!("seam-x11-clip-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("a folder")).unwrap();
    let paths: Vec<PathBuf> = vec![dir.join("report final.txt"), dir.join("звіт №1.txt"), dir.join("a folder")];
    for path in &paths[..2] {
        std::fs::write(path, b"x").unwrap();
    }
    let files = ClipboardContent::Files { paths };
    a.write(&files).unwrap();
    assert_eq!(b.read().unwrap(), Some(files));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_change_made_by_another_program_is_reported_and_seams_own_is_not() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let a = X11Clipboard::new(Some(&display)).unwrap();
    let b = X11Clipboard::new(Some(&display)).unwrap();
    let changes = Arc::new(AtomicUsize::new(0));
    let counter = changes.clone();
    // The callback reads the clipboard, as the engine's does: that must not deadlock.
    let reader = Arc::new(X11Clipboard::new(Some(&display)).unwrap());
    let inside = reader.clone();
    b.start_watch(Box::new(move || {
        let _ = inside.read();
        counter.fetch_add(1, Ordering::SeqCst);
    }))
    .unwrap();

    b.write(&ClipboardContent::Text { plain: "mine".into(), html: None }).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(changes.load(Ordering::SeqCst), 0, "Seam's own write is not a change");

    a.write(&ClipboardContent::Text { plain: "theirs".into(), html: None }).unwrap();
    assert!(wait_until(|| changes.load(Ordering::SeqCst) == 1));
    assert_eq!(b.read().unwrap(), Some(ClipboardContent::Text { plain: "theirs".into(), html: None }));

    b.stop_watch();
    a.write(&ClipboardContent::Text { plain: "again".into(), html: None }).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(changes.load(Ordering::SeqCst), 1, "a stopped watch reports nothing");
}

#[test]
fn the_clipboard_is_empty_when_its_owner_is_gone() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let a = X11Clipboard::new(Some(&display)).unwrap();
    let b = X11Clipboard::new(Some(&display)).unwrap();
    a.write(&ClipboardContent::Text { plain: "short-lived".into(), html: None }).unwrap();
    assert!(b.read().unwrap().is_some());
    drop(a);
    assert!(wait_until(|| b.read().unwrap().is_none()));
}

/// `xclip` is an independent implementation of the selection protocol, pieces included.
#[test]
fn seam_and_another_clipboard_program_understand_each_other() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let seam = X11Clipboard::new(Some(&display)).unwrap();

    xclip(&display, &["-i"], Some("from xclip — ok".as_bytes()));
    assert_eq!(seam.read().unwrap(), Some(ClipboardContent::Text { plain: "from xclip — ok".into(), html: None }));

    let text = "from Seam — добре";
    seam.write(&ClipboardContent::Text { plain: text.into(), html: Some("<i>from Seam</i>".into()) }).unwrap();
    assert_eq!(String::from_utf8(xclip(&display, &["-o"], None)).unwrap(), text);
    assert_eq!(xclip(&display, &["-o", "-t", "text/html"], None), b"<i>from Seam</i>");
    let targets = String::from_utf8(xclip(&display, &["-o", "-t", "TARGETS"], None)).unwrap();
    for name in ["TARGETS", "UTF8_STRING", "STRING", "text/html"] {
        assert!(targets.lines().any(|line| line == name), "{name} is missing from {targets:?}");
    }

    let png = large_png();
    xclip(&display, &["-t", "image/png", "-i"], Some(&png));
    assert_eq!(seam.read().unwrap(), Some(ClipboardContent::Image { png: png.clone() }));
    seam.write(&ClipboardContent::Image { png: png.clone() }).unwrap();
    assert_eq!(xclip(&display, &["-o", "-t", "image/png"], None), png);

    seam.write(&ClipboardContent::Files { paths: vec![PathBuf::from("/tmp/a b.txt")] }).unwrap();
    assert_eq!(xclip(&display, &["-o", "-t", "text/uri-list"], None), b"file:///tmp/a%20b.txt\r\n");
    assert_eq!(xclip(&display, &["-o", "-t", "x-special/gnome-copied-files"], None), b"copy\nfile:///tmp/a%20b.txt");
    // What a file manager would have put there.
    xclip(&display, &["-t", "x-special/gnome-copied-files", "-i"], Some(b"copy\nfile:///tmp/a%20b.txt\nfile:///tmp/c"));
    assert_eq!(
        seam.read().unwrap(),
        Some(ClipboardContent::Files { paths: vec![PathBuf::from("/tmp/a b.txt"), PathBuf::from("/tmp/c")] })
    );
}

// ---------------------------------------------------------------------------
// Findings of the review of the Linux port (LNX-nn)
// ---------------------------------------------------------------------------

/// A program that owns the clipboard and answers a request for text with `bytes` of it put on
/// the property in one go, never in pieces. Runs until `stop`.
fn owner_that_never_sends_pieces(display: &str, bytes: usize, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    let (conn, screen) = x11rb::connect(Some(display)).unwrap();
    let root = conn.setup().roots[screen].root;
    let window = conn.generate_id().unwrap();
    conn.create_window(0, window, root, -1, -1, 1, 1, 0, xproto::WindowClass::INPUT_ONLY, x11rb::COPY_FROM_PARENT, &xproto::CreateWindowAux::new())
        .unwrap()
        .check()
        .unwrap();
    let atom = |name: &str| conn.intern_atom(false, name.as_bytes()).unwrap().reply().unwrap().atom;
    let (clipboard, targets, utf8) = (atom("CLIPBOARD"), atom("TARGETS"), atom("UTF8_STRING"));
    conn.set_selection_owner(window, clipboard, x11rb::CURRENT_TIME).unwrap().check().unwrap();
    std::thread::spawn(move || {
        let chunk = vec![b'x'; 4 * 1024 * 1024];
        while !stop.load(Ordering::Acquire) {
            let Some(Event::SelectionRequest(request)) = conn.poll_for_event().unwrap() else {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            };
            if request.target == targets {
                conn.change_property32(xproto::PropMode::REPLACE, request.requestor, request.property, xproto::AtomEnum::ATOM, &[targets, utf8])
                    .unwrap();
            } else {
                let mut mode = xproto::PropMode::REPLACE;
                let mut sent = 0;
                while sent < bytes {
                    let piece = &chunk[..chunk.len().min(bytes - sent)];
                    conn.change_property8(mode, request.requestor, request.property, utf8, piece).unwrap();
                    mode = xproto::PropMode::APPEND;
                    sent += piece.len();
                }
            }
            let notify = xproto::SelectionNotifyEvent {
                response_type: xproto::SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: request.time,
                requestor: request.requestor,
                selection: request.selection,
                target: request.target,
                property: request.property,
            };
            conn.send_event(false, request.requestor, xproto::EventMask::NO_EVENT, notify).unwrap();
            conn.flush().unwrap();
        }
    })
}

/// LNX-11. Another program hands over more than the limit in one property, without the
/// piecewise transfer whose pieces Seam counts. Seam must refuse it without taking it into
/// memory, and must not leave it on its window in the server.
#[test]
fn content_over_the_limit_that_comes_in_one_piece_is_refused() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let seam = X11Clipboard::new(Some(&display)).unwrap();
    let transfer = seam.shared.conn.intern_atom(false, b"_SEAM_CLIPBOARD").unwrap().reply().unwrap().atom;
    let left_on_the_window = || {
        let reply = seam.shared.conn.get_property(false, seam.shared.window, transfer, xproto::AtomEnum::ANY, 0, 0);
        reply.unwrap().reply().unwrap().type_ != x11rb::NONE
    };

    // Within the limit the same owner is read in full: the refusal below is about the size.
    let stop = Arc::new(AtomicBool::new(false));
    let owner = owner_that_never_sends_pieces(&display, 6 * 1024 * 1024, stop.clone());
    match seam.read().unwrap() {
        Some(ClipboardContent::Text { plain, .. }) => assert_eq!(plain.len(), 6 * 1024 * 1024),
        other => panic!("six megabytes of text were not read: {:?}", other.map(|c| c.inline_len())),
    }
    stop.store(true, Ordering::Release);
    owner.join().unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let owner = owner_that_never_sends_pieces(&display, MAX_INLINE_CLIPBOARD_BYTES + 4 * 1024 * 1024, stop.clone());
    let refused = seam.read();
    stop.store(true, Ordering::Release);
    owner.join().unwrap();
    let error = refused.expect_err("content over the limit must be refused");
    assert!(error.to_string().contains("larger than the limit"), "{error:#}");
    assert!(!left_on_the_window(), "the refused content is still on Seam's window in the server");
}

fn pump(worker: &mut Worker) {
    worker.shared.conn.flush().unwrap();
    // One round trip, so everything the server sent before now has arrived.
    let _ = worker.shared.conn.get_input_focus().unwrap().reply();
    while let Some(event) = worker.shared.conn.poll_for_event().unwrap() {
        worker.handle(event);
    }
    worker.shared.conn.flush().unwrap();
}

/// LNX-20. Another program took the clipboard and Seam took it back before Seam read the notice
/// about the other program. That late notice must not make Seam forget what it owns: it would
/// stay the owner and answer every paste with nothing.
#[test]
fn a_late_notice_about_an_earlier_owner_does_not_empty_seams_clipboard() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let (mut worker, _commands, changes) = Worker::connect(Some(&display)).unwrap();
    let other = X11Clipboard::new(Some(&display)).unwrap();
    let kept = ClipboardContent::Text { plain: "kept".into(), html: None };

    // The other program takes the clipboard; the notice about it stays unread on Seam's
    // connection while Seam takes the clipboard itself.
    other.write(&ClipboardContent::Text { plain: "earlier".into(), html: None }).unwrap();
    worker.write(kept.clone(), false).unwrap();
    pump(&mut worker);
    assert!(worker.owned.is_some(), "Seam forgot its content on a notice about an earlier owner");
    assert_eq!(worker.read_marked().unwrap().map(|read| read.content), Some(kept.clone()));
    assert!(changes.try_recv().is_err(), "an owner that is already gone is not a change to report");
    // A paste from another program gets the content. Seam's side is served by hand here.
    std::thread::scope(|scope| {
        let paste = scope.spawn(|| other.read().unwrap());
        while !paste.is_finished() {
            pump(&mut worker);
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(paste.join().unwrap(), Some(kept.clone()));
    });

    // LNX-20. The answer to TIMESTAMP is the server's time of Seam taking the clipboard.
    assert_ne!(worker.owned_since, x11rb::CURRENT_TIME, "the server's notice gives the time of ownership");

    // A real loss is still a loss, and is reported.
    other.write(&ClipboardContent::Text { plain: "later".into(), html: None }).unwrap();
    assert!(wait_until(|| {
        pump(&mut worker);
        worker.owned.is_none()
    }));
    assert!(changes.try_recv().is_ok(), "another program taking the clipboard is a change");
}

/// LNX-20. Long answers that nobody finishes do not pile up without bound.
#[test]
fn unfinished_long_answers_are_bounded() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let (mut worker, _commands, _changes) = Worker::connect(Some(&display)).unwrap();
    let data = Arc::new(vec![0u8; MAX_INLINE_CLIPBOARD_BYTES / 2]);
    for requestor in 0..40u32 {
        worker.outgoing.push(Outgoing {
            requestor,
            property: 1,
            kind: 1,
            data: data.clone(),
            offset: 0,
            touched: Instant::now(),
        });
        worker.trim_outgoing();
    }
    let bytes: usize = worker.outgoing.iter().map(|o| o.data.len()).sum();
    assert!(worker.outgoing.len() <= OUTGOING_MOST && bytes <= OUTGOING_MOST_BYTES, "{} answers, {bytes} bytes", worker.outgoing.len());
    assert_eq!(worker.outgoing.last().map(|o| o.requestor), Some(39), "the newest answer is kept");
}

/// A password manager offers KDE's hint beside the text. `hint` is what it answers for it;
/// `None` refuses to say.
fn owner_with_a_password_hint(display: &str, hint: Option<&'static [u8]>, stop: Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
    let (conn, screen) = x11rb::connect(Some(display)).unwrap();
    let root = conn.setup().roots[screen].root;
    let window = conn.generate_id().unwrap();
    conn.create_window(0, window, root, -1, -1, 1, 1, 0, xproto::WindowClass::INPUT_ONLY, x11rb::COPY_FROM_PARENT, &xproto::CreateWindowAux::new())
        .unwrap()
        .check()
        .unwrap();
    let atom = |name: &str| conn.intern_atom(false, name.as_bytes()).unwrap().reply().unwrap().atom;
    let (clipboard, targets, utf8) = (atom("CLIPBOARD"), atom("TARGETS"), atom("UTF8_STRING"));
    let hint_atom = atom(target::KDE_PASSWORD_HINT);
    conn.set_selection_owner(window, clipboard, x11rb::CURRENT_TIME).unwrap().check().unwrap();
    std::thread::spawn(move || {
        while !stop.load(Ordering::Acquire) {
            let Some(Event::SelectionRequest(request)) = conn.poll_for_event().unwrap() else {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            };
            let replace = xproto::PropMode::REPLACE;
            let mut property = request.property;
            if request.target == targets {
                let list = [targets, utf8, hint_atom];
                conn.change_property32(replace, request.requestor, property, xproto::AtomEnum::ATOM, &list).unwrap();
            } else if request.target == utf8 {
                conn.change_property8(replace, request.requestor, property, utf8, b"a test password").unwrap();
            } else if let Some(hint) = hint {
                conn.change_property8(replace, request.requestor, property, hint_atom, hint).unwrap();
            } else {
                property = x11rb::NONE;
            }
            let notify = xproto::SelectionNotifyEvent {
                response_type: xproto::SELECTION_NOTIFY_EVENT,
                sequence: 0,
                time: request.time,
                requestor: request.requestor,
                selection: request.selection,
                target: request.target,
                property,
            };
            conn.send_event(false, request.requestor, xproto::EventMask::NO_EVENT, notify).unwrap();
            conn.flush().unwrap();
        }
    })
}

#[test]
fn the_kde_password_hint_marks_the_content_as_private() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let seam = X11Clipboard::new(Some(&display)).unwrap();
    for (hint, private) in [(Some(&b"secret"[..]), true), (None, true), (Some(b"public"), false)] {
        let stop = Arc::new(AtomicBool::new(false));
        let owner = owner_with_a_password_hint(&display, hint, stop.clone());
        let read = seam.read_marked().unwrap();
        stop.store(true, Ordering::Release);
        owner.join().unwrap();
        let read = read.expect("the text itself is read as before");
        assert_eq!(read.content, ClipboardContent::Text { plain: "a test password".into(), html: None });
        assert_eq!(read.private, private);
    }
    seam.write(&ClipboardContent::Text { plain: "plain".into(), html: None }).unwrap();
    assert!(!seam.read_marked().unwrap().unwrap().private);
}

/// What Seam received as private is offered with KDE's hint: another Seam reads it as private,
/// and a program that Seam did not write sees the hint and its value. Ordinary content has none.
#[test]
fn private_content_is_offered_with_the_kde_hint_and_ordinary_content_without() {
    let Some(display) = test_display() else { return };
    let _guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
    let seam = X11Clipboard::new(Some(&display)).unwrap();
    let other = X11Clipboard::new(Some(&display)).unwrap();
    let targets = |display: &str| String::from_utf8(xclip(display, &["-o", "-t", "TARGETS"], None)).unwrap();
    let hint = target::KDE_PASSWORD_HINT;

    let secret = ClipboardContent::Text { plain: "a test password".into(), html: None };
    seam.write_marked(&secret, true).unwrap();
    let read = other.read_marked().unwrap().expect("the text is offered as before");
    assert_eq!(read.content, secret);
    assert!(read.private);
    assert!(seam.read_marked().unwrap().unwrap().private, "the owner knows its own mark");
    assert!(targets(&display).lines().any(|line| line == hint), "{:?}", targets(&display));
    assert_eq!(xclip(&display, &["-o", "-t", hint], None), b"secret");
    assert_eq!(String::from_utf8(xclip(&display, &["-o"], None)).unwrap(), "a test password");

    let image = ClipboardContent::Image { png: large_png() };
    seam.write_marked(&image, true).unwrap();
    let read = other.read_marked().unwrap().unwrap();
    assert_eq!(read.content, image);
    assert!(read.private);

    seam.write(&secret).unwrap();
    assert!(!other.read_marked().unwrap().unwrap().private);
    assert!(!targets(&display).lines().any(|line| line == hint), "{:?}", targets(&display));
}

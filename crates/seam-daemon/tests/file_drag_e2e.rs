//! File dragging end to end on two headless engines over loopback: the copy of a drag in its
//! own transfer slot, beside copies, offers and pastes of the clipboard.
//!
//! Simulated: mock displays, clipboards and drags, temporary folders instead of `Downloads`.
//! No real drag is started or noticed anywhere; the test calls what the crossing code will call.

use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use seam_daemon::mock::{MockHandle, MockPlatform};
use seam_daemon::{
    ClipboardContent, DragReason, DragSource, Engine, EngineStartOptions, IpBackoffConfig, Layout, Os, Placement,
    TransferDirection, TransferState,
};
use seam_net::bulk::{OutboundFileSource, OutboundFileSpec};
use seam_net::{UdpFaultConfig, DEFAULT_UDP_FALLBACK_TIMEOUT, DEFAULT_UDP_KEEPALIVE_INTERVAL};
use seam_platform::CapturedEvent;
use seam_proto::{DisplayInfo, Message};
use uuid::Uuid;

/// One fixture at a time: each owns two engines and writes tens of megabytes.
static FIXTURE: Mutex<()> = Mutex::new(());

const MIB: u64 = 1024 * 1024;
/// Generous: a debug build moves only a few MiB a second through encryption and hashing.
const WAIT: Duration = Duration::from_secs(90);

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("seam-drag-e2e-{label}-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn display(id: u32, width: u32, height: u32) -> DisplayInfo {
    DisplayInfo { id, name: format!("Display {id}"), local_x: 0, local_y: 0, width, height, scale: 1.0, primary: true }
}

fn opts(host_id: Uuid, host_name: &str) -> EngineStartOptions {
    EngineStartOptions {
        auto_close_joins: false,
        bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
        enable_mdns: false,
        ping_interval: Duration::from_millis(100),
        peer_timeout: seam_net::DEFAULT_PEER_TIMEOUT,
        udp_keepalive_interval: DEFAULT_UDP_KEEPALIVE_INTERVAL,
        udp_fallback_timeout: DEFAULT_UDP_FALLBACK_TIMEOUT,
        udp_fault: UdpFaultConfig::default(),
        ip_backoff: IpBackoffConfig::default(),
        host_id: Some(host_id),
        host_name: Some(host_name.to_string()),
        ..EngineStartOptions::default()
    }
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut cond: F) -> bool {
    let deadline = Instant::now() + timeout;
    while !cond() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    true
}

fn text(plain: &str) -> ClipboardContent {
    ClipboardContent::Text { plain: plain.into(), html: None }
}

/// What a folder holds, without the staging folders of copies that still run.
fn visible(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    names.retain(|n| !n.starts_with(".seam-incoming-"));
    names.sort();
    names
}

fn staging(dir: &Path) -> usize {
    fs::read_dir(dir)
        .map(|d| d.flatten().filter(|e| e.file_name().to_string_lossy().starts_with(".seam-incoming-")).count())
        .unwrap_or(0)
}

/// Everything the two engines of a test write to the log, from debug up.
#[derive(Clone, Default)]
struct Log(std::sync::Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Log {
    type Writer = Log;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn log() -> &'static Log {
    static LOG: std::sync::OnceLock<Log> = std::sync::OnceLock::new();
    LOG.get_or_init(|| {
        let log = Log::default();
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new("seam_daemon=debug,seam_net=debug"))
            .with_ansi(false)
            .with_writer(log.clone())
            .try_init();
        log
    })
}

struct Rig {
    id_a: Uuid,
    id_b: Uuid,
    dir_a: PathBuf,
    dir_b: PathBuf,
    dl_a: PathBuf,
    dl_b: PathBuf,
    mock_a: MockHandle,
    mock_b: MockHandle,
    engine_a: Engine,
    engine_b: Engine,
}

impl Rig {
    /// Two computers, A left of B, the cursor on A. Dragging files is on for both.
    fn start(label: &str, limit_mb: u32) -> Self {
        let _ = log();
        let (dir_a, dir_b) = (temp_dir(&format!("{label}-cfg-a")), temp_dir(&format!("{label}-cfg-b")));
        let (dl_a, dl_b) = (temp_dir(&format!("{label}-dl-a")), temp_dir(&format!("{label}-dl-b")));
        let (id_a, id_b) = (Uuid::from_u128(0xAA11), Uuid::from_u128(0xBB12));
        let (mock_a, backend_a) =
            MockPlatform::with_os_and_downloads(Os::Windows, vec![display(1, 1920, 1080)], Some(dl_a.clone()));
        let (mock_b, backend_b) =
            MockPlatform::with_os_and_downloads(Os::MacOs, vec![display(2, 1440, 900)], Some(dl_b.clone()));
        let engine_a = Engine::start_with_backend(dir_a.clone(), backend_a, opts(id_a, "left")).unwrap();
        let engine_b = Engine::start_with_backend(dir_b.clone(), backend_b, opts(id_b, "right")).unwrap();
        for engine in [&engine_a, &engine_b] {
            let mut options = engine.snapshot().options;
            assert!(!options.file_drag, "off unless asked for");
            options.file_drag = true;
            options.clipboard_sync = true;
            options.clipboard_max_file_mb = limit_mb;
            engine.set_options(options);
        }
        let code = engine_a.create_space("DragSpace", None).unwrap();
        let addr_a = engine_a.listen_addr().unwrap();
        engine_b.join_space_at(&code, None, &[addr_a]).unwrap();
        assert!(
            wait_until(Duration::from_secs(5), || {
                let (sa, sb) = (engine_a.snapshot(), engine_b.snapshot());
                sa.peers.iter().any(|p| p.id == id_b && p.online)
                    && sb.peers.iter().any(|p| p.id == id_a && p.online)
                    && sa.active_host == id_a
                    && sb.active_host == id_a
                    && mock_b.is_grabbed()
            }),
            "two engines failed to connect"
        );
        engine_a
            .set_layout(Layout::new(
                10,
                id_a,
                vec![
                    Placement { host: id_a, display_id: 1, gx: 0, gy: 0, w: 1920, h: 1080 },
                    Placement { host: id_b, display_id: 2, gx: 1920, gy: 0, w: 1440, h: 900 },
                ],
            ))
            .unwrap();
        assert!(wait_until(Duration::from_secs(3), || engine_b.snapshot().layout.version >= 11));
        let rig = Self { id_a, id_b, dir_a, dir_b, dl_a, dl_b, mock_a, mock_b, engine_a, engine_b };
        assert!(
            wait_until(Duration::from_secs(5), || {
                rig.engine_a.file_drags().limit_bytes_with(id_b).is_some()
                    && rig.engine_b.file_drags().limit_bytes_with(id_a).is_some()
            }),
            "both computers announced their limit"
        );
        rig
    }

    // The inward delta covers the way from the entry point: right after a grant a report counts as
    // "moved inward" only if its own motion explains its place (as in `clipboard_e2e.rs`).
    fn cross_a_to_b(&self) {
        let _ = self.mock_a.emit(CapturedEvent::Move { x: 1800.0, y: 400.0, dx: -600.0, dy: 0.0 });
        assert!(self.mock_a.emit(CapturedEvent::Move { x: 1919.0, y: 400.0, dx: 10.0, dy: 0.0 }));
        assert!(self.mock_b.wait_for_grab(false, Duration::from_secs(3)));
        assert!(wait_until(Duration::from_secs(3), || {
            self.engine_a.snapshot().active_host == self.id_b && self.engine_b.snapshot().active_host == self.id_b
        }));
    }

    fn cross_b_to_a(&self) {
        let _ = self.mock_b.emit(CapturedEvent::Move { x: 100.0, y: 400.0, dx: 600.0, dy: 0.0 });
        self.mock_b.set_cursor_pos(2, 2.0, 400.0);
        assert!(self.mock_b.emit(CapturedEvent::Move { x: 0.0, y: 400.0, dx: -10.0, dy: 0.0 }));
        assert!(self.mock_a.wait_for_grab(false, Duration::from_secs(3)));
        assert!(wait_until(Duration::from_secs(3), || {
            self.engine_a.snapshot().active_host == self.id_a && self.engine_b.snapshot().active_host == self.id_a
        }));
    }

    /// A drag of a generated file of `mib` MiB and a small real program, begun on A right
    /// after the cursor crossed to B, as the crossing code will do it.
    fn drag_to_b(&self, mib: u64) -> u64 {
        let program = self.dir_a.join("run.exe");
        fs::write(&program, b"MZ not a real program").unwrap();
        let source = DragSource::from_specs(vec![
            OutboundFileSpec {
                rel_path: "film.bin".into(),
                is_dir: false,
                size: mib * MIB,
                source: Some(OutboundFileSource::Synthetic { len: mib * MIB, seed: 3 }),
            },
            OutboundFileSpec { rel_path: "run.exe".into(), is_dir: false, size: 21, source: Some(OutboundFileSource::Disk(program)) },
        ]);
        self.cross_a_to_b();
        let drag_id = self.engine_a.file_drag_begin_with(source).expect("the drag begins");
        assert!(
            wait_until(WAIT, || {
                self.engine_a.file_drags().outgoing().iter().any(|d| d.drag_id == drag_id && d.accepted)
                    && self.engine_b.file_drags().incoming().iter().any(|d| d.drag_id == drag_id && d.accepted)
            }),
            "the other computer takes the drag"
        );
        drag_id
    }

    fn landed(&self, mib: u64) -> bool {
        fs::metadata(self.dl_b.join("film.bin")).is_ok_and(|m| m.len() == mib * MIB)
            && fs::read(self.dl_b.join("run.exe")).is_ok_and(|b| b == b"MZ not a real program")
    }

    fn no_drag_left(&self) -> bool {
        !self.engine_a.file_drags().any() && !self.engine_b.file_drags().any()
    }

    /// Copy a file of 64 MiB on A and wait until B is offered it.
    fn offer_from_a(&self, name: &str) -> std::sync::Arc<seam_clipboard::FilePromise> {
        let path = self.dir_a.join(name);
        fs::File::create(&path).unwrap().set_len(64 * MIB).unwrap();
        self.mock_a.clipboard().set_external(ClipboardContent::Files { paths: vec![path] });
        assert!(wait_until(WAIT, || self.mock_b.clipboard().promise().is_some_and(|p| p.roots() == [name])));
        self.mock_b.clipboard().promise().unwrap()
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.engine_a.shutdown();
        self.engine_b.shutdown();
        for dir in [&self.dir_a, &self.dir_b, &self.dl_a, &self.dl_b] {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

#[test]
fn a_drag_keeps_its_copy_whatever_is_copied_or_offered_on_either_computer() {
    let _fixture = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start("slot", 512);
    let drag_id = rig.drag_to_b(48);
    // Large: nothing comes before the hand lets go.
    std::thread::sleep(Duration::from_millis(200));
    assert!(visible(&rig.dl_b).is_empty() && staging(&rig.dl_b) == 0);
    assert!(rig.engine_b.snapshot().transfers.iter().any(|t| t.direction == TransferDirection::In && t.state == TransferState::Offered));

    // While it waits: a word on each computer, then a file offer from each.
    rig.mock_a.clipboard().set_external(text("a word copied on the left"));
    rig.mock_b.clipboard().set_external(text("a word copied on the right"));
    std::thread::sleep(Duration::from_millis(150));
    let _offered = rig.offer_from_a("offered.bin");
    let small = rig.dir_b.join("from-right.txt");
    fs::write(&small, b"from the right").unwrap();
    rig.mock_b.clipboard().set_external(ClipboardContent::Files { paths: vec![small] });
    std::thread::sleep(Duration::from_millis(300));
    assert!(rig.engine_a.file_drags().outgoing().iter().any(|d| d.drag_id == drag_id && !d.dropped));
    assert!(rig.engine_b.file_drags().incoming().iter().any(|d| d.drag_id == drag_id && !d.dropped));

    // The drop; and while the copy runs, more of the same.
    assert!(rig.engine_b.file_drag_drop());
    assert!(wait_until(WAIT, || staging(&rig.dl_b) > 0), "the copy runs");
    rig.mock_a.clipboard().set_external(text("another word on the left"));
    rig.mock_b.clipboard().set_external(text("another word on the right"));
    let other = rig.dir_a.join("second-offer.bin");
    fs::File::create(&other).unwrap().set_len(40 * MIB).unwrap();
    rig.mock_a.clipboard().set_external(ClipboardContent::Files { paths: vec![other] });
    rig.mock_b.clipboard().trigger_spurious_change();

    assert!(
        wait_until(WAIT, || rig.landed(48)),
        "the dragged files are in the folder: {:?}; transfers there {:?}, here {:?}; drags there {:?}",
        visible(&rig.dl_b),
        rig.engine_b.snapshot().transfers,
        rig.engine_a.snapshot().transfers,
        rig.engine_b.file_drags().incoming()
    );
    assert!(wait_until(WAIT, || rig.no_drag_left()));
    assert!(wait_until(WAIT, || staging(&rig.dl_b) == 0));
    let done = |engine: &Engine, direction| {
        engine.snapshot().transfers.iter().any(|t| t.direction == direction && t.state == TransferState::Done && t.total == 48 * MIB + 21)
    };
    assert!(wait_until(WAIT, || done(&rig.engine_a, TransferDirection::Out) && done(&rig.engine_b, TransferDirection::In)));
    // The clipboard of the receiver never held the dragged files.
    let dragged_on_clipboard = match rig.mock_b.clipboard().current() {
        Some(ClipboardContent::Files { paths }) => paths.iter().any(|p| p.ends_with("film.bin") || p.ends_with("run.exe")),
        _ => false,
    };
    assert!(!dragged_on_clipboard);
    // The program carries the mark of where it came from. Run on Windows; elsewhere type-checked.
    #[cfg(windows)]
    {
        use seam_clipboard::origin::{origin_mark, ZONE_IDENTIFIER_TEXT};
        assert_eq!(origin_mark(&rig.dl_b.join("run.exe")).as_deref(), Some(ZONE_IDENTIFIER_TEXT));
        assert_eq!(origin_mark(&rig.dl_b.join("film.bin")), None);
    }

    // Served once: asking again, as a computer that keeps no rules might, brings nothing.
    rig.engine_a.file_drags().on_message(rig.id_b, Message::FileDragNote { drag_id, kind: 3, detail: 0 });
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(visible(&rig.dl_b), ["film.bin", "run.exe"]);
    assert_eq!(staging(&rig.dl_b), 0);
}

#[test]
fn a_drag_and_a_paste_run_side_by_side_and_neither_ends_the_other() {
    let _fixture = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start("beside", 512);
    let promise = rig.offer_from_a("pasted.bin");
    rig.drag_to_b(40);
    assert!(!promise.requested(), "the drag did not ask for the copied file");

    // The paste starts first, the drop comes while it runs.
    let pasting = std::thread::spawn(move || promise.paths());
    assert!(wait_until(WAIT, || staging(&rig.dl_b) > 0));
    assert!(rig.engine_b.file_drag_drop());

    let pasted = pasting.join().unwrap().expect("the paste finishes");
    assert_eq!(fs::metadata(&pasted[0]).unwrap().len(), 64 * MIB);
    assert!(wait_until(WAIT, || rig.landed(40)), "the dragged files are in the folder: {:?}", visible(&rig.dl_b));
    assert!(wait_until(WAIT, || rig.no_drag_left() && staging(&rig.dl_b) == 0));
    assert_eq!(visible(&rig.dl_b), ["film.bin", "pasted.bin", "run.exe"]);
    // The paste resolves its paths before it publishes the final transfer state.
    assert!(
        wait_until(WAIT, || {
            rig.engine_b.snapshot().transfers.iter().filter(|t| t.state == TransferState::Done).count() == 2
        }),
        "{:?}",
        rig.engine_b.snapshot().transfers
    );

    // And the other way round: the drag is dropped first, a paste begins while its copy runs.
    rig.cross_b_to_a();
    let promise = rig.offer_from_a("pasted-2.bin");
    let _ = fs::remove_file(rig.dl_b.join("film.bin"));
    let _ = fs::remove_file(rig.dl_b.join("run.exe"));
    rig.drag_to_b(40);
    assert!(rig.engine_b.file_drag_drop());
    let pasted = promise.paths().expect("the paste finishes");
    assert_eq!(fs::metadata(&pasted[0]).unwrap().len(), 64 * MIB);
    assert!(wait_until(WAIT, || rig.landed(40)), "the dragged files are in the folder: {:?}", visible(&rig.dl_b));
    assert!(wait_until(WAIT, || rig.no_drag_left() && staging(&rig.dl_b) == 0));
}

#[test]
fn a_small_drag_is_fetched_at_once_and_shown_only_after_the_drop() {
    let _fixture = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start("small", 512);
    rig.drag_to_b(4);
    // The bytes are here, whole, and the folder shows nothing yet.
    assert!(wait_until(WAIT, || rig.engine_a.snapshot().transfers.iter().any(|t| t.bytes == t.total && t.total > 0)));
    std::thread::sleep(Duration::from_millis(300));
    assert!(visible(&rig.dl_b).is_empty());
    assert_eq!(staging(&rig.dl_b), 1);
    assert!(rig.engine_b.file_drag_drop());
    assert!(wait_until(WAIT, || rig.landed(4)));
    assert!(wait_until(WAIT, || rig.no_drag_left() && staging(&rig.dl_b) == 0));
    assert!(!rig.engine_b.file_drag_drop(), "one drop per drag");

    // A drag that is never dropped ends when the cursor goes back, and leaves nothing.
    let _ = fs::remove_file(rig.dl_b.join("film.bin"));
    let _ = fs::remove_file(rig.dl_b.join("run.exe"));
    rig.cross_b_to_a();
    rig.drag_to_b(4);
    assert!(wait_until(WAIT, || staging(&rig.dl_b) == 1));
    rig.cross_b_to_a();
    assert!(wait_until(WAIT, || rig.no_drag_left() && staging(&rig.dl_b) == 0));
    assert!(visible(&rig.dl_b).is_empty());
    assert!(!rig.engine_b.file_drag_drop());
}

#[test]
fn a_cancel_from_either_computer_or_a_lost_link_ends_the_copy_and_leaves_nothing() {
    let _fixture = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    for end in ["sender", "receiver", "link"] {
        let rig = Rig::start(&format!("end-{end}"), 2048);
        rig.drag_to_b(1024);
        assert!(rig.engine_b.file_drag_drop());
        assert!(wait_until(WAIT, || staging(&rig.dl_b) == 1), "{end}");
        match end {
            "sender" => rig.engine_a.cancel_transfer(None),
            "receiver" => rig.engine_b.cancel_transfer(None),
            _ => rig.engine_a.shutdown(),
        }
        assert!(wait_until(WAIT, || !rig.engine_b.file_drags().any() && staging(&rig.dl_b) == 0), "{end}");
        if end != "link" {
            assert!(wait_until(WAIT, || !rig.engine_a.file_drags().any()), "{end}");
        }
        assert!(visible(&rig.dl_b).is_empty(), "{end}: {:?}", visible(&rig.dl_b));
        assert!(rig.engine_b.snapshot().transfers.iter().all(|t| t.state != TransferState::Done), "{end}");
    }
}

#[test]
fn over_the_smaller_limit_nothing_is_sent() {
    let _fixture = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start("limit", 64);
    let mut options = rig.engine_b.snapshot().options;
    options.clipboard_max_file_mb = 8;
    rig.engine_b.set_options(options);
    assert!(wait_until(WAIT, || rig.engine_a.file_drags().limit_bytes_with(rig.id_b) == Some((8 * MIB, true))));
    rig.cross_a_to_b();
    let big = DragSource::from_specs(vec![OutboundFileSpec {
        rel_path: "big.bin".into(),
        is_dir: false,
        size: 9 * MIB,
        source: Some(OutboundFileSource::Synthetic { len: 9 * MIB, seed: 1 }),
    }]);
    assert!(matches!(rig.engine_a.file_drag_begin_with(big), Err(DragReason::Limit)));
    assert!(rig.no_drag_left() && rig.engine_a.snapshot().transfers.is_empty());
    // A real folder from the disk goes the whole way, also with clipboard sharing switched off:
    // the two switches are independent.
    for engine in [&rig.engine_a, &rig.engine_b] {
        let mut options = engine.snapshot().options;
        options.clipboard_sync = false;
        engine.set_options(options);
    }
    assert!(rig.engine_a.file_drags().limit_bytes_with(rig.id_b).is_some());
    let folder = rig.dir_a.join("album");
    fs::create_dir_all(folder.join("inner")).unwrap();
    fs::write(folder.join("one.txt"), b"one").unwrap();
    fs::write(folder.join("inner/two.txt"), b"two two").unwrap();
    rig.engine_a.file_drag_begin(&[folder]).expect("the drag begins");
    assert!(wait_until(WAIT, || rig.engine_b.file_drags().incoming().iter().any(|d| d.accepted)));
    assert!(rig.engine_b.file_drag_drop());
    assert!(wait_until(WAIT, || fs::read(rig.dl_b.join("album/inner/two.txt")).is_ok_and(|b| b == b"two two")));
    assert_eq!(fs::read(rig.dl_b.join("album/one.txt")).unwrap(), b"one");
    assert!(wait_until(WAIT, || rig.no_drag_left()));
}

/// The move into the folder fails after every byte has arrived, through the real bulk lane,
/// which logs why an inbound transfer ended. Neither computer's log names a file.
#[test]
fn a_copy_that_fails_at_its_end_names_no_file_in_any_log() {
    const NAME: &str = "quarterly-salaries";
    let _fixture = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let rig = Rig::start("names", 512);
    let program = rig.dir_a.join(format!("{NAME}.exe"));
    fs::write(&program, b"MZ not a real program").unwrap();
    let source = DragSource::from_specs(vec![
        OutboundFileSpec {
            rel_path: format!("{NAME}.exe"),
            is_dir: false,
            size: 21,
            source: Some(OutboundFileSource::Disk(program)),
        },
        OutboundFileSpec {
            rel_path: "film.bin".into(),
            is_dir: false,
            size: 40 * MIB,
            source: Some(OutboundFileSource::Synthetic { len: 40 * MIB, seed: 3 }),
        },
    ]);
    rig.cross_a_to_b();
    rig.engine_a.file_drag_begin_with(source).expect("the drag begins");
    assert!(wait_until(WAIT, || rig.engine_b.file_drags().incoming().iter().any(|d| d.accepted)));
    assert!(rig.engine_b.file_drag_drop());
    // The program is staged and the large file is on its way: take the staged program away,
    // so that the move at the end finds a file missing.
    let staged = |name: &str| {
        fs::read_dir(&rig.dl_b)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path().join(name))
            .find(|p| p.exists())
    };
    assert!(wait_until(WAIT, || staged(&format!("{NAME}.exe")).is_some() && staged("film.bin").is_some()));
    fs::remove_file(staged(&format!("{NAME}.exe")).unwrap()).unwrap();

    assert!(wait_until(WAIT, || rig.no_drag_left()), "the drag ends on both computers");
    assert!(wait_until(WAIT, || staging(&rig.dl_b) == 0));
    assert!(visible(&rig.dl_b).is_empty(), "{:?}", visible(&rig.dl_b));
    assert!(rig.engine_b.snapshot().transfers.iter().all(|t| t.state == TransferState::Failed));
    std::thread::sleep(Duration::from_millis(300));
    let text = String::from_utf8_lossy(&log().0.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
    assert!(text.contains("could not move the dragged files"), "the failure went through the bulk lane's log");
    let named: Vec<&str> = text.lines().filter(|line| line.contains(NAME)).collect();
    assert!(named.is_empty(), "a file name in the log: {named:?}");
}

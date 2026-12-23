//! End-to-end headless engine tests for SPEC §F clipboard synchronization using in-memory
//! `MockClipboard` backends and temporary `Downloads/Seam` directories (never touching the real
//! OS clipboard or the user's real Downloads folder).

use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use seam_daemon::mock::{MockHandle, MockPlatform};
use seam_daemon::{
    ClipboardContent, Engine, EngineStartOptions, IpBackoffConfig, Layout, Os, Placement,
    TransferDirection, TransferState,
};
use seam_net::{UdpFaultConfig, DEFAULT_UDP_FALLBACK_TIMEOUT, DEFAULT_UDP_KEEPALIVE_INTERVAL};
use seam_platform::CapturedEvent;
use seam_proto::DisplayInfo;
use uuid::Uuid;

// Each file fixture owns two or three engines with independent low-priority disk
// pools. Isolate their timed transfers while retaining concurrency within a mesh.
static FILE_FIXTURE: Mutex<()> = Mutex::new(());

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("seam-clip-e2e-{label}-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn display(id: u32, width: u32, height: u32) -> DisplayInfo {
    DisplayInfo {
        id,
        name: format!("Display {id}"),
        local_x: 0,
        local_y: 0,
        width,
        height,
        scale: 1.0,
        primary: true,
    }
}

fn loopback_opts(host_id: Uuid, host_name: &str) -> EngineStartOptions {
    EngineStartOptions {
        // These add several computers in a row; joining that closes by itself has its own tests.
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

struct TwoEngineRig {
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

impl TwoEngineRig {
    fn start(label: &str, sync_a: bool, sync_b: bool, max_mb_a: u32, max_mb_b: u32) -> Self {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .with_test_writer()
            .try_init();
        let dir_a = temp_dir(&format!("{label}-cfg-a"));
        let dir_b = temp_dir(&format!("{label}-cfg-b"));
        let dl_a = temp_dir(&format!("{label}-dl-a"));
        let dl_b = temp_dir(&format!("{label}-dl-b"));

        let id_a = Uuid::from_u128(0xAA01);
        let id_b = Uuid::from_u128(0xBB02);

        let (mock_a, backend_a) = MockPlatform::with_os_and_downloads(
            Os::Windows,
            vec![display(1, 1920, 1080)],
            Some(dl_a.clone()),
        );
        let (mock_b, backend_b) = MockPlatform::with_os_and_downloads(
            Os::MacOs,
            vec![display(2, 1440, 900)],
            Some(dl_b.clone()),
        );

        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_opts(id_a, "WinDesk"),
        )
        .unwrap();
        let engine_b = Engine::start_with_backend(
            dir_b.clone(),
            backend_b,
            loopback_opts(id_b, "MacBook"),
        )
        .unwrap();

        let mut opts_a = engine_a.snapshot().options;
        opts_a.clipboard_sync = sync_a;
        opts_a.clipboard_max_file_mb = max_mb_a;
        engine_a.set_options(opts_a);

        let mut opts_b = engine_b.snapshot().options;
        opts_b.clipboard_sync = sync_b;
        opts_b.clipboard_max_file_mb = max_mb_b;
        engine_b.set_options(opts_b);

        let code = engine_a.create_space("ClipSpace", None).unwrap();
        let addr_a = engine_a.listen_addr().unwrap();
        engine_b.join_space_at(&code, None, &[addr_a]).unwrap();

        assert!(
            wait_until(Duration::from_secs(5), || {
                let sa = engine_a.snapshot();
                let sb = engine_b.snapshot();
                sa.peers.iter().any(|p| p.id == id_b && p.online)
                    && sb.peers.iter().any(|p| p.id == id_a && p.online)
                    && sa.active_host == id_a
                    && sb.active_host == id_a
                    && !mock_a.is_grabbed()
                    && mock_b.is_grabbed()
            }),
            "two engines failed to connect and converge focus"
        );

        engine_a
            .set_layout(Layout::new(
                10,
                id_a,
                vec![
                    Placement {
                        host: id_a,
                        display_id: 1,
                        gx: 0,
                        gy: 0,
                        w: 1920,
                        h: 1080,
                    },
                    Placement {
                        host: id_b,
                        display_id: 2,
                        gx: 1920,
                        gy: 0,
                        w: 1440,
                        h: 900,
                    },
                ],
            ))
            .unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            engine_b.snapshot().layout.version >= 11
        }));

        Self {
            id_a,
            id_b,
            dir_a,
            dir_b,
            dl_a,
            dl_b,
            mock_a,
            mock_b,
            engine_a,
            engine_b,
        }
    }

    fn cross_a_to_b(&self) {
        // Move inward first so any post-crossing reverse cooldown on A's right edge clears. The
        // delta covers the way from the entry point: right after a grant a report counts as
        // "moved inward" only if its own motion explains its place.
        let _ = self.mock_a.emit(CapturedEvent::Move {
            x: 1800.0,
            y: 400.0,
            dx: -600.0,
            dy: 0.0,
        });
        assert!(self.mock_a.emit(CapturedEvent::Move {
            x: 1919.0,
            y: 400.0,
            dx: 10.0,
            dy: 0.0,
        }));
        assert!(self.mock_b.wait_for_grab(false, Duration::from_secs(3)));
        assert!(wait_until(Duration::from_secs(3), || {
            self.engine_a.snapshot().active_host == self.id_b
                && self.engine_b.snapshot().active_host == self.id_b
        }));
    }

    fn cross_b_to_a(&self) {
        // Move inward first so any post-crossing reverse cooldown on B's left edge clears.
        let _ = self.mock_b.emit(CapturedEvent::Move {
            x: 100.0,
            y: 400.0,
            dx: 600.0,
            dy: 0.0,
        });
        self.mock_b.set_cursor_pos(2, 2.0, 400.0);
        assert!(self.mock_b.emit(CapturedEvent::Move {
            x: 0.0,
            y: 400.0,
            dx: -10.0,
            dy: 0.0,
        }));
        assert!(self.mock_a.wait_for_grab(false, Duration::from_secs(3)));
        assert!(wait_until(Duration::from_secs(3), || {
            self.engine_a.snapshot().active_host == self.id_a
                && self.engine_b.snapshot().active_host == self.id_a
        }));
    }
}

impl Drop for TwoEngineRig {
    fn drop(&mut self) {
        self.engine_a.shutdown();
        self.engine_b.shutdown();
        let _ = fs::remove_dir_all(&self.dir_a);
        let _ = fs::remove_dir_all(&self.dir_b);
        let _ = fs::remove_dir_all(&self.dl_a);
        let _ = fs::remove_dir_all(&self.dl_b);
    }
}

#[test]
fn clipboard_text_html_and_png_announced_on_change_and_pushed_on_focus_grant() {
    let rig = TwoEngineRig::start("text-img", true, true, 2048, 2048);

    // 1. User copies text + HTML on A (focus host). Metadata is announced, NOT pushed yet!
    let text_item = ClipboardContent::Text {
        plain: "Hello from Windows!".into(),
        html: Some("<em>Hello from Windows!</em>".into()),
    };
    rig.mock_a.clipboard().set_external(text_item.clone());
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(
        rig.mock_b.clipboard().write_count(),
        0,
        "content must not be pushed until focus moves to B"
    );

    // 2. Move focus A -> B (FocusGrant): A pushes content over the separate bulk TCP lane!
    rig.cross_a_to_b();
    assert!(
        rig.mock_b
            .clipboard()
            .wait_for_writes(Duration::from_secs(5), |w| w.contains(&text_item)),
        "B must receive text+HTML on focus grant; got {:?}",
        rig.mock_b.clipboard().writes()
    );
    // Seam's own write on B must NOT bounce back to A!
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(rig.mock_a.clipboard().write_count(), 0);

    // 3. Copy a valid PNG image on B while B has focus, then cross B -> A!
    let mut dib = vec![0u8; 44];
    dib[0..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&1i32.to_le_bytes());
    dib[8..12].copy_from_slice(&1i32.to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    dib[40..44].copy_from_slice(&[0, 0, 255, 255]);
    let valid_png = seam_clipboard::dib_to_png(&dib).expect("encode valid 1x1 PNG");
    let png_item = ClipboardContent::Image { png: valid_png };
    rig.mock_b.clipboard().set_external(png_item.clone());
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(rig.mock_a.clipboard().write_count(), 0);

    rig.cross_b_to_a();
    assert!(
        rig.mock_a
            .clipboard()
            .wait_for_writes(Duration::from_secs(5), |w| w.contains(&png_item)),
        "A must receive PNG image when focus returns from B; got {:?}",
        rig.mock_a.clipboard().writes()
    );
}

#[test]
fn cancelling_from_either_end_removes_staging_and_suppresses_focus_retry() {
    let _fixture = FILE_FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    for receiver_cancels in [false, true] {
        let rig = TwoEngineRig::start("cancel", true, true, 128, 128);
        let file = rig.dir_a.join("cancel-me.bin");
        fs::File::create(&file)
            .unwrap()
            .set_len(32 * 1024 * 1024)
            .unwrap();
        rig.mock_a
            .clipboard()
            .set_external(ClipboardContent::Files { paths: vec![file] });
        rig.cross_a_to_b();
        assert!(wait_until(Duration::from_secs(5), || {
            fs::read_dir(&rig.dl_b)
                .unwrap()
                .any(|entry| entry.unwrap().path().join("cancel-me.bin").is_file())
        }));
        let start = Instant::now();
        if receiver_cancels {
            let row = rig
                .engine_b
                .snapshot()
                .transfers
                .into_iter()
                .find(|row| row.state == TransferState::Active)
                .unwrap();
            rig.engine_b.cancel_transfer(Some(&row.id));
        } else {
            rig.engine_a.cancel_transfer(None);
        }
        assert!(wait_until(Duration::from_secs(2), || {
            [&rig.engine_a, &rig.engine_b].iter().all(|engine| {
                engine
                    .snapshot()
                    .transfers
                    .iter()
                    .any(|row| row.state == TransferState::Cancelled)
            }) && fs::read_dir(&rig.dl_b).unwrap().next().is_none()
        }));
        println!(
            "receiver_cancels={receiver_cancels}, both cancelled and staging removed in {:?}",
            start.elapsed()
        );
        assert_eq!(rig.mock_b.clipboard().write_count(), 0);
        rig.cross_b_to_a();
        rig.cross_a_to_b();
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(rig.engine_a.snapshot().transfers.len(), 1);
        assert_eq!(rig.mock_b.clipboard().write_count(), 0);
    }
}

#[test]
fn clipboard_files_and_folders_stream_to_downloads_seam_with_collisions_and_done_snapshot() {
    let _fixture = FILE_FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let rig = TwoEngineRig::start("files", true, true, 2048, 2048);

    // Prepare source files (> 1 MiB to exercise multi-chunk 1 MiB streaming + BLAKE3) and a folder.
    let src_root = temp_dir("src-files");
    let big_file = src_root.join("report.bin");
    let big_bytes: Vec<u8> = (0..(2 * 1024 * 1024 + 777)).map(|i| (i % 251) as u8).collect();
    fs::write(&big_file, &big_bytes).unwrap();

    let sub_dir = src_root.join("Notes");
    fs::create_dir_all(sub_dir.join("nested")).unwrap();
    fs::write(sub_dir.join("readme.txt"), b"hello folder").unwrap();
    fs::write(sub_dir.join("nested").join("data.txt"), b"nested data").unwrap();

    // Pre-create a colliding `report.bin` inside B's Downloads/Seam to test " (1)" naming!
    fs::write(rig.dl_b.join("report.bin"), b"existing file must not be overwritten").unwrap();

    rig.mock_a.clipboard().set_external(ClipboardContent::Files {
        paths: vec![big_file.clone(), sub_dir.clone()],
    });
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(rig.mock_b.clipboard().write_count(), 0);

    // Cross A -> B to trigger bulk file transfer!
    rig.cross_a_to_b();

    // B's clipboard must receive file references ONLY AFTER completion and BLAKE3 verification!
    assert!(
        rig.mock_b.clipboard().wait_for_writes(Duration::from_secs(10), |w| {
            w.iter().any(|c| matches!(c, ClipboardContent::Files { .. }))
        }),
        "B must receive file references on clipboard after bulk transfer completes"
    );

    let received_paths = match rig.mock_b.clipboard().current().unwrap() {
        ClipboardContent::Files { paths } => paths,
        other => panic!("expected Files on B clipboard, got {other:?}"),
    };
    assert_eq!(received_paths.len(), 2);
    assert_eq!(received_paths[0], rig.dl_b.join("report (1).bin"));
    assert_eq!(received_paths[1], rig.dl_b.join("Notes"));

    // Existing colliding file untouched; new file matches byte-for-byte!
    assert_eq!(
        fs::read(rig.dl_b.join("report.bin")).unwrap(),
        b"existing file must not be overwritten"
    );
    assert_eq!(fs::read(&received_paths[0]).unwrap(), big_bytes);
    assert_eq!(
        fs::read(received_paths[1].join("readme.txt")).unwrap(),
        b"hello folder"
    );
    assert_eq!(
        fs::read(received_paths[1].join("nested").join("data.txt")).unwrap(),
        b"nested data"
    );

    // No leftover `.seam-incoming-*` staging directory in Downloads/Seam!
    let leftovers: Vec<_> = fs::read_dir(&rig.dl_b)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(".seam-incoming-"))
        .collect();
    assert!(leftovers.is_empty(), "leftover staging dirs: {leftovers:?}");

    // Both A (`out`) and B (`in`) MUST surface the finished transfer as `state: "done"` in Snapshot!
    assert!(
        wait_until(Duration::from_secs(3), || {
            let sa = rig.engine_a.snapshot();
            let sb = rig.engine_b.snapshot();
            sa.transfers.iter().any(|t| {
                t.direction == TransferDirection::Out
                    && t.state == TransferState::Done
                    && t.peer == rig.id_b
                    && t.bytes == t.total
                    && t.total > 2 * 1024 * 1024
            }) && sb.transfers.iter().any(|t| {
                t.direction == TransferDirection::In
                    && t.state == TransferState::Done
                    && t.peer == rig.id_a
                    && t.bytes == t.total
                    && t.total > 2 * 1024 * 1024
            })
        }),
        "finished transfer must appear as 'done' in Snapshot.transfers on both hosts; A={:?}, B={:?}",
        rig.engine_a.snapshot().transfers,
        rig.engine_b.snapshot().transfers
    );

    // Verify camelCase JSON shape of Snapshot.options & Snapshot.transfers!
    let snap_json = serde_json::to_value(rig.engine_b.snapshot()).unwrap();
    assert_eq!(snap_json["options"]["clipboardSync"], serde_json::json!(true));
    assert_eq!(
        snap_json["options"]["clipboardMaxFileMb"],
        serde_json::json!(2048)
    );
    let xfer = &snap_json["transfers"][0];
    assert_eq!(xfer["direction"], serde_json::json!("in"));
    assert_eq!(xfer["state"], serde_json::json!("done"));
    assert_eq!(xfer["peer"], serde_json::json!(rig.id_a.to_string()));
    assert!(xfer["id"].is_string());
    assert!(xfer["name"].is_string());

    let _ = fs::remove_dir_all(&src_root);
}

#[test]
fn clipboard_sync_off_and_receiver_size_cap_enforced() {
    // 1. clipboardSync OFF on B -> B rejects incoming clipboard pushes.
    {
        let rig = TwoEngineRig::start("off-recv", true, false, 2048, 2048);
        rig.mock_a.clipboard().set_external(ClipboardContent::Text {
            plain: "should not arrive".into(),
            html: None,
        });
        rig.cross_a_to_b();
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(
            rig.mock_b.clipboard().write_count(),
            0,
            "receiver with clipboardSync=false must not accept clipboard pushes"
        );
    }

    // 2. Receiver clipboardMaxFileMb = 1 MiB rejects a 2 MiB file from A!
    {
        let rig = TwoEngineRig::start("cap-recv", true, true, 2048, 1);
        let src_root = temp_dir("oversized-src");
        let big = src_root.join("huge.bin");
        fs::write(&big, vec![0x55u8; 2 * 1024 * 1024]).unwrap();

        rig.mock_a.clipboard().set_external(ClipboardContent::Files {
            paths: vec![big],
        });
        rig.cross_a_to_b();

        assert!(
            wait_until(Duration::from_secs(5), || {
                rig.engine_a
                    .snapshot()
                    .transfers
                    .iter()
                    .any(|t| t.direction == TransferDirection::Out && t.state == TransferState::Failed)
            }),
            "oversized transfer must fail on sender when rejected by receiver cap; A={:?}",
            rig.engine_a.snapshot().transfers
        );
        assert_eq!(rig.mock_b.clipboard().write_count(), 0);
        assert_eq!(fs::read_dir(&rig.dl_b).unwrap().count(), 0);

        let _ = fs::remove_dir_all(&src_root);
    }
}

#[test]
fn echo_on_write_and_repeated_focus_changes_never_loop_for_files_text_or_images() {
    let _fixture = FILE_FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let rig = TwoEngineRig::start("no-echo-loop", true, true, 2048, 2048);

    // Enable simulated OS echo-on-write on BOTH hosts! Every time Seam writes to either host's
    // clipboard, the mock immediately fires the watcher callback — reproducing Windows 11
    // Clipboard History / macOS pboard sequence bumps.
    rig.mock_a.clipboard().set_echo_on_write(true);
    rig.mock_b.clipboard().set_echo_on_write(true);

    // 1. Copy one file on A -> cross A->B -> repeated focus ping-pong A<->B 6 times!
    let src_root = temp_dir("echo-file-src");
    let video = src_root.join("clip.mp4");
    let video_bytes: Vec<u8> = (0..(256 * 1024 + 13)).map(|i| (i % 239) as u8).collect();
    fs::write(&video, &video_bytes).unwrap();

    rig.mock_a.clipboard().set_external(ClipboardContent::Files {
        paths: vec![video.clone()],
    });
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(rig.mock_b.clipboard().write_count(), 0);

    // First crossing A -> B transfers the file ONCE.
    rig.cross_a_to_b();
    assert!(
        rig.mock_b.clipboard().wait_for_writes(Duration::from_secs(5), |w| {
            w.iter().any(|c| matches!(c, ClipboardContent::Files { .. }))
        }),
        "B must receive clip.mp4 on first focus grant"
    );
    // Simulate extra spurious OS clipboard notifications on both sides!
    rig.mock_b.clipboard().trigger_spurious_change();
    rig.mock_a.clipboard().trigger_spurious_change();

    // Wait for both sides to mark the single transfer Done.
    assert!(wait_until(Duration::from_secs(3), || {
        rig.engine_a
            .snapshot()
            .transfers
            .iter()
            .any(|t| t.state == TransferState::Done)
            && rig
                .engine_b
                .snapshot()
                .transfers
                .iter()
                .any(|t| t.state == TransferState::Done)
    }));

    // Ping-pong focus B <-> A six full round-trips with spurious OS events in between!
    for _ in 0..6 {
        rig.cross_b_to_a();
        rig.mock_a.clipboard().trigger_spurious_change();
        rig.cross_a_to_b();
        rig.mock_b.clipboard().trigger_spurious_change();
    }
    std::thread::sleep(Duration::from_millis(150));

    // Exactly ONE write on B, ZERO echoes back to A, ZERO duplicate files on disk!
    assert_eq!(
        rig.mock_b.clipboard().write_count(),
        1,
        "file must be delivered to B exactly once despite echo-on-write and repeated focus changes"
    );
    assert_eq!(
        rig.mock_a.clipboard().write_count(),
        0,
        "B must NEVER echo the received file back to A"
    );
    assert_eq!(
        rig.engine_a.snapshot().transfers.len(),
        1,
        "A must record exactly one outbound transfer; got {:?}",
        rig.engine_a.snapshot().transfers
    );
    assert_eq!(
        rig.engine_b.snapshot().transfers.len(),
        1,
        "B must record exactly one inbound transfer; got {:?}",
        rig.engine_b.snapshot().transfers
    );
    let dl_b_entries: Vec<_> = fs::read_dir(&rig.dl_b)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(dl_b_entries, vec!["clip.mp4".to_string()]);
    assert_eq!(fs::read_dir(&rig.dl_a).unwrap().count(), 0);

    // 2. Verify Text + HTML does not echo or re-send on repeated focus changes!
    rig.mock_a.clipboard().clear_writes();
    rig.mock_b.clipboard().clear_writes();
    let text = ClipboardContent::Text {
        plain: "no text echo".into(),
        html: Some("<b>no text echo</b>".into()),
    };
    rig.mock_b.clipboard().set_external(text.clone());
    rig.cross_b_to_a();
    assert!(rig
        .mock_a
        .clipboard()
        .wait_for_writes(Duration::from_secs(5), |w| w.contains(&text)));
    for _ in 0..4 {
        rig.cross_a_to_b();
        rig.mock_b.clipboard().trigger_spurious_change();
        rig.cross_b_to_a();
        rig.mock_a.clipboard().trigger_spurious_change();
    }
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(rig.mock_a.clipboard().write_count(), 1);
    assert_eq!(rig.mock_b.clipboard().write_count(), 0);

    // 3. Verify PNG Image does not echo or re-send on repeated focus changes!
    rig.mock_a.clipboard().clear_writes();
    rig.mock_b.clipboard().clear_writes();
    let mut dib = vec![0u8; 44];
    dib[0..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&1i32.to_le_bytes());
    dib[8..12].copy_from_slice(&1i32.to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&32u16.to_le_bytes());
    dib[40..44].copy_from_slice(&[0x11, 0x22, 0x33, 0xFF]);
    let img = ClipboardContent::Image {
        png: seam_clipboard::dib_to_png(&dib).unwrap(),
    };
    rig.mock_a.clipboard().set_external(img.clone());
    rig.cross_a_to_b();
    assert!(rig
        .mock_b
        .clipboard()
        .wait_for_writes(Duration::from_secs(5), |w| w.contains(&img)));
    for _ in 0..4 {
        rig.cross_b_to_a();
        rig.mock_a.clipboard().trigger_spurious_change();
        rig.cross_a_to_b();
        rig.mock_b.clipboard().trigger_spurious_change();
    }
    std::thread::sleep(Duration::from_millis(120));
    assert_eq!(rig.mock_b.clipboard().write_count(), 1);
    assert_eq!(rig.mock_a.clipboard().write_count(), 0);

    let _ = fs::remove_dir_all(&src_root);
}

#[test]
fn identical_file_already_in_downloads_seam_is_reused_without_numbered_duplicates() {
    let _fixture = FILE_FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let rig = TwoEngineRig::start("disk-dedup", true, true, 2048, 2048);
    rig.mock_a.clipboard().set_echo_on_write(true);
    rig.mock_b.clipboard().set_echo_on_write(true);

    let src_root = temp_dir("disk-dedup-src");
    let movie = src_root.join("movie.mp4");
    let movie_bytes = b"identical-movie-content-1234567890";
    fs::write(&movie, movie_bytes).unwrap();

    // Pre-populate B's Downloads/Seam with an IDENTICAL copy of `movie.mp4`.
    fs::write(rig.dl_b.join("movie.mp4"), movie_bytes).unwrap();

    rig.mock_a.clipboard().set_external(ClipboardContent::Files {
        paths: vec![movie.clone()],
    });
    rig.cross_a_to_b();
    assert!(rig.mock_b.clipboard().wait_for_writes(Duration::from_secs(5), |w| {
        w.iter().any(|c| matches!(c, ClipboardContent::Files { .. }))
    }));

    // Must reuse `movie.mp4` and NOT create `movie (1).mp4`!
    assert_eq!(
        rig.mock_b.clipboard().current(),
        Some(ClipboardContent::Files {
            paths: vec![rig.dl_b.join("movie.mp4")],
        })
    );
    assert!(!rig.dl_b.join("movie (1).mp4").exists());

    // Now simulate B copying something else (clearing A's peer_delivered for B), then A copying
    // the exact same file again: B MUST STILL reuse `movie.mp4` without creating `movie (1).mp4`!
    rig.mock_b.clipboard().clear_writes();
    rig.mock_b.clipboard().set_external(ClipboardContent::Text {
        plain: "intermediate".into(),
        html: None,
    });
    rig.cross_b_to_a();
    assert!(rig
        .mock_a
        .clipboard()
        .wait_for_writes(Duration::from_secs(5), |w| !w.is_empty()));

    rig.mock_a.clipboard().set_external(ClipboardContent::Files {
        paths: vec![movie],
    });
    rig.cross_a_to_b();
    assert!(rig.mock_b.clipboard().wait_for_writes(Duration::from_secs(5), |w| {
        w.iter().any(|c| matches!(c, ClipboardContent::Files { .. }))
    }));
    assert_eq!(
        rig.mock_b.clipboard().current(),
        Some(ClipboardContent::Files {
            paths: vec![rig.dl_b.join("movie.mp4")],
        })
    );
    let dl_b_names: Vec<_> = fs::read_dir(&rig.dl_b)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(dl_b_names, vec!["movie.mp4".to_string()]);

    let _ = fs::remove_dir_all(&src_root);
}

#[test]
fn three_engines_one_copy_delivers_once_per_peer_without_echo_or_repush() {
    let _fixture = FILE_FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let dir_a = temp_dir("three-cfg-a");
    let dir_b = temp_dir("three-cfg-b");
    let dir_c = temp_dir("three-cfg-c");
    let dl_a = temp_dir("three-dl-a");
    let dl_b = temp_dir("three-dl-b");
    let dl_c = temp_dir("three-dl-c");

    let id_a = Uuid::from_u128(0xAA11);
    let id_b = Uuid::from_u128(0xBB22);
    let id_c = Uuid::from_u128(0xCC33);

    let (mock_a, backend_a) = MockPlatform::with_os_and_downloads(
        Os::Windows,
        vec![display(1, 1000, 800)],
        Some(dl_a.clone()),
    );
    let (mock_b, backend_b) = MockPlatform::with_os_and_downloads(
        Os::MacOs,
        vec![display(2, 1000, 800)],
        Some(dl_b.clone()),
    );
    let (mock_c, backend_c) = MockPlatform::with_os_and_downloads(
        Os::MacOs,
        vec![display(3, 1000, 800)],
        Some(dl_c.clone()),
    );

    mock_a.clipboard().set_echo_on_write(true);
    mock_b.clipboard().set_echo_on_write(true);
    mock_c.clipboard().set_echo_on_write(true);

    let engine_a = Engine::start_with_backend(dir_a.clone(), backend_a, loopback_opts(id_a, "A"))
        .unwrap();
    let engine_b = Engine::start_with_backend(dir_b.clone(), backend_b, loopback_opts(id_b, "B"))
        .unwrap();
    let engine_c = Engine::start_with_backend(dir_c.clone(), backend_c, loopback_opts(id_c, "C"))
        .unwrap();

    let code = engine_a.create_space("TriClip", None).unwrap();
    let addr_a = engine_a.listen_addr().unwrap();
    engine_b.join_space_at(&code, None, &[addr_a]).unwrap();
    engine_c.join_space_at(&code, None, &[addr_a]).unwrap();
    engine_b
        .connect_manual(&engine_c.listen_addr().unwrap().to_string())
        .unwrap();

    assert!(
        wait_until(Duration::from_secs(8), || {
            let sa = engine_a.snapshot();
            let sb = engine_b.snapshot();
            let sc = engine_c.snapshot();
            sa.peers.iter().filter(|p| p.online).count() == 2
                && sb.peers.iter().filter(|p| p.online).count() == 2
                && sc.peers.iter().filter(|p| p.online).count() == 2
                && sa.active_host == id_a
                && sb.active_host == id_a
                && sc.active_host == id_a
        }),
        "three engines failed to form full mesh"
    );

    // Arrange A | B | C horizontally.
    engine_a
        .set_layout(Layout::new(
            20,
            id_a,
            vec![
                Placement {
                    host: id_a,
                    display_id: 1,
                    gx: 0,
                    gy: 0,
                    w: 1000,
                    h: 800,
                },
                Placement {
                    host: id_b,
                    display_id: 2,
                    gx: 1000,
                    gy: 0,
                    w: 1000,
                    h: 800,
                },
                Placement {
                    host: id_c,
                    display_id: 3,
                    gx: 2000,
                    gy: 0,
                    w: 1000,
                    h: 800,
                },
            ],
        ))
        .unwrap();
    assert!(wait_until(Duration::from_secs(4), || {
        engine_b.snapshot().layout.version >= 21 && engine_c.snapshot().layout.version >= 21
    }));

    // Copy one file on A.
    let src_root = temp_dir("three-src");
    let file_a = src_root.join("shared.bin");
    fs::write(&file_a, vec![0x42u8; 64 * 1024]).unwrap();
    mock_a.clipboard().set_external(ClipboardContent::Files {
        paths: vec![file_a],
    });
    std::thread::sleep(Duration::from_millis(80));

    let cross_a_to_b = || {
        let _ = mock_a.emit(CapturedEvent::Move {
            x: 500.0,
            y: 400.0,
            dx: -600.0,
            dy: 0.0,
        });
        assert!(mock_a.emit(CapturedEvent::Move {
            x: 999.0,
            y: 400.0,
            dx: 10.0,
            dy: 0.0,
        }));
        assert!(wait_until(Duration::from_secs(4), || {
            engine_a.snapshot().active_host == id_b
                && engine_b.snapshot().active_host == id_b
                && engine_c.snapshot().active_host == id_b
        }));
    };
    let cross_b_to_c = || {
        let _ = mock_b.emit(CapturedEvent::Move {
            x: 500.0,
            y: 400.0,
            dx: 600.0,
            dy: 0.0,
        });
        mock_b.set_cursor_pos(2, 998.0, 400.0);
        assert!(mock_b.emit(CapturedEvent::Move {
            x: 999.0,
            y: 400.0,
            dx: 10.0,
            dy: 0.0,
        }));
        assert!(wait_until(Duration::from_secs(4), || {
            engine_a.snapshot().active_host == id_c
                && engine_b.snapshot().active_host == id_c
                && engine_c.snapshot().active_host == id_c
        }));
    };
    let cross_c_to_b = || {
        let _ = mock_c.emit(CapturedEvent::Move {
            x: 500.0,
            y: 400.0,
            dx: 600.0,
            dy: 0.0,
        });
        mock_c.set_cursor_pos(3, 2.0, 400.0);
        assert!(mock_c.emit(CapturedEvent::Move {
            x: 0.0,
            y: 400.0,
            dx: -10.0,
            dy: 0.0,
        }));
        assert!(wait_until(Duration::from_secs(4), || {
            engine_a.snapshot().active_host == id_b
                && engine_b.snapshot().active_host == id_b
                && engine_c.snapshot().active_host == id_b
        }));
    };
    let cross_b_to_a = || {
        let _ = mock_b.emit(CapturedEvent::Move {
            x: 500.0,
            y: 400.0,
            dx: -600.0,
            dy: 0.0,
        });
        mock_b.set_cursor_pos(2, 2.0, 400.0);
        assert!(mock_b.emit(CapturedEvent::Move {
            x: 0.0,
            y: 400.0,
            dx: -10.0,
            dy: 0.0,
        }));
        assert!(wait_until(Duration::from_secs(4), || {
            engine_a.snapshot().active_host == id_a
                && engine_b.snapshot().active_host == id_a
                && engine_c.snapshot().active_host == id_a
        }));
    };

    // Move focus A -> B -> C, then bounce back and forth multiple times!
    cross_a_to_b();
    assert!(mock_b.clipboard().wait_for_writes(Duration::from_secs(5), |w| {
        w.iter().any(|c| matches!(c, ClipboardContent::Files { .. }))
    }));
    cross_b_to_c();
    assert!(mock_c.clipboard().wait_for_writes(Duration::from_secs(5), |w| {
        w.iter().any(|c| matches!(c, ClipboardContent::Files { .. }))
    }));

    for _ in 0..3 {
        cross_c_to_b();
        mock_b.clipboard().trigger_spurious_change();
        cross_b_to_a();
        mock_a.clipboard().trigger_spurious_change();
        cross_a_to_b();
        cross_b_to_c();
        mock_c.clipboard().trigger_spurious_change();
    }
    std::thread::sleep(Duration::from_millis(150));

    // A pushed ONCE to B and ONCE to C; ZERO echoes back to A; ZERO duplicates!
    assert_eq!(mock_a.clipboard().write_count(), 0);
    assert_eq!(mock_b.clipboard().write_count(), 1);
    assert_eq!(mock_c.clipboard().write_count(), 1);

    let a_xfers = engine_a.snapshot().transfers;
    assert_eq!(
        a_xfers.len(),
        2,
        "A must have exactly 2 outbound transfers (one to B, one to C); got {a_xfers:?}"
    );
    assert!(a_xfers.iter().all(|t| t.state == TransferState::Done));
    assert_eq!(engine_b.snapshot().transfers.len(), 1);
    assert_eq!(engine_c.snapshot().transfers.len(), 1);

    engine_a.shutdown();
    engine_b.shutdown();
    engine_c.shutdown();
    let _ = fs::remove_dir_all(&dir_a);
    let _ = fs::remove_dir_all(&dir_b);
    let _ = fs::remove_dir_all(&dir_c);
    let _ = fs::remove_dir_all(&dl_a);
    let _ = fs::remove_dir_all(&dl_b);
    let _ = fs::remove_dir_all(&dl_c);
    let _ = fs::remove_dir_all(&src_root);
}

/// Headless copy-to-paste-ready timing. The rig owns and removes both copies on drop.
#[test]
#[ignore = "manual 2 GiB loopback timing fixture"]
fn file_paste_ready_latency() {
    for folder in [false, true] {
        let rig = TwoEngineRig::start("paste-ready", true, true, 2048, 2048);
        let path = rig.dir_a.join(if folder { "folder" } else { "large.bin" });
        if folder {
            fs::create_dir(&path).unwrap();
            for i in 0..1000 {
                fs::write(path.join(format!("{i:04}.bin")), [42; 1024]).unwrap();
            }
        } else {
            fs::File::create(&path)
                .unwrap()
                .set_len(2 * 1024 * 1024 * 1024)
                .unwrap();
        }
        let start = Instant::now();
        rig.mock_a
            .clipboard()
            .set_external(ClipboardContent::Files { paths: vec![path] });
        let announced = start.elapsed();
        assert!(rig
            .mock_b
            .clipboard()
            .wait_for_promise(Duration::from_secs(5)));
        let ready = start.elapsed();
        assert_eq!(fs::read_dir(&rig.dl_b).unwrap().count(), 0);
        eprintln!("folder={folder} copy callback {announced:?}, paste ready {ready:?}");
    }
}

fn large_promise(rig: &TwoEngineRig, name: &str) -> std::sync::Arc<seam_clipboard::FilePromise> {
    let path = rig.dir_a.join(name);
    fs::File::create(&path)
        .unwrap()
        .set_len(64 * 1024 * 1024)
        .unwrap();
    rig.mock_a
        .clipboard()
        .set_external(ClipboardContent::Files { paths: vec![path] });
    assert!(wait_until(Duration::from_secs(5), || rig
        .mock_b
        .clipboard()
        .promise()
        .is_some_and(|p| p.roots() == [name])));
    rig.mock_b.clipboard().promise().unwrap()
}

#[test]
fn large_file_waits_through_focus_and_echo_then_streams_on_paste() {
    let _fixture = FILE_FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let rig = TwoEngineRig::start("lazy", true, true, 128, 128);
    rig.mock_b.clipboard().set_echo_on_write(true);
    let p = large_promise(&rig, "disk.bin");
    rig.cross_a_to_b();
    rig.mock_b.clipboard().trigger_spurious_change();
    assert!(rig
        .engine_b
        .snapshot()
        .transfers
        .iter()
        .any(|t| t.state == TransferState::Offered));
    assert!(!p.requested());
    assert!(fs::read_dir(&rig.dl_b).unwrap().next().is_none());
    let mut buf = [1; 4096];
    assert_eq!(p.read_at(0, 0, &mut buf).unwrap(), buf.len());
    assert_eq!(buf, [0; 4096]);
    let paths = p.paths().unwrap();
    assert_eq!(fs::metadata(&paths[0]).unwrap().len(), 64 * 1024 * 1024);
    assert_eq!(rig.mock_a.clipboard().write_count(), 0);
    assert_eq!(rig.engine_b.snapshot().transfers.len(), 1);

    // Copying X again after an unpasted Y must replace Y even though B delivered X previously.
    let superseded = large_promise(&rig, "other.bin");
    rig.mock_a.clipboard().set_external(ClipboardContent::Files { paths: vec![rig.dir_a.join("disk.bin")] });
    assert!(wait_until(Duration::from_secs(5), || rig.mock_b.clipboard().promise()
        .is_some_and(|p| p.roots() == ["disk.bin"])));
    assert!(superseded.paths().is_err());

}

#[test]
fn cancelling_a_promise_from_either_end_wakes_a_blocked_paste() {
    let _fixture = FILE_FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    for receiver in [false, true] {
        let rig = TwoEngineRig::start("cancel-paste", true, true, 128, 128);
        let promise = large_promise(&rig, "cancel.bin");
        let blocked = std::thread::spawn(move || promise.paths());
        assert!(wait_until(Duration::from_secs(5), || fs::read_dir(
            &rig.dl_b
        )
        .unwrap()
        .next()
        .is_some()));
        if receiver {
            rig.engine_b.cancel_transfer(None);
        } else {
            rig.engine_a.cancel_transfer(None);
        }
        assert!(blocked.join().unwrap().is_err());
        assert!(wait_until(Duration::from_secs(3), || fs::read_dir(
            &rig.dl_b
        )
        .unwrap()
        .next()
        .is_none()));
    }
}

#[test]
fn superseded_and_offline_offers_fail_without_creating_files() {
    let _fixture = FILE_FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let rig = TwoEngineRig::start("stale", true, true, 128, 128);
    let old = large_promise(&rig, "old.bin");
    let current = large_promise(&rig, "current.bin");
    assert!(old.paths().unwrap_err().to_string().contains("superseded"));
    rig.engine_a.leave_space();
    assert!(wait_until(Duration::from_secs(5), || current.failed()));
    assert!(current.paths().unwrap_err().to_string().contains("offline"));
    assert!(fs::read_dir(&rig.dl_b).unwrap().next().is_none());
}

#[test]
fn disconnect_during_paste_wakes_reader_and_removes_staging() {
    let _fixture = FILE_FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let rig = TwoEngineRig::start("offline-paste", true, true, 128, 128);
    let promise = large_promise(&rig, "unfinished.bin");
    let mut prefix = [1u8; 4096];
    assert_eq!(promise.read_at(0, 0, &mut prefix).unwrap(), prefix.len());
    let reader = std::thread::spawn(move || promise.paths());
    rig.engine_a.leave_space();
    assert!(reader.join().unwrap().is_err());
    assert!(wait_until(Duration::from_secs(5), || fs::read_dir(&rig.dl_b)
        .unwrap().next().is_none()));
}

#[test]
fn previously_received_text_can_replace_a_new_file_promise() {
    let _fixture = FILE_FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let rig = TwoEngineRig::start("copy-again", true, true, 128, 128);
    let text = ClipboardContent::Text { plain: "keep this".into(), html: None };
    rig.mock_a.clipboard().set_external(text.clone());
    rig.cross_a_to_b();
    assert!(rig.mock_b.clipboard().wait_for_writes(Duration::from_secs(5), |w| w.contains(&text)));
    let offer = large_promise(&rig, "waiting.bin");
    rig.mock_b.clipboard().set_external(text.clone());
    assert!(offer.failed());
    rig.cross_b_to_a();
    assert!(rig.mock_a.clipboard().wait_for_writes(Duration::from_secs(5), |w| w.contains(&text)));
}

#[test]
fn unavailable_native_promises_fetch_real_paths_and_replaced_sources_fail() {
    let _fixture = FILE_FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let rig = TwoEngineRig::start("promise-fallback", true, true, 128, 128);
    let large = large_promise(&rig, "changed.bin");
    fs::write(rig.dir_a.join("changed.bin"), b"different file").unwrap();
    assert!(large.paths().is_err());
    assert!(fs::read_dir(&rig.dl_b).unwrap().next().is_none());

    rig.mock_b.clipboard().set_promises_unavailable(true);
    let file = rig.dir_a.join("fallback.bin");
    fs::write(&file,b"fallback contents").unwrap();
    rig.mock_a.clipboard().set_external(ClipboardContent::Files { paths: vec![file] });
    // No focus switch or user paste is needed after promise registration fails.
    assert!(rig.mock_b.clipboard().wait_for_writes(Duration::from_secs(5), |w| !w.is_empty()));
    assert_eq!(fs::read(rig.dl_b.join("fallback.bin")).unwrap(), b"fallback contents");
}

#[test]
fn copying_files_over_the_local_limit_reports_one_error_without_names() {
    let _guard = FILE_FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    // A's own Max file size is 1 MB.
    let rig = TwoEngineRig::start("cap-send", true, true, 1, 2048);
    let src_root = temp_dir("oversized-local");
    let big = src_root.join("secret-report.bin");
    fs::write(&big, vec![0x55u8; 2 * 1024 * 1024]).unwrap();

    let mut events = rig.engine_a.subscribe();
    let errors = |events: &mut tokio::sync::broadcast::Receiver<seam_daemon::EngineEvent>| {
        let mut found = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let seam_daemon::EngineEvent::Error(message) = event {
                found.push(message);
            }
        }
        found
    };

    rig.mock_a.clipboard().set_external(ClipboardContent::Files {
        paths: vec![big.clone()],
    });
    // The OS often reports one copy several times.
    rig.mock_a.clipboard().trigger_spurious_change();
    rig.mock_a.clipboard().trigger_spurious_change();

    let found = errors(&mut events);
    assert_eq!(found.len(), 1, "one copy must raise one error, got {found:?}");
    assert!(found[0].contains("Max file size"), "{found:?}");
    assert!(found[0].contains("1 MB"), "{found:?}");
    assert!(!found[0].contains("secret-report"), "{found:?}");
    assert!(rig.engine_a.snapshot().transfers.is_empty());

    // Copying the same files again is a new attempt and is reported again.
    rig.mock_a.clipboard().set_external(ClipboardContent::Text {
        plain: "between".into(),
        html: None,
    });
    rig.mock_a.clipboard().set_external(ClipboardContent::Files {
        paths: vec![big],
    });
    assert_eq!(errors(&mut events).len(), 1);

    // A file that cannot be read is reported too, again without its name.
    rig.mock_a.clipboard().set_external(ClipboardContent::Files {
        paths: vec![src_root.join("secret-missing.bin")],
    });
    let found = errors(&mut events);
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(!found[0].contains("secret-missing"), "{found:?}");

    let _ = fs::remove_dir_all(&src_root);
}

//! Seam daemon engine gluing together `seam-core`, `seam-net`, and `seam-platform`.
//!
//! Consumed by both the Tauri desktop app (`app/src-tauri`) and the headless `seam-cli` binary.

pub mod audio;
pub(crate) mod awdl;
pub mod clipboard;
pub mod config;
pub mod diagnostics;
pub mod engine;
pub mod link_profile;
pub(crate) mod link_diagnostics;
pub mod mock;
pub(crate) mod overlay_diagnostics;
pub(crate) mod cursor_return_diagnostics;
pub(crate) mod crossing_diagnostics;
pub(crate) mod input_gauges;
mod focus_trace_file;
pub use focus_trace_file::start_focus_trace_file_if_asked;
pub mod password_vault;
pub mod space;
pub mod types;

pub use audio::{AudioManager, AudioSnapshot, AudioSourceSnapshot, AudioState};
pub use clipboard::disk_space::{DiskProbe, FAT32_MAX_FILE_BYTES};
pub use clipboard::file_drag::{DragReason, DragSource, DragView, FileDrags, DRAG_LIFETIME, DRAG_TRANSFER_BIT};
pub use clipboard::{
    ClipboardManager, TransferTracker, FINISHED_TRANSFER_RETENTION, PROGRESS_EVENT_MIN_INTERVAL,
};
pub use config::{
    current_os, default_config_dir, default_host_name, Config, ConfigDamaged, KnownPeer, Options,
    SpaceConfig, UpdateChannel,
    DEFAULT_CORNER_DEADZONE, DEFAULT_EMERGENCY_HOTKEY,
};
pub use engine::{snapshot_from_config, Engine, EngineStartOptions, PlatformBackend};
pub use password_vault::PasswordVaultKind;
pub use seam_audio::mock::MockAudioHandle;
pub use seam_audio::AudioBackend;
pub use seam_clipboard::{
    ClipboardBackend, ClipboardContent, DragBackend, DragProbe, MockClipboard, MockDrag, DEFAULT_CLIPBOARD_MAX_FILE_MB,
    MAX_INLINE_CLIPBOARD_BYTES,
};
pub use seam_net::{
    BenchReport, IpBackoffConfig, JoinError, LatencySummary, MotionStatsSnapshot, NodeIdentity,
    PeerLinkQuality, PeerNetDiagnostics,
};
pub use seam_platform::{run_helper_process_if_asked, DisplayPosition, PermissionKind};
pub use seam_proto::{
    DisplayInfo, FocusState, HostId, HostInfo, Layout, ModifierLayout, Os, Placement, SpaceMember,
    SpaceState,
};
pub use tokio::sync::broadcast::error::RecvError as EventRecvError;
pub use tokio::sync::broadcast::Receiver as EventReceiver;
pub use types::{
    LinkHint,
    ArrangementNotice, ClipboardHistoryItem, ClipboardHistorySource, CodeAdvice, EngineDiagnostics, EngineEvent, EngineNotice, JoinsAutoClosed,
    LocalHostSnapshot, PeerCompatibility, PeerSnapshot, SlowChannel, SlowDirection,
    PermissionsSnapshot, Snapshot, SpaceMemberSnapshot, SpaceSnapshot, TransferDirection,
    TransferSnapshot, TransferState,
};

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use seam_net::{
        UdpFaultConfig, DEFAULT_UDP_FALLBACK_TIMEOUT, DEFAULT_UDP_KEEPALIVE_INTERVAL,
    };
    use seam_platform::CapturedEvent;
    use seam_proto::keymap::hid;
    use seam_proto::{
        Button, DisplayInfo, Layout, ModifierLayout, MomentumPhase, Os, Placement, PointerDevice,
        ScrollEvent, ScrollPhase,
    };
    use uuid::Uuid;

    use crate::mock::{InjectedEvent, MockPlatform};
    use crate::{Engine, EngineEvent, EngineStartOptions};

    fn temp_config_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("seam-test-{label}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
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

    fn loopback_start_opts(host_id: Uuid, host_name: &str) -> EngineStartOptions {
        EngineStartOptions {
            // These add several computers in a row; joining that closes by itself has its own tests.
            auto_close_joins: false,
            bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            enable_mdns: false,
            ping_interval: Duration::from_millis(100),
            peer_timeout: Duration::from_millis(500),
            udp_keepalive_interval: DEFAULT_UDP_KEEPALIVE_INTERVAL,
            udp_fallback_timeout: DEFAULT_UDP_FALLBACK_TIMEOUT,
            udp_fault: UdpFaultConfig::default(),
            ip_backoff: seam_net::IpBackoffConfig::default(),
            host_id: Some(host_id),
            host_name: Some(host_name.to_string()),
            ..EngineStartOptions::default()
        }
    }

    fn cross_after_restart(
        sender: &Engine,
        source: &crate::mock::MockHandle,
        receiver: &Engine,
        sink: &crate::mock::MockHandle,
    ) {
        let wait = Duration::from_secs(5);
        assert!(wait_until(wait, || receiver
            .snapshot()
            .layout
            .placements
            .len()
            == 2));
        let local = sender.snapshot().local.id;
        let mut layout = receiver.snapshot().layout;
        for display in &mut layout.placements {
            display.gx = if display.host == local { 1920 } else { 0 };
            display.gy = 0;
        }
        receiver.set_layout(layout).unwrap();
        assert!(wait_until(wait, || sender.snapshot().layout
            == receiver.snapshot().layout));
        assert!(!source.is_grabbed());
        assert!(wait_until(wait, || source.emit(CapturedEvent::Move {
            x: 0.0,
            y: 317.0,
            dx: -5.0,
            dy: 0.0,
        })));
        assert!(sink.wait_for_injected(wait, |events| events.iter().any(
            |e| matches!(e, InjectedEvent::MoveAbs { x, y, .. } if *x == 1919.0 && *y == 317.0)
        )));
    }

    fn wait_until<F>(timeout: Duration, mut cond: F) -> bool
    where
        F: FnMut() -> bool,
    {
        let deadline = Instant::now() + timeout;
        while !cond() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// Two-engine test covering:
    /// - Single cursor (creator A is focus ungrabbed; joiner B is grabbed automatically)
    /// - Combined devices: keyboard of B types on A while focus is A (with Positional remap!)
    /// - Crossing from A -> B by A's local motion; Snapshot `activeHost` matches on both hosts
    /// - Injected motion on B (driven by A's mouse) crosses back from B -> A!
    /// - ScrollEvent with PointerDevice::Mouse / Trackpad forwarded end-to-end
    /// - Snapshot camelCase v0.2 fields (`combineDevices`, `modifierLayout`, `activeHost`)
    #[test]
    fn two_engines_single_cursor_combined_keyboard_crossing_and_injected_return() {
        let dir_a = temp_config_dir("v2-a");
        let dir_b = temp_config_dir("v2-b");

        let id_a = Uuid::from_u128(1);
        let id_b = Uuid::from_u128(2);

        let (mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let (mock_b, backend_b) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);

        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_start_opts(id_a, "Studio-PC"),
        )
        .unwrap();
        let engine_b = Engine::start_with_backend(
            dir_b.clone(),
            backend_b,
            loopback_start_opts(id_b, "MacBook"),
        )
        .unwrap();

        let code = engine_a.create_space("Desk", None).unwrap();
        engine_b
            .join_space_at(&code, None, &[engine_a.listen_addr().unwrap()])
            .unwrap();

        // Wait for connection, UDP keepalive confirmation, and single-cursor convergence:
        // A (creator, epoch 1) is focus (ungrabbed); B (joiner, epoch 0) adopts Focus(A, 1) and grabs!
        assert!(wait_until(Duration::from_secs(5), || {
            let sa = engine_a.snapshot();
            let sb = engine_b.snapshot();
            sa.peers.iter().any(|p| p.id == id_b && p.online)
                && sb.peers.iter().any(|p| p.id == id_a && p.online)
                && sa.active_host == id_a
                && sb.active_host == id_a
                && !mock_a.is_grabbed()
                && mock_b.is_grabbed()
        }));

        // Verify v0.2/v0.3 camelCase Snapshot JSON fields.
        let snap_json = serde_json::to_value(engine_a.snapshot()).unwrap();
        assert_eq!(snap_json["activeHost"], serde_json::json!(id_a.to_string()));
        assert_eq!(snap_json["options"]["combineDevices"], serde_json::json!(true));
        assert_eq!(
            snap_json["options"]["modifierLayout"],
            serde_json::json!("positional")
        );
        assert!(snap_json["options"].get("swapCmdCtrl").is_none());
        assert!(snap_json["hints"].is_array(), "expected hints array in Snapshot");
        let peer_link = &snap_json["peers"][0]["link"];
        assert!(peer_link.is_object(), "expected peers[0].link in Snapshot");
        assert!(peer_link.get("rttMs").is_some());
        assert!(peer_link.get("jitterMs").is_some());
        assert!(peer_link.get("lossPct").is_some());
        assert!(peer_link.get("transport").is_some());

        // Apply layout: A [0..1920, 0..1080] left of B [1920..3360, 0..900].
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

        // 1. COMBINED DEVICES: Keyboard of B (MacBook) types on A (Windows) while focus is A!
        //    Default Positional layout: Mac Command (KEY_LEFT_GUI) -> Windows Alt (KEY_LEFT_ALT),
        //    Mac Option (KEY_LEFT_ALT) -> Windows Win (KEY_LEFT_GUI), Mac Control -> Windows Ctrl.
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_LEFT_GUI, // Mac Command
            down: true,
        }));
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_A,
            down: true,
        }));
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_A,
            down: false,
        }));
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_LEFT_GUI,
            down: false,
        }));

        assert!(
            mock_a.wait_for_injected(Duration::from_secs(3), |evs| {
                evs.contains(&InjectedEvent::Key {
                    usage: hid::KEY_LEFT_ALT, // Positional Mac Command -> Windows Alt
                    down: true,
                }) && evs.contains(&InjectedEvent::Key {
                    usage: hid::KEY_A,
                    down: true,
                }) && evs.contains(&InjectedEvent::Key {
                    usage: hid::KEY_A,
                    down: false,
                }) && evs.contains(&InjectedEvent::Key {
                    usage: hid::KEY_LEFT_ALT,
                    down: false,
                })
            }),
            "MacBook keyboard must type onto Windows host A; got {:?}",
            mock_a.injected()
        );

        // 2. Cross right edge of A -> FocusGrant to B: A grabs, B ungrabs & warps to (0, 400).
        assert!(mock_a.emit(CapturedEvent::Move {
            x: 1919.0,
            y: 400.0,
            dx: 5.0,
            dy: 0.0,
        }));
        assert!(mock_a.is_grabbed());
        assert!(mock_b.wait_for_grab(false, Duration::from_secs(3)));
        assert!(mock_b.wait_for_injected(Duration::from_secs(3), |evs| {
            evs.contains(&InjectedEvent::MoveAbs {
                display_id: 2,
                x: 0.0,
                y: 400.0,
            })
        }));
        // Both hosts report activeHost == B!
        assert_eq!(engine_a.snapshot().active_host, id_b);
        assert_eq!(engine_b.snapshot().active_host, id_b);

        // 3. Forward UDP motion + Mouse ScrollEvent + Windows Win key (Positional -> Mac Option) from A to B!
        let mouse_scroll = ScrollEvent {
            dx: 0.0,
            dy: -120.0,
            precise: false,
            device: PointerDevice::Mouse,
            phase: ScrollPhase::None,
            momentum: MomentumPhase::None,
        };
        assert!(mock_a.emit(CapturedEvent::Move {
            x: 960.0,
            y: 540.0,
            dx: 120.0,
            dy: 30.0,
        }));
        assert!(mock_a.emit(CapturedEvent::Scroll(mouse_scroll)));
        assert!(mock_a.emit(CapturedEvent::Key {
            usage: hid::KEY_LEFT_GUI, // Windows Win -> Mac Option (KEY_LEFT_ALT)
            down: true,
        }));
        assert!(mock_a.emit(CapturedEvent::Key {
            usage: hid::KEY_LEFT_GUI,
            down: false,
        }));

        assert!(
            mock_b.wait_for_injected(Duration::from_secs(3), |evs| {
                evs.contains(&InjectedEvent::MoveRel {
                    dx: 120.0,
                    dy: 30.0,
                }) && evs.contains(&InjectedEvent::Scroll(mouse_scroll))
                    && evs.contains(&InjectedEvent::Key {
                        usage: hid::KEY_LEFT_ALT,
                        down: true,
                    })
                    && evs.contains(&InjectedEvent::Key {
                        usage: hid::KEY_LEFT_ALT,
                        down: false,
                    })
            }),
            "host B injected mismatch: {:?}",
            mock_b.injected()
        );
        assert_eq!(mock_b.cursor_pos(), (2, 120.0, 430.0));

        // 4. Crossing back from B -> A decided by B's REAL cursor via injected motion from A!
        mock_a.clear_injected();
        assert!(mock_a.emit(CapturedEvent::Move {
            x: 960.0,
            y: 540.0,
            dx: -150.0,
            dy: 0.0,
        }));

        // B's `move_rel_checked(-150, 0)` hits outer Left edge at (0, 430) -> B grabs, sends
        // FocusGrant back to A at (1919, 430), and A ungrabs + warps!
        assert!(mock_b.wait_for_grab(true, Duration::from_secs(3)));
        assert!(mock_a.wait_for_grab(false, Duration::from_secs(3)));
        assert!(
            mock_a.wait_for_injected(Duration::from_secs(3), |evs| {
                evs.contains(&InjectedEvent::MoveAbs {
                    display_id: 1,
                    x: 1919.0,
                    y: 430.0,
                })
            }),
            "A must receive FocusGrant MoveAbs(1, 1919, 430); got {:?}",
            mock_a.injected()
        );
        assert_eq!(engine_a.snapshot().active_host, id_a);
        assert_eq!(engine_b.snapshot().active_host, id_a);

        engine_a.shutdown();
        engine_b.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    /// Three-engine full mesh test covering:
    /// - A, B, C arranged A [0..1920] | B [1920..3840] | C [3840..5760]
    /// - Crossing A -> B -> C driven purely by A's mouse (B crosses to C via injected motion!)
    /// - Key held on B across focus change A -> C is released on the RIGHT host (A, not C!)
    /// - Killing focus host C -> surviving hosts A and B both ungrab <= 1 s and converge via
    ///   (epoch, HostId) tie-break (higher HostId B keeps focus, lower HostId A grabs)!
    #[test]
    fn three_engines_injected_crossing_held_key_release_and_focus_kill_convergence() {
        let dir_a = temp_config_dir("tri-a");
        let dir_b = temp_config_dir("tri-b");
        let dir_c = temp_config_dir("tri-c");

        let id_a = Uuid::from_u128(10);
        let id_b = Uuid::from_u128(20);
        let id_c = Uuid::from_u128(30);

        let (mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let (mock_b, backend_b) = MockPlatform::with_os(Os::Windows, vec![display(2, 1920, 1080)]);
        let (mock_c, backend_c) = MockPlatform::with_os(Os::Windows, vec![display(3, 1920, 1080)]);

        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_start_opts(id_a, "NodeA"),
        )
        .unwrap();
        let engine_b = Engine::start_with_backend(
            dir_b.clone(),
            backend_b,
            loopback_start_opts(id_b, "NodeB"),
        )
        .unwrap();
        let engine_c = Engine::start_with_backend(
            dir_c.clone(),
            backend_c,
            loopback_start_opts(id_c, "NodeC"),
        )
        .unwrap();

        let code = engine_a.create_space("TriSpace", None).unwrap();
        let addr_a = engine_a.listen_addr().unwrap();
        engine_b.join_space_at(&code, None, &[addr_a]).unwrap();
        engine_c.join_space_at(&code, None, &[addr_a]).unwrap();

        // Connect B <-> C to form a full mesh (A-B and A-C connect on join).
        engine_b
            .connect_manual(&engine_c.listen_addr().unwrap().to_string())
            .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            let sa = engine_a.snapshot();
            let sb = engine_b.snapshot();
            let sc = engine_c.snapshot();
            sa.peers.iter().filter(|p| p.online).count() == 2
                && sb.peers.iter().filter(|p| p.online).count() == 2
                && sc.peers.iter().filter(|p| p.online).count() == 2
                && sa.active_host == id_a
                && sb.active_host == id_a
                && sc.active_host == id_a
                && !mock_a.is_grabbed()
                && mock_b.is_grabbed()
                && mock_c.is_grabbed()
        }));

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
                        w: 1920,
                        h: 1080,
                    },
                    Placement {
                        host: id_c,
                        display_id: 3,
                        gx: 3840,
                        gy: 0,
                        w: 1920,
                        h: 1080,
                    },
                ],
            ))
            .unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            engine_b.snapshot().layout.version >= 11 && engine_c.snapshot().layout.version >= 11
        }));

        // 1. Hold KEY_LEFT_SHIFT on B while focus is on A -> A injects SHIFT down!
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_LEFT_SHIFT,
            down: true,
        }));
        assert!(mock_a.wait_for_injected(Duration::from_secs(3), |evs| {
            evs.contains(&InjectedEvent::Key {
                usage: hid::KEY_LEFT_SHIFT,
                down: true,
            })
        }));

        // 2. Move A's mouse across A -> B (epoch 2), then push across B -> C (epoch 3) via
        //    injected motion from A!
        assert!(mock_a.emit(CapturedEvent::Move {
            x: 1919.0,
            y: 500.0,
            dx: 10.0,
            dy: 0.0,
        }));
        assert!(mock_b.wait_for_grab(false, Duration::from_secs(3)));
        assert!(wait_until(Duration::from_secs(3), || {
            engine_a.snapshot().active_host == id_b
                && engine_b.snapshot().active_host == id_b
                && engine_c.snapshot().active_host == id_b
        }));

        // Push across all of B using A's mouse (injected motion on B hits B's right outer edge -> C!).
        assert!(mock_a.emit(CapturedEvent::Move {
            x: 960.0,
            y: 540.0,
            dx: 2000.0,
            dy: 0.0,
        }));
        assert!(mock_c.wait_for_grab(false, Duration::from_secs(3)));
        assert!(mock_b.wait_for_grab(true, Duration::from_secs(3)));
        assert!(wait_until(Duration::from_secs(3), || {
            engine_a.snapshot().active_host == id_c
                && engine_b.snapshot().active_host == id_c
                && engine_c.snapshot().active_host == id_c
        }));

        // 3. NOW release KEY_LEFT_SHIFT on B while focus is on C!
        //    B MUST release SHIFT on A (the original host that received down), NOT on C!
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_LEFT_SHIFT,
            down: false,
        }));
        assert!(
            mock_a.wait_for_injected(Duration::from_secs(3), |evs| {
                evs.contains(&InjectedEvent::Key {
                    usage: hid::KEY_LEFT_SHIFT,
                    down: false,
                })
            }),
            "SHIFT held across focus change must release on original host A; got {:?}",
            mock_a.injected()
        );
        // 4. Hold KEY_K from B onto focus host C, then abruptly shut down C!
        //    - C releases KEY_K locally on shutdown
        //    - Surviving hosts A (id=10) and B (id=20) detect disconnect <= 1 s, ungrab,
        //      and converge deterministically to higher HostId B (id=20 > id=10) as single focus!
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_K,
            down: true,
        }));
        assert!(mock_c.wait_for_injected(Duration::from_secs(3), |evs| {
            evs.contains(&InjectedEvent::Key {
                usage: hid::KEY_K,
                down: true,
            })
        }));

        // Any spurious release from B to C would precede KEY_K on that reliable
        // lane. Wait for KEY_K before inspecting C, even if its thread runs late.
        assert!(
            !mock_c.injected().contains(&InjectedEvent::Key {
                usage: hid::KEY_LEFT_SHIFT,
                down: false,
            }),
            "spurious SHIFT up must NOT land on C"
        );

        // Shut down C concurrently so A & B's <= 1 s TCP-FIN focus convergence is measured from
        // the moment C begins tearing down without letting C's post-close disk config flush
        // pollute the convergence timer under parallel test I/O contention.
        std::thread::scope(|s| {
            let (shutdown_started_tx, shutdown_started_rx) = std::sync::mpsc::sync_channel(1);
            let focus_engine = &engine_c;
            let shutdown_c = s.spawn(move || {
                shutdown_started_tx.send(Instant::now()).unwrap();
                focus_engine.shutdown();
            });

            let kill_at = shutdown_started_rx.recv().unwrap();

            // Surviving hosts A and B must recover within <= 1 s and converge to a single
            // surviving focus host (either B wins an equal-epoch tie-break if both detect C's drop
            // together, or whichever detected C's TCP FIN first wins epoch+1 and replicates to the
            // other).
            assert!(
                wait_until(Duration::from_secs(2), || {
                    let fa = engine_a.snapshot().active_host;
                    let fb = engine_b.snapshot().active_host;
                    fa == fb
                        && ((fa == id_a && !mock_a.is_grabbed() && mock_b.is_grabbed())
                            || (fa == id_b && !mock_b.is_grabbed() && mock_a.is_grabbed()))
                }),
                "expected surviving hosts A and B to converge to one surviving focus host (A={:?} grabbed={}, B={:?} grabbed={})",
                engine_a.snapshot().active_host,
                mock_a.is_grabbed(),
                engine_b.snapshot().active_host,
                mock_b.is_grabbed()
            );
            assert!(
                kill_at.elapsed() <= Duration::from_secs(1),
                "focus recovery took too long: {:?}",
                kill_at.elapsed()
            );
            shutdown_c.join().expect("engine_c shutdown thread");
        });
        assert!(mock_c.injected().contains(&InjectedEvent::Key {
            usage: hid::KEY_K,
            down: false,
        }));

        // Verify the surviving non-focus host immediately forwards keyboard input to the survivor!
        let winner = engine_a.snapshot().active_host;
        let (loser_mock, winner_mock) = if winner == id_a {
            (&mock_b, &mock_a)
        } else {
            (&mock_a, &mock_b)
        };
        winner_mock.clear_injected();
        assert!(loser_mock.emit(CapturedEvent::Key {
            usage: hid::KEY_Y,
            down: true,
        }));
        assert!(loser_mock.emit(CapturedEvent::Key {
            usage: hid::KEY_Y,
            down: false,
        }));
        assert!(winner_mock.wait_for_injected(Duration::from_secs(2), |evs| {
            evs.contains(&InjectedEvent::Key {
                usage: hid::KEY_Y,
                down: true,
            }) && evs.contains(&InjectedEvent::Key {
                usage: hid::KEY_Y,
                down: false,
            })
        }));

        engine_a.shutdown();
        engine_b.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        let _ = std::fs::remove_dir_all(&dir_c);
    }

    /// Test `combine_devices = false`:
    /// - Non-focus host B stays grabbed (single cursor hidden)
    /// - Motion <= 3 units on B does NOT steal focus
    /// - Key press (or motion > 3 units) sends FocusTake -> A yields & grabs, B ungrabs at its
    ///   saved cursor position and replays the triggering event locally!
    #[test]
    fn combine_devices_off_takes_focus_back_and_replays_trigger_locally() {
        let dir_a = temp_config_dir("comb-a");
        let dir_b = temp_config_dir("comb-b");
        let id_a = Uuid::from_u128(101);
        let id_b = Uuid::from_u128(102);

        let (mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let (mock_b, backend_b) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);

        mock_b.set_cursor_pos(2, 410.0, 290.0);

        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_start_opts(id_a, "WinHost"),
        )
        .unwrap();
        let engine_b = Engine::start_with_backend(
            dir_b.clone(),
            backend_b,
            loopback_start_opts(id_b, "MacHost"),
        )
        .unwrap();

        // Turn off `combine_devices` on A before creating Space -> replicates to B!
        let mut opts_a = engine_a.snapshot().options;
        opts_a.combine_devices = false;
        engine_a.set_options(opts_a);

        let code = engine_a.create_space("SoloDevices", None).unwrap();
        engine_b
            .join_space_at(&code, None, &[engine_a.listen_addr().unwrap()])
            .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            !engine_b.snapshot().options.combine_devices
                && engine_b.snapshot().active_host == id_a
                && mock_b.is_grabbed()
                && !mock_a.is_grabbed()
        }));

        // Small jitter (4.0 units <= 6.0) on B must NOT steal focus from A.
        assert!(mock_b.emit(CapturedEvent::Move {
            x: 720.0,
            y: 450.0,
            dx: 4.0,
            dy: 0.0,
        }));
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(engine_a.snapshot().active_host, id_a);
        assert!(mock_b.is_grabbed());

        // Pressing a key on B requests FocusTake -> A yields (grabs), B ungrabs, warps to its
        // saved cursor (410, 290), and replays the triggering key press locally on B!
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_H,
            down: true,
        }));

        assert!(mock_a.wait_for_grab(true, Duration::from_secs(3)));
        assert!(mock_b.wait_for_grab(false, Duration::from_secs(3)));
        assert!(
            mock_b.wait_for_injected(Duration::from_secs(3), |evs| {
                evs.contains(&InjectedEvent::MoveAbs {
                    display_id: 2,
                    x: 410.0,
                    y: 290.0,
                }) && evs.contains(&InjectedEvent::Key {
                    usage: hid::KEY_H,
                    down: true,
                })
            }),
            "B must restore last cursor pos and replay triggering key locally; got {:?}",
            mock_b.injected()
        );
        assert_eq!(engine_a.snapshot().active_host, id_b);
        assert_eq!(engine_b.snapshot().active_host, id_b);
        // Key must NOT have been forwarded to A!
        assert!(
            !mock_a.injected().contains(&InjectedEvent::Key {
                usage: hid::KEY_H,
                down: true,
            }),
            "combine_devices=off must not forward triggering key to A"
        );

        // Now A is non-focus (grabbed). Motion > 6 units on A (8.5, 0) takes focus back to A
        // and replays the triggering relative motion locally on A!
        mock_a.clear_injected();
        assert!(mock_a.emit(CapturedEvent::Move {
            x: 960.0,
            y: 540.0,
            dx: 8.5,
            dy: 0.0,
        }));
        assert!(mock_b.wait_for_grab(true, Duration::from_secs(3)));
        assert!(mock_a.wait_for_grab(false, Duration::from_secs(3)));
        assert!(mock_a.wait_for_injected(Duration::from_secs(3), |evs| {
            evs.contains(&InjectedEvent::MoveRel { dx: 8.5, dy: 0.0 })
        }));
        assert_eq!(engine_a.snapshot().active_host, id_a);
        assert_eq!(engine_b.snapshot().active_host, id_a);

        engine_a.shutdown();
        engine_b.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    /// Test UDP 20% packet loss + reordering AND click after lost final UDP datagram:
    /// - 20% dropped + reordered UDP motion datagrams self-heal to the exact sum of deltas
    /// - Clicking after a lost trailing UDP datagram catches up via TCP `cum_dx/cum_dy` FIRST so
    ///   the click lands at the exact final cursor coordinates!
    #[test]
    fn udp_loss_20_percent_reordering_and_click_after_lost_datagram_exact_position() {
        let dir_a = temp_config_dir("udp-loss-a");
        let dir_b = temp_config_dir("udp-loss-b");
        let id_a = Uuid::from_u128(201);
        let id_b = Uuid::from_u128(202);

        let (mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let (mock_b, backend_b) = MockPlatform::with_os(Os::Windows, vec![display(2, 1920, 1080)]);

        // A starts as focus; B has 20% UDP loss + 4-packet reordering when forwarding to A!
        let opts_a = loopback_start_opts(id_a, "FocusA");
        let mut opts_b = loopback_start_opts(id_b, "LossyForwarderB");
        opts_b.udp_fault = UdpFaultConfig {
            block_udp: false,
            drop_percent: 20,
            reorder_depth: 4,
            seed: 1337,
            ..Default::default()
        };

        let engine_a = Engine::start_with_backend(dir_a.clone(), backend_a, opts_a).unwrap();
        let engine_b = Engine::start_with_backend(dir_b.clone(), backend_b, opts_b).unwrap();

        let code = engine_a.create_space("LossTest", None).unwrap();
        engine_b
            .join_space_at(&code, None, &[engine_a.listen_addr().unwrap()])
            .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            engine_a.snapshot().active_host == id_a
                && engine_b.snapshot().active_host == id_a
                && mock_b.is_grabbed()
                && engine_b
                    .diagnostics()
                    .peers
                    .iter()
                    .any(|p| p.host_id == id_a && p.udp_active)
        }));

        mock_a.set_cursor_pos(1, 200.0, 200.0);
        mock_a.clear_injected();

        // 1. Emit 80 motion deltas from B (under 20% UDP drop + 4-packet reorder), followed by
        //    a Left click! Even if the final UDP motion datagram(s) were dropped, the TCP click
        //    carries `(motion_seq, cum_dx, cum_dy)` and MUST catch up cursor position BEFORE
        //    injecting the click!
        let mut expected_dx = 0.0f64;
        let mut expected_dy = 0.0f64;
        for i in 1..=80 {
            let dx = 4.0;
            let dy = if i % 2 == 0 { 2.0 } else { 1.0 };
            expected_dx += dx;
            expected_dy += dy;
            assert!(mock_b.emit(CapturedEvent::Move {
                x: 960.0,
                y: 540.0,
                dx,
                dy,
            }));
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(mock_b.emit(CapturedEvent::Button {
            button: Button::Left,
            down: true,
        }));
        assert!(mock_b.emit(CapturedEvent::Button {
            button: Button::Left,
            down: false,
        }));

        assert!(mock_a.wait_for_injected(Duration::from_secs(3), |evs| {
            evs.contains(&InjectedEvent::Button {
                button: Button::Left,
                down: false,
            })
        }));

        let expected_x = 200.0 + expected_dx;
        let expected_y = 200.0 + expected_dy;

        // Verify the sum of all MoveRel events injected BEFORE Button::Left down equals exact cum!
        let evs = mock_a.injected();
        let click_idx = evs
            .iter()
            .position(|e| {
                matches!(
                    e,
                    InjectedEvent::Button {
                        button: Button::Left,
                        down: true
                    }
                )
            })
            .expect("Left down must be injected");
        let (sum_before_click_x, sum_before_click_y) = evs[..click_idx]
            .iter()
            .fold((0.0, 0.0), |(sx, sy), e| match e {
                InjectedEvent::MoveRel { dx, dy } => (sx + dx, sy + dy),
                _ => (sx, sy),
            });
        assert!(
            (sum_before_click_x - expected_dx).abs() < 1e-6
                && (sum_before_click_y - expected_dy).abs() < 1e-6,
            "click landed at wrong delta sum! before_click=({sum_before_click_x}, {sum_before_click_y}), expected=({expected_dx}, {expected_dy})"
        );

        let (disp_id, cur_x, cur_y) = mock_a.cursor_pos();
        assert_eq!(disp_id, 1);
        assert!(
            (cur_x - expected_x).abs() < 1e-6 && (cur_y - expected_y).abs() < 1e-6,
            "final cursor pos ({cur_x}, {cur_y}) != expected ({expected_x}, {expected_y})"
        );

        // 2. Now test a 100% dropped UDP move followed immediately by a click (explicitly proving
        //    click after lost datagram catches up to exact cum!).
        engine_b.shutdown();
        let mut opts_b2 = loopback_start_opts(id_b, "DropAllMotionB");
        opts_b2.udp_fault = UdpFaultConfig {
            block_udp: false,
            drop_percent: 100, // every UDP Motion datagram dropped; keepalives still flow!
            reorder_depth: 0,
            seed: 7,
            ..Default::default()
        };
        let (mock_b2, backend_b2) =
            MockPlatform::with_os(Os::Windows, vec![display(2, 1920, 1080)]);
        let engine_b2 = Engine::start_with_backend(dir_b.clone(), backend_b2, opts_b2).unwrap();
        engine_b2
            .connect_manual(&engine_a.listen_addr().unwrap().to_string())
            .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            engine_b2.snapshot().active_host == id_a && !mock_b2.is_grabbed()
        }));
        cross_after_restart(&engine_b2, &mock_b2, &engine_a, &mock_a);
        mock_a.set_cursor_pos(1, 100.0, 100.0);
        mock_a.clear_injected();

        // Send 3 moves (ALL 3 dropped over UDP!) and then Right click!
        for _ in 0..3 {
            assert!(mock_b2.emit(CapturedEvent::Move {
                x: 0.0,
                y: 0.0,
                dx: 25.0,
                dy: 10.0,
            }));
        }
        assert!(mock_b2.emit(CapturedEvent::Button {
            button: Button::Right,
            down: true,
        }));
        assert!(mock_a.wait_for_injected(Duration::from_secs(3), |evs| {
            evs.contains(&InjectedEvent::Button {
                button: Button::Right,
                down: true,
            })
        }));

        let evs2 = mock_a.injected();
        let rclick_idx = evs2
            .iter()
            .position(|e| {
                matches!(
                    e,
                    InjectedEvent::Button {
                        button: Button::Right,
                        down: true
                    }
                )
            })
            .unwrap();
        let (rx, ry) = evs2[..rclick_idx]
            .iter()
            .fold((0.0, 0.0), |(sx, sy), e| match e {
                InjectedEvent::MoveRel { dx, dy } => (sx + dx, sy + dy),
                _ => (sx, sy),
            });
        assert!(
            (rx - 75.0).abs() < 1e-6 && (ry - 30.0).abs() < 1e-6,
            "click after 100% lost UDP datagrams must catch up to (75, 30); got ({rx}, {ry})"
        );
        assert_eq!(mock_a.cursor_pos(), (1, 175.0, 130.0));

        engine_a.shutdown();
        engine_b2.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn emergency_hotkey_and_display_hotplug_recenters_removed_cursor_display() {
        let dir_a = temp_config_dir("emerg-a");
        let dir_b = temp_config_dir("emerg-b");
        let id_a = Uuid::from_u128(11);
        let id_b = Uuid::from_u128(22);

        let (mock_a, backend_a) = MockPlatform::with_os(
            Os::Windows,
            vec![
                display(1, 1920, 1080),
                DisplayInfo {
                    id: 9,
                    name: "Removable".to_string(),
                    local_x: 1920,
                    local_y: 0,
                    width: 1280,
                    height: 720,
                    scale: 1.0,
                    primary: false,
                },
            ],
        );
        let (mock_b, backend_b) = MockPlatform::with_os(Os::Windows, vec![display(2, 1920, 1080)]);

        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_start_opts(id_a, "WinA"),
        )
        .unwrap();
        let engine_b = Engine::start_with_backend(
            dir_b.clone(),
            backend_b,
            loopback_start_opts(id_b, "WinB"),
        )
        .unwrap();

        let code = engine_a.create_space("Lab", None).unwrap();
        engine_b
            .join_space_at(&code, None, &[engine_a.listen_addr().unwrap()])
            .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            engine_a.snapshot().active_host == id_a
                && engine_b.snapshot().active_host == id_a
                && mock_b.is_grabbed()
        }));

        // 1. Display hot-plug on focus host A while cursor is on display 9 (removed!) ->
        //    A re-centres cursor on primary display 1 at (960, 540)!
        mock_a.set_cursor_pos(9, 500.0, 300.0);
        mock_a.clear_injected();
        mock_a.set_displays(vec![display(1, 1920, 1080)]);
        assert!(
            mock_a.wait_for_injected(Duration::from_secs(3), |evs| {
                evs.contains(&InjectedEvent::MoveAbs {
                    display_id: 1,
                    x: 960.0,
                    y: 540.0,
                })
            }),
            "removing display holding cursor on F must re-center on primary; got {:?}",
            mock_a.injected()
        );

        // 2. Emergency hotkey Ctrl+Alt+Shift+Esc on non-focus host B takes focus unconditionally,
        //    ungrabs B, broadcasts Focus so A grabs, and releases held modifiers on A!
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_LEFT_CONTROL,
            down: true,
        }));
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_LEFT_ALT,
            down: true,
        }));
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_LEFT_SHIFT,
            down: true,
        }));
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_ESCAPE,
            down: true,
        }));

        assert!(!mock_b.is_grabbed(), "emergency hotkey must ungrab B");
        assert!(mock_a.wait_for_grab(true, Duration::from_secs(3)));
        assert_eq!(engine_b.snapshot().active_host, id_b);
        assert_eq!(engine_a.snapshot().active_host, id_b);
        assert!(mock_a.wait_for_injected(Duration::from_secs(3), |evs| {
            evs.contains(&InjectedEvent::Key {
                usage: hid::KEY_LEFT_CONTROL,
                down: false,
            }) && evs.contains(&InjectedEvent::Key {
                usage: hid::KEY_LEFT_ALT,
                down: false,
            }) && evs.contains(&InjectedEvent::Key {
                usage: hid::KEY_LEFT_SHIFT,
                down: false,
            })
        }));

        // 3. Backend `EmergencyRelease` on A takes focus back to A; B stays ungrabbed because B
        //    just triggered its own emergency release (SEAM-08-03).
        assert!(!mock_a.emit(CapturedEvent::EmergencyRelease));
        assert!(!mock_a.is_grabbed());
        assert!(wait_until(Duration::from_secs(3), || {
            engine_a.snapshot().active_host == id_a && engine_b.snapshot().active_host == id_a
        }));
        assert!(!mock_b.is_grabbed());

        engine_a.shutdown();
        engine_b.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn modifier_layout_replication_and_key_repeat_across_hosts() {
        let dir_a = temp_config_dir("opts-a");
        let dir_b = temp_config_dir("opts-b");
        let id_a = Uuid::from_u128(61);
        let id_b = Uuid::from_u128(62);

        let (mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let (mock_b, backend_b) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);

        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_start_opts(id_a, "WinHost"),
        )
        .unwrap();
        let engine_b = Engine::start_with_backend(
            dir_b.clone(),
            backend_b,
            loopback_start_opts(id_b, "MacHost"),
        )
        .unwrap();

        // Set `CtrlCmdSwap` on A before creating Space -> replicates to B!
        let mut opts_a = engine_a.snapshot().options;
        opts_a.modifier_layout = ModifierLayout::CtrlCmdSwap;
        engine_a.set_options(opts_a);

        let code = engine_a.create_space("SyncOpts", None).unwrap();
        engine_b
            .join_space_at(&code, None, &[engine_a.listen_addr().unwrap()])
            .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            engine_b.snapshot().options.modifier_layout == ModifierLayout::CtrlCmdSwap
                && engine_b.snapshot().active_host == id_a
                && mock_b.is_grabbed()
        }));

        // MacBook B sends Command + repeat + release -> CtrlCmdSwap maps Mac Command (LGUI) to
        // Windows Ctrl (LCONTROL)!
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_LEFT_GUI,
            down: true,
        }));
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_LEFT_GUI,
            down: true,
        }));
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_LEFT_GUI,
            down: false,
        }));
        assert!(mock_a.wait_for_injected(Duration::from_secs(3), |evs| {
            evs.contains(&InjectedEvent::Key {
                usage: hid::KEY_LEFT_CONTROL,
                down: true,
            }) && evs.contains(&InjectedEvent::KeyRepeat {
                usage: hid::KEY_LEFT_CONTROL,
            }) && evs.contains(&InjectedEvent::Key {
                usage: hid::KEY_LEFT_CONTROL,
                down: false,
            })
        }));

        // Flip modifier_layout to `None` on B -> replicates to A!
        let mut opts_b = engine_b.snapshot().options;
        opts_b.modifier_layout = ModifierLayout::None;
        engine_b.set_options(opts_b);
        assert!(wait_until(Duration::from_secs(3), || {
            engine_a.snapshot().options.modifier_layout == ModifierLayout::None
        }));

        // With `None`, Mac Command arrives unchanged as KEY_LEFT_GUI on Windows A.
        mock_a.clear_injected();
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_LEFT_GUI,
            down: true,
        }));
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_LEFT_GUI,
            down: false,
        }));
        assert!(mock_a.wait_for_injected(Duration::from_secs(3), |evs| {
            evs.contains(&InjectedEvent::Key {
                usage: hid::KEY_LEFT_GUI,
                down: true,
            }) && evs.contains(&InjectedEvent::Key {
                usage: hid::KEY_LEFT_GUI,
                down: false,
            })
        }));

        engine_a.shutdown();
        engine_b.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn layout_validation_and_offline_peer_blocks_crossing() {
        let dir_a = temp_config_dir("offline-a");
        let id_a = Uuid::from_u128(31);
        let id_b = Uuid::from_u128(32);

        let (mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_start_opts(id_a, "Solo"),
        )
        .unwrap();

        let _ = engine_a.create_space("SoloSpace", None).unwrap();

        let bad_layout = Layout::new(
            1,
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
                    gx: 1000,
                    gy: 0,
                    w: 1920,
                    h: 1080,
                },
            ],
        );
        assert!(engine_a.set_layout(bad_layout).is_err());

        let valid_with_offline = Layout::new(
            1,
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
                    w: 1920,
                    h: 1080,
                },
            ],
        );
        engine_a.set_layout(valid_with_offline).unwrap();

        let suppressed = mock_a.emit(CapturedEvent::Move {
            x: 1919.0,
            y: 500.0,
            dx: 20.0,
            dy: 0.0,
        });
        assert!(!suppressed);
        assert!(!mock_a.is_grabbed());
        assert_eq!(engine_a.snapshot().active_host, id_a);

        engine_a.leave_space();
        assert!(engine_a.snapshot().space.is_none());
        assert!(engine_a.listen_addr().is_none());

        engine_a.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
    }

    #[test]
    fn set_layout_rejects_stale_version_and_emits_snapshot_changed() {
        let dir_a = temp_config_dir("stale-a");
        let dir_b = temp_config_dir("stale-b");
        let id_a = Uuid::from_u128(71);
        let id_b = Uuid::from_u128(72);

        let (_mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let (_mock_b, backend_b) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);

        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_start_opts(id_a, "HostA"),
        )
        .unwrap();
        let engine_b = Engine::start_with_backend(
            dir_b.clone(),
            backend_b,
            loopback_start_opts(id_b, "HostB"),
        )
        .unwrap();

        let code = engine_a.create_space("ConcSpace", None).unwrap();
        engine_b
            .join_space_at(&code, None, &[engine_a.listen_addr().unwrap()])
            .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            engine_a.snapshot().peers.iter().any(|p| p.id == id_b && p.online)
                && engine_b.snapshot().peers.iter().any(|p| p.id == id_a && p.online)
                && engine_a.snapshot().layout.version == engine_b.snapshot().layout.version
                && engine_a.snapshot().layout.placements.len() == 2
        }));

        let mut stale_draft = engine_a.snapshot().layout;
        let base_ver = stale_draft.version;
        let mut peer_b_layout = engine_b.snapshot().layout;
        for p in &mut peer_b_layout.placements {
            if p.host == id_b {
                p.gx = 0;
                p.gy = 1080;
            }
        }
        engine_b.set_layout(peer_b_layout).unwrap();

        assert!(wait_until(Duration::from_secs(3), || {
            engine_a.snapshot().layout.version > base_ver
        }));

        let mut events_a = engine_a.subscribe();
        for p in &mut stale_draft.placements {
            if p.host == id_b {
                p.gx = -1440;
                p.gy = 0;
            }
        }
        let err = engine_a
            .set_layout(stale_draft)
            .expect_err("stale layout apply must be rejected");
        assert!(err
            .to_string()
            .contains("Layout changed on another computer — review and Apply again"));

        let mut saw_snapshot_changed = false;
        while let Ok(ev) = events_a.try_recv() {
            if matches!(ev, EngineEvent::SnapshotChanged) {
                saw_snapshot_changed = true;
            }
        }
        assert!(saw_snapshot_changed);

        engine_a.shutdown();
        engine_b.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn debounced_config_persistence_and_host_placement_resync() {
        let dir = temp_config_dir("debounce");
        let id_a = Uuid::from_u128(81);

        let (_mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let engine = Engine::start_with_backend(
            dir.clone(),
            backend_a,
            loopback_start_opts(id_a, "DebounceHost"),
        )
        .unwrap();

        for dz in [2, 4, 6, 8, 12] {
            let mut opts = engine.snapshot().options;
            opts.corner_deadzone = dz;
            engine.set_options(opts);
        }

        assert!(wait_until(Duration::from_secs(2), || {
            crate::Config::load_or_create(&dir, None, None)
                .map(|c| c.options.corner_deadzone == 12)
                .unwrap_or(false)
        }));

        let mut opts = engine.snapshot().options;
        opts.corner_deadzone = 16;
        engine.set_options(opts);
        engine.shutdown();

        let persisted = crate::Config::load_or_create(&dir, None, None).unwrap();
        assert_eq!(persisted.options.corner_deadzone, 16);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// End-to-end loopback UDP Motion latency & jitter benchmark across two full `Engine`s
    /// (capture sink -> FocusSession -> UDP coalescer -> seam-udp-tx -> ChaCha20Poly1305 ->
    /// loopback UDP -> seam-udp-rx -> ChaCha20Poly1305 -> flume -> seam-inject -> MockInject).
    #[test]
    fn engine_udp_motion_loopback_latency_and_jitter_measurement() {
        let dir_a = temp_config_dir("bench-eng-a");
        let dir_b = temp_config_dir("bench-eng-b");
        let id_a = Uuid::from_u128(301);
        let id_b = Uuid::from_u128(302);

        let (mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let (mock_b, backend_b) = MockPlatform::with_os(Os::Windows, vec![display(2, 1920, 1080)]);

        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_start_opts(id_a, "BenchFocusA"),
        )
        .unwrap();
        let engine_b = Engine::start_with_backend(
            dir_b.clone(),
            backend_b,
            loopback_start_opts(id_b, "BenchForwarderB"),
        )
        .unwrap();

        let code = engine_a.create_space("BenchSpace", None).unwrap();
        engine_b
            .join_space_at(&code, None, &[engine_a.listen_addr().unwrap()])
            .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            engine_a.snapshot().active_host == id_a
                && engine_b.snapshot().active_host == id_a
                && mock_b.is_grabbed()
                && engine_a
                    .diagnostics()
                    .peers
                    .iter()
                    .any(|p| p.host_id == id_b && p.udp_active)
        }));

        mock_a.set_cursor_pos(1, 100.0, 500.0);
        mock_a.clear_injected();

        // Warm up with 20 moves.
        for _ in 0..20 {
            assert!(mock_b.emit(CapturedEvent::Move {
                x: 0.0,
                y: 0.0,
                dx: 1.0,
                dy: 0.0,
            }));
            assert!(mock_a.wait_for_injected(Duration::from_secs(1), |e| !e.is_empty()));
            mock_a.clear_injected();
        }

        // Measure 250 sequential end-to-end one-way UDP Motion injections (capture -> inject)
        // plus sustained 250 Hz stream jitter on the receiver!
        let _timer_guard = seam_net::priority::ScopedTimerResolution::acquire_1ms();
        const N: usize = 250;
        let mut e2e_us = Vec::with_capacity(N);
        let interval = Duration::from_millis(4);
        let mut next_tick = Instant::now();

        for i in 0..N {
            let now = Instant::now();
            if now < next_tick {
                std::thread::sleep(next_tick - now);
            }
            next_tick += interval;

            mock_a.clear_injected();
            let t0 = Instant::now();
            let dx = if i % 2 == 0 { 2.0 } else { -2.0 };
            assert!(mock_b.emit(CapturedEvent::Move {
                x: 0.0,
                y: 0.0,
                dx,
                dy: 0.0,
            }));
            assert!(mock_a.wait_for_injected(Duration::from_secs(1), |e| !e.is_empty()));
            e2e_us.push(t0.elapsed().as_micros() as u64);
        }

        let e2e = seam_net::LatencySummary::from_samples(&e2e_us);
        let diag_a = engine_a.diagnostics();
        let peer_b = diag_a
            .peers
            .iter()
            .find(|p| p.host_id == id_b)
            .expect("peer B diagnostics");

        println!(
            "seam-daemon end-to-end UDP Motion loopback (N={N}, 250Hz): \
             e2e_one_way p50={:.1}µs p99={:.1}µs max={:.1}µs | \
             rx_jitter p50={:.1}µs p99={:.1}µs max={:.1}µs | \
             gaps>8ms={} gaps>16ms={} | \
             inject_time p50={:.1}µs p99={:.1}µs max={:.1}µs | udp_active={}",
            e2e.p50_us,
            e2e.p99_us,
            e2e.max_us,
            peer_b.motion.jitter.p50_us,
            peer_b.motion.jitter.p99_us,
            peer_b.motion.jitter.max_us,
            peer_b.motion.gaps_over_8ms,
            peer_b.motion.gaps_over_16ms,
            diag_a.inject_latency.p50_us,
            diag_a.inject_latency.p99_us,
            diag_a.inject_latency.max_us,
            peer_b.udp_active
        );

        assert!(peer_b.udp_active);
        let max_p50_us = if cfg!(debug_assertions) { 5000.0 } else { 2000.0 };
        assert!(
            e2e.p50_us < max_p50_us,
            "expected end-to-end UDP Motion p50 < {max_p50_us} µs, got {:.1} µs",
            e2e.p50_us
        );

        // Also exercise Engine::bench_peer (the active UDP RTT/jitter bench used by `seam-cli bench`).
        let bench = engine_b
            .bench_peer(id_a, Duration::from_millis(600), Duration::from_millis(4))
            .unwrap();
        println!(
            "seam-daemon Engine::bench_peer loopback (250Hz, 0.6s): \
             transport={} sent={} recv={} loss={:.2}% rtt_p50={:.1}µs rtt_p99={:.1}µs rtt_max={:.1}µs \
             jitter_p50={:.1}µs jitter_p99={:.1}µs gaps>8ms={} gaps>16ms={}",
            bench.transport,
            bench.sent,
            bench.received,
            bench.loss_pct,
            bench.rtt.p50_us,
            bench.rtt.p99_us,
            bench.rtt.max_us,
            bench.inter_arrival_jitter.p50_us,
            bench.inter_arrival_jitter.p99_us,
            bench.gaps_over_8ms,
            bench.gaps_over_16ms
        );
        assert_eq!(bench.transport, "udp");
        assert!(
            bench.sent >= 40,
            "expected at least 40 UDP bench probes sent in 600ms, got {}",
            bench.sent
        );
        assert!(
            bench.received * 100 >= bench.sent * 95,
            "expected >=95% UDP bench delivery rate, got {}/{} ({:.2}% loss)",
            bench.received,
            bench.sent,
            bench.loss_pct
        );
        assert!(
            bench.rtt.p50_us < max_p50_us,
            "expected UDP bench RTT p50 < {max_p50_us} µs, got {:.1} µs",
            bench.rtt.p50_us
        );

        engine_a.shutdown();
        engine_b.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn malicious_member_cannot_poison_epochs_layouts_options_or_inject_unauthorized_input() {
        let dir_a = temp_config_dir("sec-victim");
        let dir_m = temp_config_dir("sec-malicious");
        let id_a = Uuid::from_u128(901);
        let id_m = Uuid::from_u128(902);
        let non_member_id = Uuid::from_u128(9999);

        let (mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_start_opts(id_a, "VictimPC"),
        )
        .unwrap();

        let code = engine_a.create_space("HardenedSpace", Some("pw123".into())).unwrap();
        let addr_a = engine_a.listen_addr().unwrap();

        // Legitimately join as an authenticated malicious member using raw NetNode so we can craft
        // arbitrary protocol messages directly over the Noise link.
        let id_m_crypto = crate::NodeIdentity::load_or_create(&dir_m).unwrap();
        let secret = seam_net::SpaceSecret::from_code_and_password(&code, Some("pw123")).unwrap();
        let host_m = seam_proto::HostInfo {
            id: id_m,
            name: "MaliciousMember".into(),
            os: Os::MacOs,
            displays: vec![display(2, 1440, 900)],
        };

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();

        let (node_m, mut rx_m) = rt.block_on(async {
            let accepted = seam_net::join_space_discover_and_dial(
                host_m.clone(),
                &id_m_crypto,
                &secret,
                &[addr_a],
                false,
                Duration::from_secs(5),
            )
            .await
            .unwrap();
            let membership = seam_net::SpaceMembership {
                space_state: accepted.space_state.clone(),
                member_psk: accepted.member_psk,
                join_psk: None,
                join_code_tag_hex: None,
                is_owner: false,
            };
            let cfg = seam_net::NetConfig {
                host: host_m.clone(),
                identity: id_m_crypto.clone(),
                membership,
                port: 0,
                bind_addr: Some("127.0.0.1:0".parse().unwrap()),
                enable_mdns: false,
                ping_interval: Duration::from_millis(100),
                peer_timeout: Duration::from_millis(500),
                udp_keepalive_interval: DEFAULT_UDP_KEEPALIVE_INTERVAL,
                udp_fallback_timeout: DEFAULT_UDP_FALLBACK_TIMEOUT,
                udp_fault: UdpFaultConfig::default(),
                ip_backoff: seam_net::IpBackoffConfig::default(),
            };
            let (node, rx) = seam_net::NetNode::start(cfg).await.unwrap();
            let _ = node.connect_manual_wait(addr_a).await.unwrap();
            (node, rx)
        });

        assert!(wait_until(Duration::from_secs(5), || {
            engine_a
                .snapshot()
                .peers
                .iter()
                .any(|p| p.id == id_m && p.online)
        }));
        let layout_v_before = engine_a.snapshot().layout.version;
        mock_a.clear_injected();

        // 1. Poisoning attempts: u64::MAX Focus, FocusGrant with NaN, FocusTake while combine_devices=true,
        //    Layout with u64::MAX version, Layout with non-member host, SpaceOptions with u64::MAX,
        //    stale-epoch Key, unsolicited KeyRepeat, NaN Scroll.
        node_m.send(
            id_a,
            seam_proto::Message::Focus {
                driver: id_m,
                host: id_m,
                epoch: u64::MAX,
            },
        );
        node_m.send(
            id_a,
            seam_proto::Message::FocusGrant {
                driver: id_m,
                epoch: u64::MAX,
                to: id_a,
                display_id: 1,
                x: f32::NAN,
                y: 0.0,
            },
        );
        node_m.send(
            id_a,
            seam_proto::Message::FocusTake {
                epoch: 1,
                requester: id_m,
                display_id: 2,
                x: 100.0,
                y: 100.0,
            },
        );
        node_m.send(
            id_a,
            seam_proto::Message::Layout(Layout::new(
                u64::MAX,
                id_m,
                vec![Placement {
                    host: id_a,
                    display_id: 1,
                    gx: 0,
                    gy: 0,
                    w: 1920,
                    h: 1080,
                }],
            )),
        );
        node_m.send(
            id_a,
            seam_proto::Message::Layout(Layout::new(
                layout_v_before + 10,
                id_m,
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
                        host: non_member_id,
                        display_id: 99,
                        gx: 1920,
                        gy: 0,
                        w: 1920,
                        h: 1080,
                    },
                ],
            )),
        );
        node_m.send(
            id_a,
            seam_proto::Message::SpaceOptions(seam_proto::SpaceOptions::new(
                u64::MAX,
                id_m,
                false,
                ModifierLayout::None,
            )),
        );
        // Wrong epoch (999 != 1) KeyDown, unsolicited KeyRepeat, and NaN Scroll must be dropped.
        node_m.send(
            id_a,
            seam_proto::Message::Key {
                epoch: 999,
                motion_seq: 0,
                cum_dx: 0.0,
                cum_dy: 0.0,
                usage: hid::KEY_A,
                down: true,
                hops: 0,
            },
        );
        node_m.send(
            id_a,
            seam_proto::Message::KeyRepeat {
                epoch: 1,
                motion_seq: 0,
                cum_dx: 0.0,
                cum_dy: 0.0,
                usage: hid::KEY_A,
                hops: 0,
            },
        );
        node_m.send(
            id_a,
            seam_proto::Message::Scroll {
                epoch: 1,
                motion_seq: 0,
                cum_dx: 0.0,
                cum_dy: 0.0,
                ev: ScrollEvent {
                    dx: f32::NAN,
                    dy: 10.0,
                    precise: false,
                    device: PointerDevice::Mouse,
                    phase: ScrollPhase::None,
                    momentum: MomentumPhase::None,
                },
                hops: 0,
            },
        );

        std::thread::sleep(Duration::from_millis(200));
        let snap = engine_a.snapshot();
        assert_eq!(snap.active_host, id_a, "focus must remain on VictimPC");
        assert!(!mock_a.is_grabbed(), "VictimPC must not be grabbed");
        assert_eq!(snap.layout.version, layout_v_before);
        assert!(snap.options.combine_devices, "u64::MAX SpaceOptions must be ignored");
        assert!(
            mock_a.injected().is_empty(),
            "unauthorized/malformed inputs must not inject; got {:?}",
            mock_a.injected()
        );

        // 2. Disable combine_devices on VictimPC -> even current-epoch KeyDown / Motion / Button
        //    from MaliciousMember must be rejected!
        let mut opts = engine_a.snapshot().options;
        opts.combine_devices = false;
        engine_a.set_options(opts);
        std::thread::sleep(Duration::from_millis(50));

        node_m.send(
            id_a,
            seam_proto::Message::Key {
                epoch: 1,
                motion_seq: 0,
                cum_dx: 0.0,
                cum_dy: 0.0,
                usage: hid::KEY_B,
                down: true,
                hops: 0,
            },
        );
        node_m.send(
            id_a,
            seam_proto::Message::Motion(seam_proto::Motion {
                epoch: 1,
                seq: 1,
                cum_dx: 50.0,
                cum_dy: 50.0,
            }),
        );
        node_m.send(
            id_a,
            seam_proto::Message::MouseButton {
                epoch: 1,
                motion_seq: 0,
                cum_dx: 0.0,
                cum_dy: 0.0,
                button: Button::Left,
                down: true,
                hops: 0,
            },
        );

        std::thread::sleep(Duration::from_millis(200));
        assert!(
            mock_a.injected().is_empty(),
            "remote injection must be blocked when combine_devices=false; got {:?}",
            mock_a.injected()
        );

        // Drain rx_m to keep clippy/runtime tidy and shut down cleanly.
        while rx_m.try_recv().is_ok() {}
        node_m.shutdown();
        engine_a.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_m);
    }

    /// Regression test for macOS missing-permission cursor freeze:
    /// - When `capture.start()` fails, the engine MUST NEVER call `set_grab(true)`, even when a
    ///   remote peer holds focus.
    /// - While `accessibility == false`, the peer blocks the edge and keeps its pointer.
    /// - When `accessibility == true` (only Input Monitoring missing), the host CAN still receive
    ///   injected input as focus host and return focus on outer edge exit without ever grabbing.
    #[test]
    fn capture_start_failure_never_grabs_even_when_peer_holds_focus() {
        let dir_a = temp_config_dir("capfail-a");
        let dir_b = temp_config_dir("capfail-b");
        let id_a = Uuid::from_u128(1101);
        let id_b = Uuid::from_u128(1102);

        let (mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let (mock_b, backend_b) = MockPlatform::with_permissions_and_capture(
            Os::MacOs,
            vec![display(2, 1440, 900)],
            None,
            seam_platform::PermissionStatus {
                accessibility: false,
                input_monitoring: false,
                elevated: false,
                note: None,
            },
            true,
        );

        let mut opts_b = loopback_start_opts(id_b, "MacNoPerms");
        opts_b.permission_poll_interval = Duration::from_millis(60);

        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_start_opts(id_a, "WinOwner"),
        )
        .unwrap();
        let engine_b = Engine::start_with_backend(dir_b.clone(), backend_b, opts_b).unwrap();

        let snap_b0 = engine_b.snapshot();
        assert!(!snap_b0.permissions.capture_active);
        assert!(!snap_b0.permissions.needs_restart);
        assert!(!snap_b0.permissions.accessibility);
        assert!(!snap_b0.permissions.input_monitoring);

        let code = engine_a.create_space("DeskNoPerm", None).unwrap();
        engine_b
            .join_space_at(&code, None, &[engine_a.listen_addr().unwrap()])
            .unwrap();

        // Wait for connection and focus replication: A holds focus (epoch 1), B knows A has focus,
        // yet B MUST NEVER call `set_grab(true)`!
        assert!(wait_until(Duration::from_secs(5), || {
            let sa = engine_a.snapshot();
            let sb = engine_b.snapshot();
            sa.peers.iter().any(|p| p.id == id_b && p.online)
                && sb.peers.iter().any(|p| p.id == id_a && p.online)
                && sb.active_host == id_a
        }));
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(
            mock_b.grab_true_calls(),
            0,
            "engine must NEVER call set_grab(true) while capture is inactive"
        );
        assert!(!mock_b.is_grabbed());

        // Set layout: A left of B.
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

        // A known unavailable destination behaves like an offline edge.
        mock_b.clear_injected();
        assert!(!mock_a.emit(CapturedEvent::Move {
            x: 1919.0, y: 400.0, dx: 10.0, dy: 0.0,
        }));
        assert!(
            mock_a.wait_for_grab(false, Duration::from_secs(3)),
            "A should keep its pointer while B lacks Accessibility"
        );
        assert!(
            mock_b.injected().is_empty(),
            "B must not inject when Accessibility is false; got {:?}",
            mock_b.injected()
        );
        assert_eq!(mock_b.grab_true_calls(), 0);

        // 2. Grant Accessibility ONLY on B (Input Monitoring still missing -> capture still inactive).
        //    B can now receive injected input from A, AND when A drives B back across B's left edge
        //    onto A, B returns focus to A WITHOUT ever calling set_grab(true)!
        mock_b.set_permissions(true, false);
        assert!(wait_until(Duration::from_secs(2), || {
            let p = engine_b.snapshot().permissions;
            p.accessibility && !p.input_monitoring && !p.capture_active
        }));
        assert!(wait_until(Duration::from_secs(3), || engine_a.snapshot().peers.iter().any(|p| p.id == id_b && p.input_status == seam_proto::InputAvailability::Available)));

        assert!(mock_a.emit(CapturedEvent::Move {
            x: 1919.0,
            y: 400.0,
            dx: 10.0,
            dy: 0.0,
        }));
        assert!(mock_b.wait_for_injected(Duration::from_secs(3), |evs| {
            evs.contains(&InjectedEvent::MoveAbs {
                display_id: 2,
                x: 0.0,
                y: 400.0,
            })
        }));
        assert!(mock_a.emit(CapturedEvent::Move {
            x: 960.0,
            y: 540.0,
            dx: 50.0,
            dy: 0.0,
        }));
        assert!(mock_b.wait_for_injected(Duration::from_secs(3), |evs| {
            evs.contains(&InjectedEvent::MoveRel { dx: 50.0, dy: 0.0 })
        }));

        // Push back left across B's outer edge -> returns focus to A, still zero grabs on B!
        assert!(mock_a.emit(CapturedEvent::Move {
            x: 960.0,
            y: 540.0,
            dx: -100.0,
            dy: 0.0,
        }));
        assert!(mock_a.wait_for_grab(false, Duration::from_secs(3)));
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(
            mock_b.grab_true_calls(),
            0,
            "B must still never call set_grab(true) while capture is inactive"
        );

        engine_a.shutdown();
        engine_b.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    /// Auto-recovery test:
    /// - Starts with missing permissions & failing capture.
    /// - Polls permissions live, emits SnapshotChanged, sets `needs_restart = true` when preflight
    ///   flips to granted yet tap creation still fails, and auto-recovers (`capture_active = true`,
    ///   `needs_restart = false`) once `capture.start()` succeeds.
    #[test]
    fn auto_recovers_capture_when_permissions_granted_and_sets_needs_restart_when_tap_still_fails() {
        let dir = temp_config_dir("perm-recover");
        let id = Uuid::from_u128(1201);
        let (mock, backend) = MockPlatform::with_permissions_and_capture(
            Os::MacOs,
            vec![display(1, 1440, 900)],
            None,
            seam_platform::PermissionStatus {
                accessibility: false,
                input_monitoring: false,
                elevated: false,
                note: None,
            },
            true,
        );

        let mut opts = loopback_start_opts(id, "MacRecover");
        opts.permission_poll_interval = Duration::from_millis(40);
        let engine = Engine::start_with_backend(dir.clone(), backend, opts).unwrap();
        let mut rx = engine.subscribe();

        let s0 = engine.snapshot();
        assert!(!s0.permissions.capture_active);
        assert!(!s0.permissions.needs_restart);
        assert_eq!(mock.capture_start_attempts(), 1);

        // Preflight flips to granted, but tap creation STILL fails (TCC needs process restart).
        mock.set_permissions(true, true);
        assert!(
            wait_until(Duration::from_secs(2), || {
                let p = engine.snapshot().permissions;
                p.accessibility && p.input_monitoring && !p.capture_active && p.needs_restart
            }),
            "expected needs_restart=true when preflight says granted but capture still fails; got {:?}",
            engine.snapshot().permissions
        );
        assert!(
            mock.capture_start_attempts() >= 2,
            "expected capture.start() retry after permissions flipped"
        );
        let mut saw_snapshot_changed = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, EngineEvent::SnapshotChanged) {
                saw_snapshot_changed = true;
            }
        }
        assert!(
            saw_snapshot_changed,
            "expected SnapshotChanged when permissions/needs_restart updated"
        );

        // Now capture.start() succeeds -> auto-recovers cleanly!
        mock.set_fail_capture_start(false);
        assert!(
            wait_until(Duration::from_secs(2), || {
                let p = engine.snapshot().permissions;
                p.capture_active && !p.needs_restart
            }),
            "expected capture auto-recovery; got {:?}",
            engine.snapshot().permissions
        );
        assert!(mock.is_started());

        engine.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Regression test for the v0.2.1 spontaneous jump-back bug (82a429f) and objective safety net:
    /// - A grabbed host whose Seam window IS focused with zero local captured events MUST remain
    ///   grabbed and MUST NOT steal focus back (even when idle for extended periods).
    /// - When platform capture objectively stops/degrades (`!capture.is_active()`), the objective
    ///   safety net MUST force ungrab and call `heal_cursor`.
    #[test]
    fn focused_grabbed_window_stays_grabbed_while_idle_and_ungrabs_only_on_objective_capture_loss() {
        let dir_a = temp_config_dir("safety-a");
        let dir_b = temp_config_dir("safety-b");
        let id_a = Uuid::from_u128(1301);
        let id_b = Uuid::from_u128(1302);

        let (_mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let (mock_b, backend_b) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);

        let mut opts_b = loopback_start_opts(id_b, "MacSafety");
        opts_b.permission_poll_interval = Duration::from_millis(40);

        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_start_opts(id_a, "WinSafety"),
        )
        .unwrap();
        let engine_b = Engine::start_with_backend(dir_b.clone(), backend_b, opts_b).unwrap();

        let code = engine_a.create_space("SafetySpace", None).unwrap();
        engine_b
            .join_space_at(&code, None, &[engine_a.listen_addr().unwrap()])
            .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            engine_b.snapshot().active_host == id_a && mock_b.is_grabbed()
        }));

        // Even when Seam's own window is focused AND zero captured events arrive on B, B MUST
        // stay grabbed and MUST NOT yank focus away from A!
        engine_b.set_app_window_focused(true);
        let heals_before = mock_b.heal_cursor_calls();
        std::thread::sleep(Duration::from_millis(350));
        assert!(
            mock_b.is_grabbed(),
            "grabbed host with focused Seam window and idle cursor must NOT spuriously ungrab"
        );
        assert_eq!(engine_a.snapshot().active_host, id_a);
        assert_eq!(engine_b.snapshot().active_host, id_a);
        assert_eq!(mock_b.heal_cursor_calls(), heals_before);

        // Objective failure: platform capture stops reporting active (`!capture.is_active()`).
        // Now the objective safety net MUST ungrab and call `heal_cursor`!
        mock_b.set_fail_capture_start(true);
        mock_b.set_capture_active_simulated(false);
        assert!(
            wait_until(Duration::from_secs(2), || {
                !mock_b.is_grabbed()
                    && !engine_b.snapshot().permissions.capture_active
                    && mock_b.heal_cursor_calls() > heals_before
            }),
            "expected objective capture loss to force ungrab and call heal_cursor"
        );

        engine_a.shutdown();
        engine_b.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    /// Regression test for edge-seam ping-pong suppression across two engines:
    /// - Crossing A -> B lands at B's left edge `(0, 400)`.
    /// - An immediate reverse wobble `dx = -2.0` right after landing MUST NOT bounce focus back to A!
    /// - Moving inward (`dx = +20.0`) clears the cooldown so moving back left (`dx = -40.0`)
    ///   immediately returns focus to A.
    #[test]
    fn two_engines_edge_crossing_cooldown_prevents_immediate_bounce_back() {
        let dir_a = temp_config_dir("bounce-a");
        let dir_b = temp_config_dir("bounce-b");
        let id_a = Uuid::from_u128(1401);
        let id_b = Uuid::from_u128(1402);

        let (mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let (mock_b, backend_b) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);

        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_start_opts(id_a, "WinBounce"),
        )
        .unwrap();
        let engine_b = Engine::start_with_backend(
            dir_b.clone(),
            backend_b,
            loopback_start_opts(id_b, "MacBounce"),
        )
        .unwrap();

        let code = engine_a.create_space("BounceSpace", None).unwrap();
        engine_b
            .join_space_at(&code, None, &[engine_a.listen_addr().unwrap()])
            .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            engine_a.snapshot().active_host == id_a
                && engine_b.snapshot().active_host == id_a
                && !mock_a.is_grabbed()
                && mock_b.is_grabbed()
        }));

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

        // Cross A -> B at y = 400.
        assert!(mock_a.emit(CapturedEvent::Move {
            x: 1919.0,
            y: 400.0,
            dx: 5.0,
            dy: 0.0,
        }));
        assert!(mock_b.wait_for_grab(false, Duration::from_secs(3)));
        assert!(mock_b.wait_for_injected(Duration::from_secs(3), |evs| {
            evs.contains(&InjectedEvent::MoveAbs {
                display_id: 2,
                x: 0.0,
                y: 400.0,
            })
        }));

        // Immediate reverse wobble (-3.0 px) right on B's left edge must NOT bounce focus back to A!
        mock_b.clear_injected();
        assert!(mock_a.emit(CapturedEvent::Move {
            x: 960.0,
            y: 540.0,
            dx: -3.0,
            dy: 0.0,
        }));
        assert!(mock_b.wait_for_injected(Duration::from_secs(2), |evs| {
            evs.contains(&InjectedEvent::MoveRel { dx: -3.0, dy: 0.0 })
        }));
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(
            engine_b.snapshot().active_host,
            id_b,
            "immediate reverse wobble on seam must not ping-pong focus back to A"
        );
        assert!(!mock_b.is_grabbed());
        assert!(mock_a.is_grabbed());

        // Move inward 20 px on B -> clears cooldown -> deliberate push back left (-40 px) crosses
        // cleanly back to A!
        assert!(mock_a.emit(CapturedEvent::Move {
            x: 960.0,
            y: 540.0,
            dx: 20.0,
            dy: 0.0,
        }));
        assert!(mock_b.wait_for_injected(Duration::from_secs(2), |evs| {
            evs.contains(&InjectedEvent::MoveRel { dx: 20.0, dy: 0.0 })
        }));
        assert!(mock_a.emit(CapturedEvent::Move {
            x: 960.0,
            y: 540.0,
            dx: -40.0,
            dy: 0.0,
        }));
        assert!(mock_b.wait_for_grab(true, Duration::from_secs(3)));
        assert!(mock_a.wait_for_grab(false, Duration::from_secs(3)));
        assert_eq!(engine_a.snapshot().active_host, id_a);
        assert_eq!(engine_b.snapshot().active_host, id_a);

        engine_a.shutdown();
        engine_b.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn three_hosts_keep_focus_when_a_destination_lacks_accessibility() {
        let dir_a = temp_config_dir("ax-bounce-a");
        let dir_b = temp_config_dir("ax-bounce-b");
        let dir_c = temp_config_dir("ax-bounce-c");
        let id_a = Uuid::from_u128(10101);
        let id_b = Uuid::from_u128(10102);
        let id_c = Uuid::from_u128(10103);

        let (mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let (mock_b, backend_b) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1920, 1080)]);
        let (mock_c, backend_c) = MockPlatform::with_os(Os::Windows, vec![display(3, 1920, 1080)]);
        // B lacks Accessibility (cannot inject) and capture fails to start.
        mock_b.set_permissions(false, false);
        mock_b.set_fail_capture_start(true);

        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_start_opts(id_a, "WinA"),
        )
        .unwrap();
        let engine_b = Engine::start_with_backend(
            dir_b.clone(),
            backend_b,
            loopback_start_opts(id_b, "MacBNoAx"),
        )
        .unwrap();
        let engine_c = Engine::start_with_backend(
            dir_c.clone(),
            backend_c,
            loopback_start_opts(id_c, "WinC"),
        )
        .unwrap();

        let code = engine_a.create_space("AxBounce3", None).unwrap();
        let addr_a = engine_a.listen_addr().unwrap();
        engine_b.join_space_at(&code, None, &[addr_a]).unwrap();
        engine_c.join_space_at(&code, None, &[addr_a]).unwrap();
        engine_b
            .connect_manual(&engine_c.listen_addr().unwrap().to_string())
            .unwrap();

        assert!(wait_until(Duration::from_secs(6), || {
            engine_a.snapshot().peers.iter().filter(|p| p.online).count() == 2
                && engine_b.snapshot().peers.iter().filter(|p| p.online).count() == 2
                && engine_c.snapshot().peers.iter().filter(|p| p.online).count() == 2
        }));

        // Place A (0..1920) | B (1920..3840) | C (3840..5760).
        let layout = Layout {
            version: engine_a.snapshot().layout.version + 1,
            updated_by: id_a,
            host_locks: Default::default(),
            placements: vec![
                seam_proto::Placement {
                    host: id_a,
                    display_id: 1,
                    gx: 0,
                    gy: 0,
                    w: 1920,
                    h: 1080,
                },
                seam_proto::Placement {
                    host: id_b,
                    display_id: 2,
                    gx: 1920,
                    gy: 0,
                    w: 1920,
                    h: 1080,
                },
                seam_proto::Placement {
                    host: id_c,
                    display_id: 3,
                    gx: 3840,
                    gy: 0,
                    w: 1920,
                    h: 1080,
                },
            ],
        };
        engine_a.set_layout(layout).unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            engine_b.snapshot().layout.placements.len() == 3
                && engine_c.snapshot().layout.placements.len() == 3
        }));

        // All three peers know the edge is blocked before an attempted crossing.
        assert!(wait_until(Duration::from_secs(3), || engine_a.snapshot().peers.iter().any(|p| p.id == id_b && p.input_status == seam_proto::InputAvailability::Unavailable)));
        assert!(!mock_a.emit(CapturedEvent::Move {
            x: 1919.0, y: 500.0, dx: 10.0, dy: 0.0,
        }));

        assert!(
            wait_until(Duration::from_secs(4), || {
                engine_a.snapshot().active_host == id_a
                    && engine_b.snapshot().active_host == id_a
                    && engine_c.snapshot().active_host == id_a
                    && !mock_a.is_grabbed()
                    && !mock_b.is_grabbed()
                    && mock_c.is_grabbed()
            }),
            "all 3 hosts must keep focus on A while B lacks Accessibility: A={:?} B={:?} C={:?}",
            engine_a.snapshot().active_host,
            engine_b.snapshot().active_host,
            engine_c.snapshot().active_host,
        );

        // Verify C can still forward input to A (proving C is not stuck pointing at B!).
        mock_a.clear_injected();
        assert!(mock_c.emit(CapturedEvent::Key {
            usage: hid::KEY_A,
            down: true,
        }));
        assert!(mock_a.wait_for_injected(Duration::from_secs(2), |evs| {
            evs.contains(&InjectedEvent::Key {
                usage: hid::KEY_A,
                down: true,
            })
        }));

        assert!(mock_c.emit(CapturedEvent::Key { usage: hid::KEY_A, down: false }));
        let mut options = engine_a.snapshot().options;
        options.combine_devices = false;
        engine_a.set_options(options);
        let mut layout = engine_a.snapshot().layout;
        for p in &mut layout.placements {
            if p.host == id_b { p.gx = 3840; }
            if p.host == id_c { p.gx = 1920; }
        }
        engine_a.set_layout(layout).unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            !engine_c.snapshot().options.combine_devices &&
                engine_c.snapshot().layout.placements.iter().any(|p| p.host == id_b && p.gx == 3840)
        }));
        // A drives onto C, then through C toward B. B denies capture and returns focus to C.
        assert!(mock_a.emit(CapturedEvent::Move { x:1919.0, y:500.0, dx:10.0, dy:0.0 }));
        assert!(wait_until(Duration::from_secs(3), || engine_c.snapshot().active_host == id_c));
        mock_c.clear_injected();
        assert!(mock_a.emit(CapturedEvent::Move { x:960.0, y:540.0, dx:2000.0, dy:0.0 }));
        assert!(mock_c.wait_for_injected(Duration::from_secs(2), |events| events.iter().any(|ev| matches!(ev, InjectedEvent::MoveRel { .. }))));
        assert_eq!(engine_a.snapshot().active_host, id_c);
        assert_eq!(engine_c.snapshot().active_host, id_c);
        mock_c.clear_injected();
        assert!(mock_a.emit(CapturedEvent::Key { usage:hid::KEY_K, down:true }));
        assert!(mock_c.wait_for_injected(Duration::from_secs(2), |evs| {
            evs.contains(&InjectedEvent::Key { usage:hid::KEY_K, down:true })
        }));

        engine_a.shutdown();
        engine_b.shutdown();
        engine_c.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        let _ = std::fs::remove_dir_all(&dir_c);
    }

    #[test]
    fn engine_forwards_synthetic_input_when_combined_and_blocks_focus_take_when_separate() {
        let dir_a = temp_config_dir("syn-eng-a");
        let dir_b = temp_config_dir("syn-eng-b");
        let id_a = Uuid::from_u128(10201);
        let id_b = Uuid::from_u128(10202);

        let (mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let (mock_b, backend_b) = MockPlatform::with_os(Os::Windows, vec![display(2, 1920, 1080)]);

        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_start_opts(id_a, "SynFocusA"),
        )
        .unwrap();
        let engine_b = Engine::start_with_backend(
            dir_b.clone(),
            backend_b,
            loopback_start_opts(id_b, "SynGrabbedB"),
        )
        .unwrap();

        let code = engine_a.create_space("SynSpace", None).unwrap();
        engine_b
            .join_space_at(&code, None, &[engine_a.listen_addr().unwrap()])
            .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            engine_b.snapshot().active_host == id_a && mock_b.is_grabbed()
        }));

        // 1. combine_devices == true: synthetic key/move on B forwards to A!
        mock_a.clear_injected();
        assert!(mock_b.emit(CapturedEvent::Synthetic(
            seam_platform::SyntheticInput::Key {
                usage: hid::KEY_K,
                down: true,
            }
        )));
        assert!(mock_b.emit(CapturedEvent::Synthetic(
            seam_platform::SyntheticInput::Key {
                usage: hid::KEY_K,
                down: false,
            }
        )));
        assert!(mock_a.wait_for_injected(Duration::from_secs(2), |evs| {
            evs.contains(&InjectedEvent::Key {
                usage: hid::KEY_K,
                down: true,
            }) && evs.contains(&InjectedEvent::Key {
                usage: hid::KEY_K,
                down: false,
            })
        }));

        // 2. Switch combine_devices = false: synthetic move/click/key on B must NOT steal focus!
        let mut opts = engine_a.snapshot().options;
        opts.combine_devices = false;
        engine_a.set_options(opts);
        assert!(wait_until(Duration::from_secs(3), || {
            !engine_b.snapshot().options.combine_devices
        }));

        assert!(mock_b.emit(CapturedEvent::Synthetic(
            seam_platform::SyntheticInput::Move { dx: 50.0, dy: 0.0 }
        )));
        assert!(mock_b.emit(CapturedEvent::Synthetic(
            seam_platform::SyntheticInput::Key {
                usage: hid::KEY_J,
                down: true,
            }
        )));
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(
            engine_b.snapshot().active_host,
            id_a,
            "foreign synthetic input must never trigger FocusTake when combine_devices == false"
        );
        assert!(mock_b.is_grabbed());

        engine_a.shutdown();
        engine_b.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    /// Regression test for v0.3 §1 full device combination:
    /// - All devices of A (Win) used on B (Mac) -> mouse, keyboard, scroll, buttons arrive at B
    ///   and are suppressed locally on A (both combine_devices=on and combine_devices=off).
    /// - Mirror case: all devices of B (Mac) used on A (Win) -> trackpad, keyboard, scroll arrive
    ///   at A and are suppressed locally on B (both combine_devices=on and combine_devices=off).
    /// - Mixed combos (A mouse + B keyboard on B; B trackpad + A keyboard on A).
    /// - 3 hosts (A | B | C): held key during focus change is released immediately on old target
    ///   exactly once and never delivered to the new target; emergency hotkey works from any host.
    #[test]
    fn full_device_combination_both_directions_mixed_three_hosts_and_held_key_release() {
        let dir_a = temp_config_dir("fullcomb-a");
        let dir_b = temp_config_dir("fullcomb-b");
        let dir_c = temp_config_dir("fullcomb-c");

        let id_a = Uuid::from_u128(20101);
        let id_b = Uuid::from_u128(20102);
        let id_c = Uuid::from_u128(20103);

        let (mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let (mock_b, backend_b) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);
        let (mock_c, backend_c) = MockPlatform::with_os(Os::Windows, vec![display(3, 1920, 1080)]);

        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_start_opts(id_a, "WinHostA"),
        )
        .unwrap();
        let engine_b = Engine::start_with_backend(
            dir_b.clone(),
            backend_b,
            loopback_start_opts(id_b, "MacHostB"),
        )
        .unwrap();
        let engine_c = Engine::start_with_backend(
            dir_c.clone(),
            backend_c,
            loopback_start_opts(id_c, "WinHostC"),
        )
        .unwrap();

        let code = engine_a.create_space("FullComb", None).unwrap();
        let addr_a = engine_a.listen_addr().unwrap();
        engine_b.join_space_at(&code, None, &[addr_a]).unwrap();
        engine_c.join_space_at(&code, None, &[addr_a]).unwrap();
        engine_b
            .connect_manual(&engine_c.listen_addr().unwrap().to_string())
            .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            engine_a
                .snapshot()
                .peers
                .iter()
                .filter(|p| p.online)
                .count()
                == 2
                && engine_b
                    .snapshot()
                    .peers
                    .iter()
                    .filter(|p| p.online)
                    .count()
                    == 2
                && engine_c
                    .snapshot()
                    .peers
                    .iter()
                    .filter(|p| p.online)
                    .count()
                    == 2
                && engine_a.snapshot().active_host == id_a
                && !mock_a.is_grabbed()
                && mock_b.is_grabbed()
                && mock_c.is_grabbed()
        }));

        // Layout: A [0..1920] | B [1920..3360] | C [3360..5280].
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
                    Placement {
                        host: id_c,
                        display_id: 3,
                        gx: 3360,
                        gy: 0,
                        w: 1920,
                        h: 1080,
                    },
                ],
            ))
            .unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            engine_b.snapshot().layout.version >= 11 && engine_c.snapshot().layout.version >= 11
        }));

        let timeout = Duration::from_secs(3);
        let set_combined = |combined| {
            let mut opts = engine_b.snapshot().options;
            opts.combine_devices = combined;
            engine_b.set_options(opts);
            assert!(wait_until(timeout, || [&engine_a, &engine_b, &engine_c]
                .iter().all(|host| host.snapshot().options.combine_devices == combined)));
        };
        let drive = |source: &crate::mock::MockHandle, target: &crate::mock::MockHandle, dx, device| {
            target.clear_injected();
            let scroll = ScrollEvent {
                dx: 0.0,
                dy: 12.0,
                precise: device == PointerDevice::Trackpad,
                device,
                phase: ScrollPhase::None,
                momentum: MomentumPhase::None,
            };
            assert!(source.emit(CapturedEvent::Move { x: 400.0, y: 400.0, dx, dy: 0.0 }));
            assert!(source.emit(CapturedEvent::Scroll(scroll)));
            let mut expected = vec![InjectedEvent::MoveRel { dx, dy: 0.0 }, InjectedEvent::Scroll(scroll)];
            for down in [true, false] {
                assert!(source.emit(CapturedEvent::Button { button: Button::Left, down }));
                assert!(source.emit(CapturedEvent::Key { usage: hid::KEY_H, down }));
                assert!(!target.emit(CapturedEvent::Key { usage: hid::KEY_M, down }));
                expected.push(InjectedEvent::Button { button: Button::Left, down });
                expected.push(InjectedEvent::Key { usage: hid::KEY_H, down });
            }
            assert!(target.wait_for_injected(timeout, |events| events.ends_with(&expected)),
                "expected {expected:?}, received {:?}", target.injected());
        };

        // A's own held key must be released on A at the edge, even before the physical up.
        assert!(!mock_a.emit(CapturedEvent::Key {
            usage: hid::KEY_W,
            down: true
        }));
        assert!(mock_a.emit(CapturedEvent::Move {
            x: 1919.0,
            y: 400.0,
            dx: 6.0,
            dy: 0.0
        }));
        assert!(mock_b.wait_for_grab(false, timeout));
        assert!(
            mock_a.wait_for_injected(timeout, |events| events.contains(&InjectedEvent::Key {
                usage: hid::KEY_W,
                down: false
            }))
        );
        for down in [true, false] {
            assert!(mock_a.emit(CapturedEvent::Key {
                usage: hid::KEY_W,
                down
            }));
        }
        drive(&mock_a, &mock_b, 40.0, PointerDevice::Mouse);
        assert!(!mock_b.injected().iter().any(|ev| matches!(
            ev,
            InjectedEvent::Key {
                usage: hid::KEY_W,
                ..
            } | InjectedEvent::KeyRepeat { usage: hid::KEY_W }
        )));

        // The Windows crossing driver keeps both devices when combining is turned off mid-epoch.
        set_combined(false);
        drive(&mock_a, &mock_b, 12.0, PointerDevice::Mouse);

        // 2. Hold KEY_D on A toward B, then cross B -> C via A's mouse:
        //    KEY_D MUST be released on B immediately (exactly once) and NEVER delivered to C!
        mock_b.clear_injected();
        mock_c.clear_injected();
        assert!(mock_a.emit(CapturedEvent::Key {
            usage: hid::KEY_D,
            down: true,
        }));
        assert!(mock_b.wait_for_injected(Duration::from_secs(3), |evs| {
            evs.contains(&InjectedEvent::Key {
                usage: hid::KEY_D,
                down: true,
            })
        }));

        // Push across B's right edge onto C!
        assert!(mock_a.emit(CapturedEvent::Move {
            x: 960.0,
            y: 540.0,
            dx: 1600.0,
            dy: 0.0,
        }));
        assert!(mock_c.wait_for_grab(false, Duration::from_secs(3)));
        assert!(mock_b.wait_for_grab(true, Duration::from_secs(3)));
        assert!(
            mock_b.wait_for_injected(Duration::from_secs(3), |evs| {
                evs.contains(&InjectedEvent::Key {
                    usage: hid::KEY_D,
                    down: false,
                })
            }),
            "Held KEY_D must be released on old target B immediately on focus change; got {:?}",
            mock_b.injected()
        );

        // Repeat + physical release of KEY_D on A must NOT deliver to C or release twice on B.
        assert!(mock_a.emit(CapturedEvent::Key {
            usage: hid::KEY_D,
            down: true,
        }));
        assert!(mock_a.emit(CapturedEvent::Key {
            usage: hid::KEY_D,
            down: false,
        }));
        drive(&mock_a, &mock_c, 18.0, PointerDevice::Mouse);
        let b_d_ups = mock_b
            .injected()
            .iter()
            .filter(|e| {
                **e == InjectedEvent::Key {
                    usage: hid::KEY_D,
                    down: false,
                }
            })
            .count();
        assert_eq!(b_d_ups, 1, "KEY_D up must be delivered to B exactly once");
        assert!(
            !mock_c.injected().iter().any(|e| matches!(
                e,
                InjectedEvent::Key {
                    usage: hid::KEY_D,
                    ..
                } | InjectedEvent::KeyRepeat { usage: hid::KEY_D }
            )),
            "Held KEY_D must never leak onto new target C; got {:?}",
            mock_c.injected()
        );

        // 3. Emergency hotkey from B (non-focus) takes focus to B unconditionally.
        let _ = mock_b.emit(CapturedEvent::EmergencyRelease);
        assert!(mock_b.wait_for_grab(false, Duration::from_secs(3)));
        assert!(mock_a.wait_for_grab(true, Duration::from_secs(3)));
        assert!(mock_c.wait_for_grab(true, Duration::from_secs(3)));
        assert!(wait_until(Duration::from_secs(3), || {
            engine_a.snapshot().active_host == id_b
                && engine_b.snapshot().active_host == id_b
                && engine_c.snapshot().active_host == id_b
        }));

        // B now crosses left and drives A with its trackpad and keyboard.
        assert!(mock_b.emit(CapturedEvent::Move {
            x: 0.0,
            y: 400.0,
            dx: -8.0,
            dy: 0.0,
        }));
        assert!(mock_b.wait_for_grab(true, Duration::from_secs(3)));
        assert!(mock_a.wait_for_grab(false, Duration::from_secs(3)));
        drive(&mock_b, &mock_a, -30.0, PointerDevice::Trackpad);
        set_combined(true);
        drive(&mock_b, &mock_a, -10.0, PointerDevice::Trackpad);
        set_combined(false);
        assert_eq!(engine_a.snapshot().active_host, id_a);
        assert_eq!(engine_b.snapshot().active_host, id_a);

        // Meanwhile, touching 3rd host C's keyboard (combine_devices=off) takes focus home to C!
        mock_c.clear_injected();
        assert!(mock_c.emit(CapturedEvent::Key { usage: hid::KEY_LEFT_CONTROL, down: true }));
        assert!(mock_c.emit(CapturedEvent::Key {
            usage: hid::KEY_Q,
            down: true,
        }));
        assert!(mock_c.wait_for_grab(false, Duration::from_secs(3)));
        assert!(mock_a.wait_for_grab(true, Duration::from_secs(3)));
        assert!(mock_c.wait_for_injected(Duration::from_secs(3), |evs| {
            evs.contains(&InjectedEvent::Key {
                usage: hid::KEY_Q,
                down: true,
            })
        }));

        assert!(mock_c.injected().windows(2).any(|events| events == [
            InjectedEvent::Key { usage: hid::KEY_LEFT_CONTROL, down: true },
            InjectedEvent::Key { usage: hid::KEY_Q, down: true },
        ]));
        assert!(!mock_c.emit(CapturedEvent::Key { usage: hid::KEY_LEFT_CONTROL, down: false }));
        assert!(!mock_c.emit(CapturedEvent::Key {
            usage: hid::KEY_Q,
            down: false
        }));
        assert!(wait_until(timeout, || engine_b.snapshot().active_host == id_c));
        // Former driver B is now an ordinary non-focus host: its next key takes focus home.
        assert!(mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_F,
            down: true
        }));
        assert!(
            mock_b.wait_for_injected(timeout, |events| events.contains(&InjectedEvent::Key {
                usage: hid::KEY_F,
                down: true
            }))
        );
        assert!(!mock_b.emit(CapturedEvent::Key {
            usage: hid::KEY_F,
            down: false
        }));

        engine_a.shutdown();
        engine_b.shutdown();
        engine_c.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        let _ = std::fs::remove_dir_all(&dir_c);
    }

    #[test]
    fn per_display_arrange_mock_apply_rejection_fallback_and_lock_protection() {
        let dir_win = temp_config_dir("pda-win");
        let dir_mac = temp_config_dir("pda-mac");

        let id_win = Uuid::from_u128(401);
        let id_mac = Uuid::from_u128(402);

        let win_displays = vec![
            DisplayInfo {
                id: 1,
                name: "Win1".into(),
                local_x: 0,
                local_y: 0,
                width: 1920,
                height: 1080,
                scale: 1.0,
                primary: true,
            },
            DisplayInfo {
                id: 2,
                name: "Win2".into(),
                local_x: 1920,
                local_y: 0,
                width: 1920,
                height: 1080,
                scale: 1.0,
                primary: false,
            },
        ];
        let mac_displays = vec![
            DisplayInfo {
                id: 10,
                name: "Built-in Retina".into(),
                local_x: 0,
                local_y: 0,
                width: 1512,
                height: 982,
                scale: 2.0,
                primary: true,
            },
            DisplayInfo {
                id: 20,
                name: "External Vertical".into(),
                local_x: 1512,
                local_y: 0,
                width: 1080,
                height: 1920,
                scale: 2.0,
                primary: false,
            },
        ];

        let (_mock_win, backend_win) = MockPlatform::with_os(Os::Windows, win_displays);
        let (mock_mac, backend_mac) = MockPlatform::with_os(Os::MacOs, mac_displays);

        let engine_win = Engine::start_with_backend(
            dir_win.clone(),
            backend_win,
            loopback_start_opts(id_win, "WinPC"),
        )
        .unwrap();
        let engine_mac = Engine::start_with_backend(
            dir_mac.clone(),
            backend_mac,
            loopback_start_opts(id_mac, "MacBook"),
        )
        .unwrap();

        let code = engine_win.create_space("ArrangeSpace", None).unwrap();
        engine_mac
            .join_space_at(&code, None, &[engine_win.listen_addr().unwrap()])
            .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            engine_win.snapshot().peers.iter().any(|p| p.id == id_mac && p.online)
                && engine_mac.snapshot().peers.iter().any(|p| p.id == id_win && p.online)
        }));

        // Default lockArrangement is true on both hosts.
        assert!(engine_win.snapshot().local.lock_arrangement);
        assert!(engine_mac.snapshot().local.lock_arrangement);

        // Unlock Mac's display arrangement locally on Mac -> replicates to Win (SEAM-08-02).
        engine_mac.set_host_lock_arrangement(id_mac, false).unwrap();
        assert!(!engine_mac.snapshot().local.lock_arrangement);
        assert!(wait_until(Duration::from_secs(3), || {
            !engine_win.snapshot().layout.is_host_locked(id_mac)
        }));

        // Apply the owner's arrangement from Win:
        // [Win1][Win2][Mac External Vertical], with MacBook built-in BELOW Win2 touching Vertical!
        let mut desired = engine_win.snapshot().layout;
        desired.placements = vec![
            Placement {
                host: id_win,
                display_id: 1,
                gx: 0,
                gy: 0,
                w: 1920,
                h: 1080,
            },
            Placement {
                host: id_win,
                display_id: 2,
                gx: 1920,
                gy: 0,
                w: 1920,
                h: 1080,
            },
            Placement {
                host: id_mac,
                display_id: 20,
                gx: 3840,
                gy: 0,
                w: 1080,
                h: 1920,
            },
            Placement {
                host: id_mac,
                display_id: 10,
                gx: 2328,
                gy: 1080,
                w: 1512,
                h: 982,
            },
        ];
        engine_win.set_layout(desired).unwrap();

        // Mac must apply the new OS arrangement locally!
        assert!(wait_until(Duration::from_secs(3), || {
            engine_mac.snapshot().local.displays.iter().any(|d| {
                d.id == 20 && (d.local_x, d.local_y) == (1512, -1080)
            })
        }));
        assert_eq!(mock_mac.applied_arrangements().len(), 1);
        let mac_actual = mock_mac.displays();
        let mac_builtin = mac_actual.iter().find(|d| d.id == 10).unwrap();
        let mac_vert = mac_actual.iter().find(|d| d.id == 20).unwrap();
        assert_eq!((mac_builtin.local_x, mac_builtin.local_y), (0, 0));
        assert_eq!((mac_vert.local_x, mac_vert.local_y), (1512, -1080));

        // Now simulate Mac OS rejecting a subsequent arrangement change -> Mac must emit error
        // and fall back to its OS-actual arrangement!
        mock_mac.set_fail_apply_arrangement(Some("Simulated CoreGraphics error".into()));
        let mut win_events = engine_win.subscribe();

        let mut next_layout = engine_win.snapshot().layout;
        // Try moving MacBook to the RIGHT of Vertical (x=4920, y=0).
        if let Some(p) = next_layout
            .placements
            .iter_mut()
            .find(|p| p.host == id_mac && p.display_id == 10)
        {
            p.gx = 4920;
            p.gy = 0;
        }
        engine_win.set_layout(next_layout).unwrap();

        // Wait for Win to receive the fallback layout (MacBook back at relative (-1512, +1080) from Vertical)
        // AND the LayoutApplyError surfaced as EngineEvent::Error!
        assert!(wait_until(Duration::from_secs(3), || {
            let l = engine_win.snapshot().layout;
            let p10 = l
                .placements
                .iter()
                .find(|p| p.host == id_mac && p.display_id == 10);
            let p20 = l
                .placements
                .iter()
                .find(|p| p.host == id_mac && p.display_id == 20);
            match (p10, p20) {
                (Some(a), Some(b)) => b.gx - a.gx == 1512 && b.gy - a.gy == -1080,
                _ => false,
            }
        }));
        let mut saw_error = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match win_events.try_recv() {
                Ok(EngineEvent::LayoutApplyError { host, layout_version, message })
                    if host == id_mac && layout_version > 0 && message.contains("Simulated CoreGraphics error") => {
                    saw_error = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
        assert!(saw_error, "Win must receive Mac's OS rejection error");

        // Re-lock Mac locally: subsequent attempts to rearrange Mac must NEVER invoke apply_arrangement.
        mock_mac.set_fail_apply_arrangement(None);
        let calls_before = mock_mac.applied_arrangements().len();
        engine_mac.set_host_lock_arrangement(id_mac, true).unwrap();
        assert!(engine_mac.snapshot().local.lock_arrangement);
        assert!(wait_until(Duration::from_secs(3), || {
            engine_win.snapshot().layout.is_host_locked(id_mac)
        }));

        // Local attempt on Mac to rearrange its own locked displays must be rejected.
        let mut bad_local = engine_mac.snapshot().layout;
        let vert_pos = bad_local
            .placements
            .iter()
            .find(|p| p.host == id_mac && p.display_id == 20)
            .copied()
            .unwrap();
        if let Some(p) = bad_local
            .placements
            .iter_mut()
            .find(|p| p.host == id_mac && p.display_id == 10)
        {
            // Place MacBook to the RIGHT of Vertical (reversing their relative order).
            p.gx = vert_pos.gx + vert_pos.w as i32;
            p.gy = vert_pos.gy;
        }
        assert!(engine_mac.set_layout(bad_local).is_err());
        assert_eq!(mock_mac.applied_arrangements().len(), calls_before);

        engine_win.shutdown();
        engine_mac.shutdown();
        let _ = std::fs::remove_dir_all(&dir_win);
        let _ = std::fs::remove_dir_all(&dir_mac);
    }

    #[test]
    fn incompatible_member_snapshot_clears_after_a_compatible_reconnect() {
        use seam_net::transport::noise_handshake_initiator;
        use seam_proto::{HostInfo, Message, PROTOCOL_VERSION};

        let dir_a = temp_config_dir("compat-owner");
        let dir_b = temp_config_dir("compat-member");
        let id_a = Uuid::from_u128(101);
        let id_b = Uuid::from_u128(102);
        let start = |dir: &PathBuf, id, name, os| {
            let (_, backend) = MockPlatform::with_os(os, vec![display(1, 1920, 1080)]);
            Engine::start_with_backend(dir.clone(), backend, loopback_start_opts(id, name)).unwrap()
        };
        let owner = start(&dir_a, id_a, "Studio", Os::Windows);
        let member = start(&dir_b, id_b, "MacBook", Os::MacOs);
        let code = owner.create_space("Desk", None).unwrap();
        let addr = owner.listen_addr().unwrap();
        member.join_space_at(&code, None, &[addr]).unwrap();
        let peer = || owner.snapshot().peers.into_iter().find(|p| p.id == id_b);
        assert!(wait_until(Duration::from_secs(5), || {
            peer().is_some_and(|p| p.online && p.address == Some(addr.ip()))
        }));
        member.shutdown();
        assert!(wait_until(Duration::from_secs(3), || {
            peer().is_some_and(|p| !p.online && p.address.is_none())
        }));

        let cfg = crate::Config::load_or_create(&dir_b, None, None).unwrap();
        let membership =
            crate::space::membership_from_config(cfg.space.as_ref().unwrap(), member.identity())
                .unwrap();
        let mut events = owner.subscribe();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                let mut hs = noise_handshake_initiator(
                    stream,
                    seam_net::CONN_MODE_MEMBER,
                    member.identity().noise_private(),
                    &membership.member_psk,
                )
                .await
                .unwrap();
                hs.writer
                    .write_message(&Message::Hello {
                        version: PROTOCOL_VERSION - 1,
                        host: HostInfo {
                            id: id_b,
                            name: "MacBook".into(),
                            os: Os::MacOs,
                            displays: Vec::new(),
                        },
                        udp_port: 0,
                        udp_nonce: [0; 32],
                        space_state: None,
                    })
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        if let EngineEvent::VersionMismatch {
                            host_id,
                            local,
                            remote,
                            ..
                        } = events.recv().await.unwrap()
                        {
                            assert_eq!(
                                (host_id, local, remote),
                                (Some(id_b), PROTOCOL_VERSION, PROTOCOL_VERSION - 1)
                            );
                            break;
                        }
                    }
                })
                .await
                .unwrap();
            });
        let incompatible = serde_json::to_value(peer().unwrap()).unwrap();
        assert_eq!(incompatible["name"], "MacBook");
        assert_eq!(incompatible["compat"], "older");
        assert_eq!(incompatible["online"], false);
        assert!(incompatible.get("address").is_none());

        let current = start(&dir_b, id_b, "MacBook", Os::MacOs);
        current.connect_manual(&addr.to_string()).unwrap();
        assert!(wait_until(Duration::from_secs(3), || {
            peer().is_some_and(|p| p.online && p.compat.is_none() && p.address == Some(addr.ip()))
        }));
        current.shutdown();
        owner.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn protocol_version_mismatch_returns_typed_error_and_clear_update_message() {
        use crate::JoinError;
        use seam_proto::{protocol_version_mismatch_message, PROTOCOL_VERSION};

        assert_eq!(PROTOCOL_VERSION, 8);
        let err = JoinError::VersionMismatch {
            local: PROTOCOL_VERSION,
            remote: 5,
        };
        assert_eq!(err.code(), Some("versionMismatch"));
        assert_eq!(err.to_string(), "versionMismatch");
        let msg = err.user_message();
        assert!(
            msg.contains("update Seam on all computers"),
            "unexpected message: {msg}"
        );
        assert_eq!(msg, protocol_version_mismatch_message(PROTOCOL_VERSION, 5));
    }

    /// Measurement only. Prints loopback totals at normal heartbeat and keepalive intervals.
    /// It guards no export property. The assertions on saved rows live in diagnostics.rs.
    #[test]
    #[ignore = "manual aggregate privacy check, two loopback mock engines"]
    fn gauge_export_packet_margins() {
        let start = |id, os| {
            let dir = temp_config_dir("packet-margins");
            let (mock, backend) = MockPlatform::with_os(os, vec![display(id, 1920, 1080)]);
            let opts = EngineStartOptions {
                bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
                enable_mdns: false,
                host_name: Some(format!("Mock{id}")),
                ..Default::default()
            };
            let engine = Engine::start_with_backend(dir.clone(), backend, opts).unwrap();
            (engine, mock, dir)
        };
        let (receiver, sink, rx_dir) = start(1, Os::Windows);
        let (sender, input, tx_dir) = start(2, Os::MacOs);
        let code = receiver.create_space("Mock", None).unwrap();
        sender.join_space_at(&code, None, &[receiver.listen_addr().unwrap()]).unwrap();
        assert!(wait_until(Duration::from_secs(5), || input.is_grabbed()));
        let read = |dir: &std::path::Path| {
            let log = std::fs::read_to_string(dir.join(crate::link_diagnostics::FILE_NAME)).unwrap_or_default();
            let mut lines = log.lines();
            let header: Vec<_> = lines.next().unwrap_or_default().split('\t').collect();
            lines.filter_map(|line| {
                let fields: Vec<_> = line.split('\t').collect();
                if fields.len() != header.len() { return None; }
                let value = |name| fields[header.iter().position(|&c| c == name).unwrap()].parse::<u64>().unwrap();
                Some([value("tx_pkts"), value("rx_pkts"), value("tx_ctrl_bytes"),
                      value("tx_input_bytes"), value("rx_udp_bytes")])
            }).collect::<Vec<_>>()
        };
        let await_row = |index| {
            assert!(wait_until(Duration::from_secs(4), || {
                read(&tx_dir).len() > index && read(&rx_dir).len() > index
            }));
        };
        await_row(1);
        for (row, count) in (2..).zip([0_usize, 0, 1, 1, 20, 20, 20, 20, 40, 60, 0]) {
            for i in 0..count {
                // One press, zero or more repeats, then release. The two one-message
                // windows split one stroke. All other windows end with a release.
                let down = if count == 1 { row == 4 } else { i + 1 < count };
                assert!(input.emit(CapturedEvent::Key { usage: hid::KEY_D, down }));
            }
            await_row(row);
            let tx = read(&tx_dir)[row];
            let rx = read(&rx_dir)[row];
            println!("mock messages={count} tx_pkts={} rx_pkts={} tx_ctrl_bytes={} tx_input_bytes={} rx_udp_bytes={}",
                tx[0], rx[1], tx[2], tx[3], rx[4]);
        }
        let events = sink.injected();
        assert!(events.contains(&InjectedEvent::KeyRepeat { usage: hid::KEY_D }));
        for down in [true, false] {
            assert!(events.contains(&InjectedEvent::Key { usage: hid::KEY_D, down }));
        }
        sender.shutdown();
        receiver.shutdown();
        for dir in [tx_dir, rx_dir] { std::fs::remove_dir_all(dir).unwrap(); }
    }

    #[test]
    fn connected_engines_write_numeric_link_quality_log() {
        let dir_a = temp_config_dir("link-log-a");
        let dir_b = temp_config_dir("link-log-b");

        let id_a = Uuid::from_u128(0xAA01);
        let id_b = Uuid::from_u128(0xBB02);

        let (_mock_a, backend_a) = MockPlatform::with_os(Os::Windows, vec![display(1, 1920, 1080)]);
        let (_mock_b, backend_b) = MockPlatform::with_os(Os::MacOs, vec![display(2, 1440, 900)]);

        let engine_a = Engine::start_with_backend(
            dir_a.clone(),
            backend_a,
            loopback_start_opts(id_a, "SecretHostAlpha"),
        )
        .unwrap();
        let engine_b = Engine::start_with_backend(
            dir_b.clone(),
            backend_b,
            loopback_start_opts(id_b, "SecretHostBeta"),
        )
        .unwrap();

        let log_a = dir_a.join(crate::link_diagnostics::FILE_NAME);
        let log_b = dir_b.join(crate::link_diagnostics::FILE_NAME);
        assert!(!log_a.exists());
        assert!(!log_b.exists());

        let code = engine_a.create_space("Desk", None).unwrap();
        engine_b
            .join_space_at(&code, None, &[engine_a.listen_addr().unwrap()])
            .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            engine_a.snapshot().peers.iter().any(|p| p.id == id_b && p.online)
                && engine_b.snapshot().peers.iter().any(|p| p.id == id_a && p.online)
        }));

        // Wait for a row of a link that is confirmed on UDP and measured in both directions.
        let header = crate::link_diagnostics::header();
        let expected_header = header.trim_end();
        let names: Vec<_> = expected_header.split('\t').collect();
        let expected_cols = names.len();
        let col = |name: &str| names.iter().position(|c| *c == name).unwrap();
        for log in [&log_a, &log_b] {
            assert!(
                wait_until(Duration::from_secs(8), || {
                    let Ok(content) = std::fs::read_to_string(log) else {
                        return false;
                    };
                    content.lines().skip(1).any(|line| {
                        let cols: Vec<i64> =
                            line.split('\t').filter_map(|f| f.parse().ok()).collect();
                        cols.len() == expected_cols
                            && cols[col("transport")] == 1
                            && cols[col("tcp_kind")] == 8
                            && cols[col("udp_kind")] == 8
                            && cols[col("if_kind")] == 4
                            && cols[col("udp_accept_n")] > 0
                            && cols[col("last_udp_input_us")] >= 0
                            && cols[col("transport_age_us")] >= 0
                            && cols[col("rtt_n")] > 0
                            && cols[col("rtt_min_us")] > 0
                            && cols[col("rtt_min_us")] <= cols[col("rtt_avg_us")]
                            && cols[col("rtt_avg_us")] <= cols[col("rtt_max_us")]
                            && cols[col("ka_n")] > 0
                            && cols[col("ka_off_min_us")] <= cols[col("ka_off_max_us")]
                            && cols[col("tx_pkts")] > 0
                            && cols[col("rx_pkts")] > 0
                            && cols[col("tx_input_bytes")] > 0
                            && cols[col("tx_ctrl_bytes")] > 0
                            && cols[col("rx_udp_bytes")] > 0
                    })
                }),
                "no complete link-quality row: {:?}",
                std::fs::read_to_string(log)
            );
        }

        engine_b.shutdown();
        engine_a.shutdown();

        let content = std::fs::read_to_string(&log_a).unwrap();
        assert!(!content.contains("SecretHost"));
        assert!(!content.contains("127.0.0.1"));
        assert!(!content.contains(&id_a.to_string()));
        assert!(!content.contains(&id_b.to_string()));
        let mut lines = content.lines();
        assert_eq!(lines.next(), Some(expected_header));
        for row in lines {
            let cols: Vec<&str> = row.split('\t').collect();
            assert_eq!(cols.len(), expected_cols);
            for field in cols {
                assert!(field.parse::<i64>().is_ok(), "non-numeric field: {field:?}");
            }
        }

        std::fs::remove_dir_all(&dir_a).unwrap();
        std::fs::remove_dir_all(&dir_b).unwrap();
    }

    mod file_drag;
    mod clipboard_history;
    mod combine_focus;
    mod connection_matrix;
    mod crossing_bench;
    mod fault_link;
    mod feel;
    mod handoff;
    mod jump_stay;
    mod join_failures;
    mod join_security;
    mod space_password;
    mod layout_profiles;
    mod linux_identity;
    mod pointer_overlay;
    mod ports;
    mod random_stress;
    mod reliable_input;
    mod review_fixes;
    mod security;
    mod shortcuts;
    mod sleep;
}

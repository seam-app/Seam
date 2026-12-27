//! State of one Mac engine. A mock never controls a native event tap.
use super::Engine;

#[derive(Default)]
pub(super) struct ReturnFix {
    native: bool,
    parts: u8,
}

impl ReturnFix {
    pub(super) fn native() -> Self {
        Self { native: true, parts: 7 }
    }

    pub(super) fn cancel(&mut self) {
        if self.native && self.parts & 1 != 0 {
            seam_platform::warp::cancel_return_jump();
        }
    }
}

impl Engine {
    /// The bench installs the same three switches in its tap and its engine.
    #[cfg(test)]
    pub(crate) fn return_fix_parts(&self, parts: u8) {
        let mut hot = self.shared.hot.lock().expect("hot lock");
        assert!(!hot.return_fix.native && parts <= 7);
        if hot.session.local_os() == seam_proto::Os::MacOs {
            hot.return_fix.parts = parts;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{handle_inject_message, EngineStartOptions, PeerHandle, ReceiverTracker};
    use crate::mock::{MockHandle, MockPlatform};
    use seam_platform::CapturedEvent;
    use seam_proto::DisplayInfo;
    use seam_proto::{Button, HostId, Layout, Message, Os, Placement};
    use std::sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc,
    };

    struct Case {
        engine: Engine,
        cursor: MockHandle,
        time: Arc<AtomicU64>,
        peer: HostId,
        _dir: tempfile::TempDir,
    }

    impl Case {
        fn granted(os: Os, parts: u8, cleared: bool) -> Self {
            let local = HostId::from_u128(1);
            let peer = HostId::from_u128(2);
            let display = DisplayInfo {
                id: 1,
                name: String::new(),
                local_x: 0,
                local_y: 0,
                width: 1440,
                height: 900,
                scale: 1.0,
                primary: true,
            };
            let (cursor, backend) = MockPlatform::with_os(os, vec![display]);
            let dir = tempfile::tempdir().unwrap();
            let time = Arc::new(AtomicU64::new(10_000));
            let opts = EngineStartOptions {
                enable_mdns: false,
                host_id: Some(local),
                stepped: Some(time.clone()),
                ..Default::default()
            };
            let engine = Engine::start_with_backend(dir.path().into(), backend, opts).unwrap();
            engine.return_fix_parts(parts);
            let (sender, _far) = PeerHandle::unconnected(peer, 1, Os::Windows);
            {
                let mut hot = engine.shared.hot.lock().unwrap();
                let _ = hot.session.enter_space_as_creator();
                let modifiers = hot.session.modifier_layout();
                hot.session.set_options(false, modifiers, 4.);
                hot.peer_routes.insert(peer, (Os::Windows, sender));
                hot.full_layout = Layout::new(
                    1,
                    local,
                    vec![
                        Placement {
                            host: local,
                            display_id: 1,
                            gx: 0,
                            gy: 0,
                            w: 1440,
                            h: 900,
                        },
                        Placement {
                            host: peer,
                            display_id: 2,
                            gx: 1440,
                            gy: 0,
                            w: 1440,
                            h: 900,
                        },
                    ],
                );
                hot.effective_layout = hot.full_layout.clone();
                hot.renumber();
            }
            let case = Self {
                engine,
                cursor,
                time,
                peer,
                _dir: dir,
            };
            assert!(!case.push(1435., 4.));
            assert!(case.push(1439., 8.));
            let epoch = case.epoch() + 1;
            case.message(Message::FocusGrant {
                epoch,
                driver: local,
                to: local,
                display_id: 1,
                x: 1439.,
                y: 450.,
            });
            assert!(case.home());
            if cleared {
                assert!(!case.push(1420., -19.));
            }
            case
        }

        fn message(&self, msg: Message) {
            handle_inject_message(
                &self.engine.shared,
                &mut ReceiverTracker::default(),
                self.peer,
                msg,
                None,
            );
        }
        fn epoch(&self) -> u64 {
            self.engine.shared.hot.lock().unwrap().session.focus().epoch
        }
        fn home(&self) -> bool {
            self.engine.shared.hot.lock().unwrap().session.is_focus()
        }
        fn push(&self, x: f64, dx: f64) -> bool {
            self.cursor.emit(CapturedEvent::Move { x, y: 450., dx, dy: 0. })
        }
        fn advance(&self, ms: u64) {
            self.time.fetch_add(ms, Relaxed);
        }
    }

    #[test]
    fn return_jump_an_ambiguous_trackpad_turn_never_pushes_the_hand_back_in() {
        use seam_platform::{
            standstill::{Rect, StandstillRepair, Step},
            warp::ReturnJump,
        };
        let edge = (1439., 450.);
        let displays = [Rect {
            x: 0.,
            y: 0.,
            w: 1440.,
            h: 900.,
        }];
        for cleared in [true, false] {
            for raw in [967., 1200.] {
                let c = Case::granted(Os::MacOs, 1, cleared);
                let mut repair = StandstillRepair::new();
                let mut jump = ReturnJump::default();
                jump.post(Some((159., 450.)), edge, 10_000);
                jump.own_at(edge, 10_000);
                repair.arm(10_000);
                repair.on_own_move(edge);
                let hand = jump.hand(edge, (raw, 0.), 10_001);
                assert_eq!(hand, (0., 0.));
                let before = c.cursor.injected();
                c.advance(1);
                assert!(!c.cursor.emit(CapturedEvent::ReturnJump));
                assert_eq!(c.cursor.injected(), before);
                // If the discarded -313 or -80 entered the sum the carry
                // would put the cursor inside the screen by that much.
                for i in 1..=5 {
                    let step = repair.on_hand_report(edge, -2., 0., &displays, 10_001 + i);
                    if i == 5 {
                        assert_eq!(step, Step::Carry { dx: -10., dy: 0. });
                    }
                }
                c.advance(8);
                assert_eq!(c.push(1439., 1.), cleared);
                if !cleared {
                    c.advance(140);
                    assert!(!c.push(1439., 1.));
                    c.advance(1);
                    assert!(c.push(1439., 1.));
                }
                assert!(!c.home());
            }
        }
        let old = Case::granted(Os::MacOs, 0, false);
        assert!(!old.push(1439., 967.));
        old.advance(149);
        assert!(!old.push(1439., 1.));
        old.advance(1);
        assert!(old.push(1439., 1.));

        let drag = Case::granted(Os::MacOs, 1, true);
        let mut jump = ReturnJump::default();
        jump.post(Some((159., 450.)), edge, 10_000);
        jump.own(edge);
        let mut repair = StandstillRepair::new();
        repair.arm(10_000);
        repair.on_own_move(edge);
        drag.cursor.emit(CapturedEvent::Button {
            button: Button::Left,
            down: true,
        });
        repair.on_button();
        jump.cancel();
        assert!(!repair.is_armed());
        let hand = jump.hand(edge, (967., 0.), 10_001);
        assert_eq!(hand, (967., 0.));
        assert!(drag.push(1439., hand.0));
        drag.cursor.emit(CapturedEvent::Button {
            button: Button::Left,
            down: false,
        });
        assert!(!drag.home());
    }
}

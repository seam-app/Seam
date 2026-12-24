//! "This computer takes dragged files, up to this size": the announcement that must come before
//! any of the four `FileDrag*` messages may be sent to a computer.
//!
//! An older computer cannot decode those messages and ends the link (`Message` is one postcard
//! enum), so they go only to a peer that has said it knows them. The announcement travels the
//! way [`crate::handoff_echo_beacon`] does: a `Motion` with epoch and sequence number zero.
//!
//! **Why older versions are not disturbed.** Every version drops a `Motion` with sequence
//! number zero where motion is applied (`ReceiverTracker::apply_motion`, `hold_early_motion`,
//! `carry_handoff_motion`). 0.8.6-beta.1 to beta.3 have one more reader, the hand-off echo
//! (`FocusSession::take_echoed_travel`), which does *not* look at the sequence number. It
//! takes a sample only for the epoch of the stream this computer sent before it got the
//! cursor back, and a computer never sends a stream in epoch 0: no version adopts a focus of
//! epoch 0 from the wire (`wire_counter_valid`). So the epoch alone keeps the echo away.
//!
//! **Why the limit is not a plain number all the same.** That argument rests on a rule in
//! another part of the code. The echo also refuses values that are not finite, so the limit
//! travels as the payload of a NaN: then no reader of any version can apply the note as
//! travel whatever its state, and the tests below hold that without the argument above.

use seam_proto::Motion;

/// Note number of the announcement. Taken: 1 hand-off echo, 2 platform, 4 and 5 "Stay here",
/// 20 and 21 clipboard history.
const FILE_DRAG_CODE: f64 = 30.0;

/// A quiet NaN; its low 32 bits carry the limit.
const LIMIT_NAN: u64 = 0x7FF8_0000_0000_0000;

/// The announcement: `limit_mb` is the largest drag this computer takes, in MiB. Zero says
/// "switched off", and is sent only by a computer that announced a limit on this connection.
pub fn beacon(limit_mb: u32) -> Motion {
    Motion {
        epoch: 0,
        seq: 0,
        cum_dx: FILE_DRAG_CODE,
        cum_dy: f64::from_bits(LIMIT_NAN | u64::from(limit_mb)),
    }
}

/// The limit a [`beacon`] announces, in MiB (zero: switched off). `None` for anything else.
pub fn limit_from_beacon(motion: &Motion) -> Option<u32> {
    if motion.epoch != 0 || motion.seq != 0 || motion.cum_dx != FILE_DRAG_CODE {
        return None;
    }
    let bits = motion.cum_dy.to_bits();
    (bits >> 32 == LIMIT_NAN >> 32).then_some(bits as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        is_handoff_echo_beacon, platform_from_beacon, FocusSession, ReceiverTracker, StayNote,
        HANDOFF_CARRY_WINDOW_MS,
    };
    use seam_proto::{FocusState, HostId, Message, Os};

    fn h(n: u128) -> HostId {
        HostId::from_u128(n)
    }

    #[test]
    fn the_limit_survives_the_wire_and_nothing_else_reads_as_a_beacon() {
        for limit in [0, 1, 2048, 10 * 1024, u32::MAX] {
            let sent = Message::Motion(beacon(limit));
            let bytes = seam_proto::encode_message(&sent).unwrap();
            let Message::Motion(got) = seam_proto::decode_message(&bytes).unwrap() else {
                panic!("not a motion");
            };
            assert_eq!(limit_from_beacon(&got), Some(limit));
            assert!(!got.cum_dy.is_finite(), "a finite value could be applied as travel");
        }
        let b = beacon(2048);
        assert_eq!(limit_from_beacon(&Motion { epoch: 1, ..b }), None);
        assert_eq!(limit_from_beacon(&Motion { seq: 1, ..b }), None);
        assert_eq!(limit_from_beacon(&Motion { cum_dx: 20.0, ..b }), None);
        assert_eq!(limit_from_beacon(&Motion { cum_dy: 2048.0, ..b }), None);
        assert_eq!(limit_from_beacon(&Motion { cum_dy: f64::INFINITY, ..b }), None);
        assert_eq!(limit_from_beacon(&crate::handoff_echo_beacon()), None);
        assert_eq!(limit_from_beacon(&StayNote::State(crate::Stay::On).into_motion()), None);
    }

    /// The notes that 0.8.6-beta.3 knows: it takes the announcement for none of them.
    #[test]
    fn it_is_none_of_the_notes_older_versions_know() {
        for limit in [0, 1, 2048, u32::MAX] {
            let b = beacon(limit);
            assert!(!is_handoff_echo_beacon(&b));
            assert_eq!(platform_from_beacon(&b), None);
            assert_eq!(StayNote::read(&b), None);
        }
    }

    /// What 0.8.5 does with a `Motion` (its `handle_remote_motion`): hold it for a later
    /// epoch, apply it, or carry it over a hand-off. Each of the three drops the announcement,
    /// in every state, and the stream it arrived in goes on where it was.
    #[test]
    fn no_version_applies_it_as_motion() {
        let peer = h(2);
        for epoch in [0, 1, 7] {
            for b in [beacon(0), beacon(2048)] {
                let mut rx = ReceiverTracker::new();
                // A stream of this very epoch is running.
                let first = Motion { epoch, seq: 1, cum_dx: -30.0, cum_dy: 0.0 };
                assert!(rx.apply_motion(peer, first, epoch).is_some());
                assert_eq!(rx.apply_motion(peer, b, epoch), None);
                assert_eq!(rx.apply_motion(peer, b, 0), None);
                assert!(!rx.hold_early_motion(peer, b, epoch, 5));
                // During a hand-off of that epoch, also of epoch 0.
                rx.begin_handoff(epoch, epoch + 1, 100);
                assert_eq!(rx.carry_handoff_motion(peer, b, epoch + 1, 110), None);
                let next = Motion { epoch, seq: 2, cum_dx: -40.0, cum_dy: 0.0 };
                assert_eq!(rx.carry_handoff_motion(peer, next, epoch + 1, 111), Some((-10.0, 0.0)));
            }
        }
    }

    /// The one reader that does not look at the sequence number (0.8.6-beta.1 and later). B
    /// drove the cursor on A and gets it back. The announcement is not taken as the echo of
    /// B's stream: its epoch is 0, and a stream of epoch 0 cannot exist.
    #[test]
    fn the_hand_off_echo_does_not_take_it() {
        let (a, b) = (h(3), h(2));
        // A focus of epoch 0 is not adopted from the wire, so B never sends a stream in it.
        let mut fresh = FocusSession::new(b, Os::Windows);
        let _ = fresh.on_focus_message(FocusState::new(a, 0), |_| true);
        assert_eq!(fresh.focus().host, b);

        let home = |sb: &mut FocusSession| {
            let _ = sb.on_focus_message(FocusState::new(a, 7), |_| true);
            assert_eq!(sb.focus().host, a);
            assert_eq!(sb.carry_handoff_motion(a, -25.0, 4.0).len(), 1);
            let back = FocusState { host: b, driver: b, epoch: 8 };
            assert!(!sb.on_focus_grant_at(back, 2, 0.0, 100.0, 50).is_empty());
        };
        let mut sb = FocusSession::new(b, Os::Windows);
        home(&mut sb);
        for limit in [0, 1, 2048, u32::MAX] {
            assert!(!sb.hold_early_echo(a, beacon(limit)));
            assert_eq!(sb.take_echoed_travel(a, beacon(limit), 60), None);
            // Even with the stream's own epoch, which a beacon never has: not finite.
            let same_epoch = Motion { epoch: 7, ..beacon(limit) };
            assert_eq!(sb.take_echoed_travel(a, same_epoch, 60), None);
            assert_eq!(sb.take_echoed_travel(a, same_epoch, 50 + 2 * HANDOFF_CARRY_WINDOW_MS), None);
        }
        // The stream B left is still there for its real echo.
        let echo = Motion { epoch: 7, seq: 1, cum_dx: -20.0, cum_dy: 4.0 };
        assert_eq!(sb.take_echoed_travel(a, echo, 60), Some((-5.0, 0.0)));

        // What the NaN is for: with the stream's epoch and the limit as a plain number, the
        // same note is applied as travel, sequence number zero or not.
        let mut sb = FocusSession::new(b, Os::Windows);
        home(&mut sb);
        let plain = Motion { epoch: 7, seq: 0, cum_dx: FILE_DRAG_CODE, cum_dy: 2048.0 };
        assert_eq!(sb.take_echoed_travel(a, plain, 60), Some((-55.0, -2044.0)));
    }
}

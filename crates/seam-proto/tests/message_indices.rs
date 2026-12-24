//! The wire protocol is append-only: postcard writes the index of a `Message` variant, so a
//! variant that moves changes the encoding of every message behind it. This pins the index of
//! every variant that a released version sends, and the four that 0.8.6 appended for dragging
//! files.

use seam_proto::{
    decode_message, encode_message, Button, ClipboardKind, ClipboardMeta, HostId, HostInfo,
    InputAvailability, JoinReply, Layout, LayoutProfile, MemberRejectReason, Message, Motion, Os,
    PromisedEntry, ScrollEvent, SpaceOptions, SpaceState, TopologyUpdate, MAX_FILE_DRAG_PICTURE_BYTES,
    MAX_FRAME_SIZE, PROTOCOL_VERSION,
};

fn host() -> HostInfo {
    HostInfo { id: HostId::nil(), name: String::new(), os: Os::Windows, displays: Vec::new() }
}

fn space_state() -> SpaceState {
    SpaceState {
        space_id: HostId::nil(),
        name: String::new(),
        owner_id: HostId::nil(),
        owner_signing_pub: [0; 32],
        allow_joins: false,
        has_password: false,
        members: Vec::new(),
        version: 1,
        signature: Vec::new(),
    }
}

fn meta() -> ClipboardMeta {
    ClipboardMeta {
        seq: 1,
        origin: HostId::nil(),
        kind: ClipboardKind::Files,
        summary_name: String::new(),
        total_bytes: 0,
        file_count: 0,
    }
}

fn entry() -> PromisedEntry {
    PromisedEntry { rel_path: "a".into(), is_dir: false, size: 1, modified_ms: 0 }
}

/// Every variant in wire order. A new variant goes at the end of `Message` and of this list.
fn every_variant() -> Vec<(u8, &'static str, Message)> {
    let layout = Layout::new(1, HostId::nil(), Vec::new());
    let motion = Motion { epoch: 1, seq: 1, cum_dx: 0.0, cum_dy: 0.0 };
    vec![
        (0, "Hello", Message::Hello { version: PROTOCOL_VERSION, host: host(), udp_port: 0, udp_nonce: [0; 32], space_state: None }),
        (1, "Displays", Message::Displays { displays: Vec::new() }),
        (2, "Layout", Message::Layout(layout.clone())),
        (3, "SpaceOptions", Message::SpaceOptions(SpaceOptions::new(1, HostId::nil(), true, Default::default()))),
        (4, "Focus", Message::Focus { host: HostId::nil(), epoch: 1, driver: HostId::nil() }),
        (5, "FocusGrant", Message::FocusGrant { epoch: 1, to: HostId::nil(), driver: HostId::nil(), display_id: 0, x: 0.0, y: 0.0 }),
        (6, "FocusTake", Message::FocusTake { epoch: 1, requester: HostId::nil(), display_id: 0, x: 0.0, y: 0.0 }),
        (7, "ReleaseAll", Message::ReleaseAll),
        (8, "Motion", Message::Motion(motion)),
        (9, "MouseButton", Message::MouseButton { epoch: 1, motion_seq: 0, cum_dx: 0.0, cum_dy: 0.0, button: Button::Left, down: true, hops: 0 }),
        (10, "Scroll", Message::Scroll { epoch: 1, motion_seq: 0, cum_dx: 0.0, cum_dy: 0.0, ev: ScrollEvent::default(), hops: 0 }),
        (11, "Key", Message::Key { epoch: 1, motion_seq: 0, cum_dx: 0.0, cum_dy: 0.0, usage: 4, down: true, hops: 0 }),
        (12, "KeyRepeat", Message::KeyRepeat { epoch: 1, motion_seq: 0, cum_dx: 0.0, cum_dy: 0.0, usage: 4, hops: 0 }),
        (13, "Ping", Message::Ping { t: 0, udp_rx_seen: false }),
        (14, "Pong", Message::Pong { t: 0, udp_rx_seen: false }),
        (15, "Clipboard", Message::Clipboard { text: String::new() }),
        (16, "SpaceState", Message::SpaceState(space_state())),
        (17, "JoinRequest", Message::JoinRequest { version: PROTOCOL_VERSION, host: host() }),
        (18, "JoinReply", Message::JoinReply(JoinReply::NotOwner)),
        (19, "MemberRejected", Message::MemberRejected { reason: MemberRejectReason::Removed, space_state: None }),
        (20, "ClipboardBulkEndpoint", Message::ClipboardBulkEndpoint { port: 0, token: [0; 32] }),
        (21, "ClipboardOffer", Message::ClipboardOffer(meta())),
        (22, "LayoutApplyError", Message::LayoutApplyError { layout_version: 1, host: HostId::nil(), message: String::new() }),
        (23, "TopologyLayout", Message::TopologyLayout {
            profile: LayoutProfile { topology: Vec::new(), layout, last_used: 0 },
            update: TopologyUpdate::Automatic,
        }),
        (24, "ClipboardCancel", Message::ClipboardCancel { origin: HostId::nil(), transfer_id: 1, ack: false }),
        (25, "ClipboardFileOffer", Message::ClipboardFileOffer { meta: meta(), content_id: [0; 32], transfer_id: 1, offset: 0, last: true, entries: vec![entry()] }),
        (26, "ClipboardFileRequest", Message::ClipboardFileRequest { seq: 1, transfer_id: 1 }),
        (27, "ClipboardFileUnavailable", Message::ClipboardFileUnavailable { origin: HostId::nil(), transfer_id: 1 }),
        (28, "Availability", Message::Availability { serial: 1, status: InputAvailability::Available, fence: None }),
        // 0.8.6: dragging files. Only for a peer that announced the feature.
        (29, "FileDragStart", Message::FileDragStart { drag_id: 1, epoch: 1, button: Button::Left, total_bytes: 1, file_count: 1 }),
        (30, "FileDragOffer", Message::FileDragOffer { drag_id: 1, transfer_id: 1, offset: 0, last: true, entries: vec![entry()] }),
        (31, "FileDragPicture", Message::FileDragPicture { drag_id: 1, png: vec![1, 2, 3] }),
        (32, "FileDragNote", Message::FileDragNote { drag_id: 1, kind: 1, detail: 0 }),
    ]
}

#[test]
fn every_variant_keeps_its_wire_index() {
    let all = every_variant();
    for (index, name, message) in &all {
        let bytes = encode_message(message).unwrap();
        assert_eq!(bytes[0], *index, "{name} moved: older computers would read another message");
        assert_eq!(&decode_message(&bytes).unwrap(), message, "{name}");
    }
    // The list is complete: an index past the last one is not a message.
    let past = all.len() as u8;
    assert!(decode_message(&[past, 0, 0, 0, 0, 0, 0, 0, 0]).is_err());
    assert_eq!(all.iter().map(|(i, _, _)| usize::from(*i)).collect::<Vec<_>>(), (0..all.len()).collect::<Vec<_>>());
    assert_eq!(PROTOCOL_VERSION, 8, "appending variants does not change the protocol version");
}

/// Whole encodings of messages that 0.8.5 sends, byte for byte, so that a change to a field of
/// an older variant is caught as well as a moved index.
#[test]
fn older_encodings_are_byte_for_byte_what_they_were() {
    assert_eq!(encode_message(&Message::ReleaseAll).unwrap(), [7]);
    assert_eq!(encode_message(&Message::Ping { t: 5, udp_rx_seen: true }).unwrap(), [13, 5, 1]);
    assert_eq!(
        encode_message(&Message::ClipboardFileRequest { seq: 3, transfer_id: 9 }).unwrap(),
        [26, 3, 9]
    );
    assert_eq!(
        encode_message(&Message::Availability { serial: 2, status: InputAvailability::Asleep, fence: Some(4) }).unwrap(),
        [28, 2, 1, 1, 4]
    );
    let motion = Message::Motion(Motion { epoch: 0, seq: 0, cum_dx: 1.0, cum_dy: 0.0 });
    let mut expected = vec![8, 0, 0];
    expected.extend_from_slice(&1.0f64.to_le_bytes());
    expected.extend_from_slice(&0.0f64.to_le_bytes());
    assert_eq!(encode_message(&motion).unwrap(), expected);
}

/// What an older computer does with one of the new messages: it cannot decode it. That is why
/// they are never sent to a computer that has not announced the feature.
#[test]
fn a_computer_that_ends_its_list_at_availability_cannot_decode_the_new_messages() {
    #[derive(Debug, serde::Deserialize)]
    #[allow(dead_code)]
    enum UpToAvailability {
        V0, V1, V2, V3, V4, V5, V6, V7, V8, V9, V10, V11, V12, V13, V14, V15, V16, V17, V18, V19,
        V20, V21, V22, V23, V24, V25, V26, V27, V28,
    }
    for (index, name, message) in every_variant().into_iter().filter(|(index, _, _)| *index > 28) {
        let bytes = encode_message(&message).unwrap();
        assert!(
            postcard::from_bytes::<UpToAvailability>(&bytes[..1]).is_err(),
            "{name} ({index}) decodes on a computer that does not know it"
        );
    }
}

#[test]
fn the_largest_picture_and_a_note_with_unknown_numbers_fit_and_decode() {
    let picture = Message::FileDragPicture { drag_id: u64::MAX, png: vec![7; MAX_FILE_DRAG_PICTURE_BYTES] };
    let bytes = encode_message(&picture).unwrap();
    assert!(bytes.len() < MAX_FRAME_SIZE);
    assert_eq!(decode_message(&bytes).unwrap(), picture);
    // Kinds and details are plain numbers: one that this version does not know still decodes.
    let note = Message::FileDragNote { drag_id: 1, kind: 200, detail: 255 };
    assert_eq!(decode_message(&encode_message(&note).unwrap()).unwrap(), note);
    // Nothing of a manifest or a picture is printed when a message is logged.
    let offer = Message::FileDragOffer {
        drag_id: 1,
        transfer_id: 1,
        offset: 0,
        last: true,
        entries: vec![PromisedEntry { rel_path: "secret-name.txt".into(), is_dir: false, size: 1, modified_ms: 0 }],
    };
    assert!(!format!("{offer:?}").contains("secret-name"));
}

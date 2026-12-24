//! Wire protocol types, length-prefixed postcard framing, and cross-platform HID keymaps.

pub mod clipboard;
pub mod framing;
pub mod input;
pub mod keymap;
pub mod types;

pub use clipboard::{clipboard_meta_precedes, ClipboardKind, ClipboardMeta, PromisedEntry};

pub use framing::{
    decode_frame, decode_message, encode_frame, encode_frame_into, encode_message, read_frame,
    write_frame, ProtoError, MAX_FRAME_SIZE,
};
#[cfg(feature = "tokio")]
pub use framing::{
    read_frame_async, read_raw_frame_async, write_frame_async, write_raw_frame_async, FrameCodec,
};
pub use input::{MomentumPhase, PointerDevice, ScrollEvent, ScrollPhase};
pub use types::{
    protocol_version_mismatch_message, Button, DisplayInfo, FocusState, HostId, HostInfo, InputAvailability,
    JoinReply, Layout, MemberRejectReason, Message, ModifierLayout, Motion, Os, Placement, Platform,
    LayoutProfile, SpaceMember, SpaceOptions, SpaceState, TopologyDisplay, TopologyUpdate, MAX_FILE_DRAG_PICTURE_BYTES, PROTOCOL_VERSION,
};

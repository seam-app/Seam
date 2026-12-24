//! Pure, deterministic layout geometry, edge-crossing resolution, and Space-wide single-cursor
//! focus state machine for Seam.
//!
//! This crate has no OS or async dependencies.

pub mod cue;
pub mod feel;
pub mod file_drag;
pub mod focus;
pub mod layout;
pub mod hotkeys;
pub mod shortcuts;

pub use focus::{
    blocked_remainder, focus_precedes, merge_focus, next_wire_counter, wire_counter_valid,
    FocusAction, FocusSession, HeldInputs, PendingLocalEvent, ReceiverDirective, ReceiverTracker,
    ReleaseEvent, CROSSING_INWARD_CLEAR_PX, CROSSING_REVERSE_COOLDOWN_MS,
    FOCUS_TAKE_MOTION_THRESHOLD, FOCUS_TAKE_MOTION_WINDOW_MS, MAX_COUNTER_JUMP,
    handoff_echo_beacon, is_handoff_echo_beacon, is_jump_entry, jump_entry, platform_beacon, platform_from_beacon, JumpRefusal, Stay, StayNote, HANDOFF_CARRY_WINDOW_MS, MAX_HELD_KEYS_PER_PEER, MAX_PENDING_TAKE_EVENTS, MAX_RELAY_HOPS,
    MAX_WIRE_EPOCH,
};
pub use layout::{
    auto_layout, check_local_exit, check_local_exit_with_edge, find_display_at_host_point,
    host_bounds, host_display_set_matches, host_relative_arrangement_matches,
    host_relative_positions, is_host_arrangement_valid, layout_precedes, merge_layout,
    merge_space_options, migrate_v2_layout, move_display, move_display_group, move_host,
    resolve_exit, resolve_exit_with_deadzone, snap, snap_display, snap_display_with_threshold,
    snap_disconnected_hosts, snap_host_displays, snap_with_threshold, space_options_precedes, sync_host_displays,
    validate_layout, DisplayRef, Edge, LayoutError, LayoutWarning, Point, Rect, Target,
    ValidationReport, DEFAULT_CORNER_DEADZONE, DEFAULT_SNAP_DISTANCE, MAX_CANVAS_COORD,
    MAX_DISPLAY_DIM, MAX_LAYOUT_PLACEMENTS, MIN_HOST_EDGE_OVERLAP,
};
pub use seam_proto::{
    Button, DisplayInfo, FocusState, HostId, HostInfo, Layout, Message, ModifierLayout, Motion, Os,
    Placement, SpaceOptions,
};

pub mod availability;

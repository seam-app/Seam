//! How a Linux computer identifies itself to computers that were released before Linux existed.
//!
//! The types in `frozen_0_8_5` are copies of what Seam 0.8.5 compiled (`v0.8.5`,
//! `crates/seam-proto/src/types.rs`). They must never follow later changes: they stand for
//! installed copies that cannot change.

use seam_proto::{decode_message, encode_message, HostInfo, Message, Os, Platform, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

mod frozen_0_8_5 {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[allow(clippy::enum_variant_names)] // the names are the wire's, copied as they are
    pub enum Os {
        Windows,
        MacOs,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct DisplayInfo {
        pub id: u32,
        pub name: String,
        pub local_x: i32,
        pub local_y: i32,
        pub width: u32,
        pub height: u32,
        pub scale: f32,
        pub primary: bool,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct HostInfo {
        pub id: Uuid,
        pub name: String,
        pub os: Os,
        pub displays: Vec<DisplayInfo>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct SpaceMember {
        pub host_id: Uuid,
        pub name: String,
        pub os: Os,
        pub static_pub: [u8; 32],
        pub added_at: u64,
    }
}

/// What a later protocol could have written: the same shapes with a third system.
mod with_a_third_os {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[allow(clippy::enum_variant_names)] // the names are the wire's, copied as they are
    pub enum Os {
        Windows,
        MacOs,
        Linux,
    }

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
    pub struct HostInfo {
        pub id: Uuid,
        pub name: String,
        pub os: Os,
        pub displays: Vec<frozen_0_8_5::DisplayInfo>,
    }

    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    pub struct SpaceMember {
        pub host_id: Uuid,
        pub name: String,
        pub os: Os,
        pub static_pub: [u8; 32],
        pub added_at: u64,
    }
}

fn host(os: Os) -> HostInfo {
    HostInfo {
        id: Uuid::from_u128(7),
        name: "desk".into(),
        os,
        displays: Vec::new(),
    }
}

fn hello(os: Os) -> Message {
    Message::Hello {
        version: PROTOCOL_VERSION,
        host: host(os),
        udp_port: 24800,
        udp_nonce: [9; 32],
        space_state: None,
    }
}

#[test]
fn a_third_os_value_cannot_be_read_by_0_8_5() {
    let future_host = with_a_third_os::HostInfo {
        id: Uuid::from_u128(7),
        name: "desk".into(),
        os: with_a_third_os::Os::Linux,
        displays: Vec::new(),
    };
    let bytes = postcard::to_allocvec(&future_host).unwrap();
    assert!(
        postcard::from_bytes::<frozen_0_8_5::HostInfo>(&bytes).is_err(),
        "0.8.5 must not be handed a host with a third system: it cannot decode it"
    );

    let future_member = with_a_third_os::SpaceMember {
        host_id: Uuid::from_u128(7),
        name: "desk".into(),
        os: with_a_third_os::Os::Linux,
        static_pub: [3; 32],
        added_at: 1,
    };
    let bytes = postcard::to_allocvec(&future_member).unwrap();
    assert!(
        postcard::from_bytes::<frozen_0_8_5::SpaceMember>(&bytes).is_err(),
        "a member list with such a member is unreadable for every 0.8.5 member"
    );
}

/// The whole first message of a connection, as the released framing reads it: one byte tells
/// the system, and any value but the two known ones fails the frame, which ends the link.
#[test]
fn a_hello_with_a_third_os_fails_to_decode_as_a_whole() {
    let windows = encode_message(&hello(Os::Windows)).unwrap();
    let mac = encode_message(&hello(Os::MacOs)).unwrap();
    assert_eq!(windows.len(), mac.len());
    let differing: Vec<usize> = (0..windows.len()).filter(|&i| windows[i] != mac[i]).collect();
    assert_eq!(differing.len(), 1, "the system is one byte of the frame");
    let at = differing[0];
    assert_eq!((windows[at], mac[at]), (0, 1));

    let mut third = windows.clone();
    third[at] = 2;
    assert!(decode_message(&third).is_err());
    // The same bytes with a known value are fine: it is that byte alone.
    third[at] = 1;
    assert!(decode_message(&third).is_ok());
}

#[test]
fn what_a_linux_computer_sends_reads_as_windows_on_0_8_5() {
    assert_eq!(Platform::Linux.wire_os(), Os::Windows);
    let bytes = postcard::to_allocvec(&host(Platform::Linux.wire_os())).unwrap();
    let seen: frozen_0_8_5::HostInfo = postcard::from_bytes(&bytes).unwrap();
    assert_eq!(seen.os, frozen_0_8_5::Os::Windows);
    assert_eq!(seen.name, "desk");

    // And the hello of a Linux computer is byte for byte the hello of a Windows computer.
    assert_eq!(
        encode_message(&hello(Platform::Linux.wire_os())).unwrap(),
        encode_message(&hello(Os::Windows)).unwrap()
    );
}

#[test]
fn the_wire_value_of_the_two_older_systems_is_unchanged() {
    assert_eq!(Platform::Windows.wire_os(), Os::Windows);
    assert_eq!(Platform::MacOs.wire_os(), Os::MacOs);
    assert_eq!(Platform::from_wire(Os::Windows), Platform::Windows);
    assert_eq!(Platform::from_wire(Os::MacOs), Platform::MacOs);
    // postcard indexes, as released.
    assert_eq!(postcard::to_allocvec(&Os::Windows).unwrap(), [0]);
    assert_eq!(postcard::to_allocvec(&Os::MacOs).unwrap(), [1]);
}

/// `config.json` and the interface snapshot hold the system as text. What older versions wrote
/// for `Os` reads as `Platform`, so a saved peer list survives the update.
#[test]
fn platform_reads_the_text_older_versions_wrote_for_os() {
    for (os, platform) in [(Os::Windows, Platform::Windows), (Os::MacOs, Platform::MacOs)] {
        let text = serde_json::to_string(&os).unwrap();
        assert_eq!(serde_json::from_str::<Platform>(&text).unwrap(), platform);
        assert_eq!(serde_json::to_string(&platform).unwrap(), text);
    }
    assert_eq!(serde_json::to_string(&Platform::Linux).unwrap(), "\"Linux\"");
}

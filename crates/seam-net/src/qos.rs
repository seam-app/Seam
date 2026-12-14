//! QoS DSCP socket marking (`IP_TOS` / `IPV6_TCLASS`) and macOS Wi-Fi AWDL (`awdl0`) spike
//! detection.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use socket2::{SockRef, Socket};

/// Expedited Forwarding (EF, DSCP 46): lowest-latency queue for pointer/keyboard input & control.
pub const DSCP_EF: u8 = 46;

/// Assured Forwarding 41 (AF41, DSCP 34): real-time audio streaming (below input, above bulk).
pub const DSCP_AF41: u8 = 34;

/// Class Selector 1 (CS1, DSCP 8): lower-effort background class for bulk clipboard/file transfers.
pub const DSCP_CS1: u8 = 8;

/// What a socket carries, for operating systems that schedule by kind of traffic instead of by
/// DSCP. Bulk transfers are left at the default on purpose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceType {
    /// Pointer motion over UDP.
    Input,
    /// The ordered control stream: keys, buttons, focus.
    Control,
    /// Live audio.
    Audio,
}

impl ServiceType {
    /// The kind of traffic behind a DSCP class used on a UDP lane.
    pub fn for_udp_dscp(dscp: u8) -> Option<Self> {
        match dscp {
            DSCP_EF => Some(Self::Input),
            DSCP_AF41 => Some(Self::Audio),
            _ => None,
        }
    }

    /// The macOS `NET_SERVICE_TYPE_*` value from the public `<sys/socket.h>`: interactive
    /// voice (very low delay tolerance, small packets), signaling (low delay and loss
    /// tolerance, inelastic) and responsive audio/video.
    #[cfg(any(target_os = "macos", test))]
    const fn macos_net_service_type(self) -> i32 {
        match self {
            Self::Input => 4,   // NET_SERVICE_TYPE_VO
            Self::Control => 2, // NET_SERVICE_TYPE_SIG
            Self::Audio => 5,   // NET_SERVICE_TYPE_RV
        }
    }
}

/// Tell macOS what kind of traffic a socket carries (`SO_NET_SERVICE_TYPE`), which selects the
/// Wi-Fi access category of what this Mac sends. Best effort and a no-op elsewhere. It cannot
/// stop the radio from leaving its channel. `SEAM_SERVICE_TYPE=off` or `SEAM_DSCP=off` skips it.
///
/// Type-checked only: never run on a Mac.
pub fn set_socket_service_type(socket: &Socket, service: ServiceType) {
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        const SOL_SOCKET: core::ffi::c_int = 0xffff;
        const SO_NET_SERVICE_TYPE: core::ffi::c_int = 0x1116;
        extern "C" {
            fn setsockopt(
                socket: core::ffi::c_int,
                level: core::ffi::c_int,
                name: core::ffi::c_int,
                value: *const core::ffi::c_void,
                len: u32,
            ) -> core::ffi::c_int;
        }
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let enabled = *ENABLED.get_or_init(|| {
            !matches!(std::env::var("SEAM_SERVICE_TYPE").as_deref(), Ok("off" | "0"))
        });
        if !enabled || !dscp_enabled() {
            return;
        }
        let value: core::ffi::c_int = service.macos_net_service_type();
        // SAFETY: the socket owns a live descriptor and the option value is one C int.
        unsafe {
            setsockopt(
                socket.as_raw_fd(),
                SOL_SOCKET,
                SO_NET_SERVICE_TYPE,
                (&value as *const core::ffi::c_int).cast(),
                core::mem::size_of_val(&value) as u32,
            );
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (socket, service);
    }
}

/// Cache TTL for `detect_network_hints()` so frequent `Engine::snapshot()` calls don't repeatedly
/// walk OS interface tables.
const HINTS_CACHE_TTL: Duration = Duration::from_secs(5);

/// Convert a 6-bit DSCP value (`0..=63`) to an 8-bit IPv4 TOS / IPv6 Traffic Class byte (ECN = 0).
#[inline]
pub const fn dscp_to_tos(dscp: u8) -> u32 {
    ((dscp & 0x3F) as u32) << 2
}

/// Best-effort DSCP marking on a `socket2::Socket` via `IP_TOS` (IPv4) and `IPV6_TCLASS` (IPv6).
///
/// Silently ignored when the OS or privileges disallow it (e.g. Windows default policy ignores
/// `IP_TOS` without QWave/GPO, which is expected and safe).
pub fn set_socket_dscp(socket: &Socket, is_ipv6: bool, dscp: u8) {
    if !dscp_enabled() {
        return;
    }
    let tos = dscp_to_tos(dscp);
    if !is_ipv6 {
        let _ = socket.set_tos(tos);
        return;
    }

    // Dual-stack IPv6 sockets carry both IPv6 and IPv4-mapped traffic: set both best-effort.
    #[cfg(unix)]
    {
        let _ = socket.set_tclass_v6(tos);
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        const IPPROTO_IPV6: i32 = 41;
        const IPV6_TCLASS: i32 = 39;
        #[link(name = "ws2_32")]
        extern "system" {
            fn setsockopt(s: usize, level: i32, name: i32, value: *const u8, len: i32) -> i32;
        }
        // SAFETY: socket owns a live Winsock handle and the option points to a four-byte DWORD.
        unsafe {
            setsockopt(
                socket.as_raw_socket() as usize,
                IPPROTO_IPV6,
                IPV6_TCLASS,
                (&tos as *const u32).cast(),
                std::mem::size_of_val(&tos) as i32,
            );
        }
    }
    let _ = socket.set_tos(tos);
}

/// `SEAM_DSCP=off` leaves every socket unmarked. It exists to test on real hardware whether an
/// access point treats the marked classes worse than plain traffic.
fn dscp_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| !matches!(std::env::var("SEAM_DSCP").as_deref(), Ok("off" | "0")))
}

/// Best-effort DSCP marking on a borrowed `socket2::SockRef` (e.g. a `tokio::net::TcpStream`).
pub fn set_sock_ref_dscp(sock: &SockRef<'_>, is_ipv6: bool, dscp: u8) {
    set_socket_dscp(sock, is_ipv6, dscp);
}

/// Build the user-facing network hints list from detected conditions.
///
/// Currently emits `"awdl"` when macOS Apple Wireless Direct Link (`awdl0`) is active, which is a
/// common source of periodic 50–150 ms Wi-Fi latency spikes (AirDrop/Handoff/Sidecar).
pub fn collect_network_hints(awdl_active: bool) -> Vec<String> {
    let mut hints = Vec::new();
    if awdl_active {
        hints.push("awdl".to_string());
    }
    hints
}

/// Detect whether macOS AWDL (`awdl0`) interface is currently up and running without running any
/// privileged commands or spawning subprocesses. Always returns `false` on non-macOS platforms.
pub fn detect_awdl_active() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos_awdl_interface_up()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// Return cached user-facing network hints (refreshed at most once every 5 seconds).
pub fn detect_network_hints() -> Vec<String> {
    static CACHE: Mutex<Option<(Instant, Vec<String>)>> = Mutex::new(None);
    let now = Instant::now();
    if let Ok(guard) = CACHE.lock() {
        if let Some((at, ref hints)) = *guard {
            if now.saturating_duration_since(at) < HINTS_CACHE_TTL {
                return hints.clone();
            }
        }
    }
    let hints = collect_network_hints(detect_awdl_active());
    if let Ok(mut guard) = CACHE.lock() {
        *guard = Some((now, hints.clone()));
    }
    hints
}

#[cfg(any(target_os = "macos", test))]
fn is_awdl_up(name: &[u8], flags: u32) -> bool {
    const IFF_UP: u32 = 0x1; // <net/if.h>
    name == b"awdl0" && flags & IFF_UP != 0
}

/// The packets the Mac has sent on `awdl0` since boot (a 32-bit counter that wraps), or `None`
/// on other systems and when the interface cannot be read. It rises while an AWDL session
/// runs: on the measured Mac it rose within 0.9 s of the start of 27 sessions of 27, and in 22
/// of 308 seconds outside sessions. One `getifaddrs` call: no root, no permission, no prompt.
///
/// Type-checked only: never run on a Mac.
pub fn awdl_tx_packets() -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        macos_awdl_interface().and_then(|(_, sent)| sent)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(target_os = "macos")]
fn macos_awdl_interface_up() -> bool {
    macos_awdl_interface().is_some_and(|(up, _)| up)
}

/// Where `ifi_opackets` lies in the `struct if_data` of `<net/if_var.h>`: eight one-byte
/// fields, then 32-bit `mtu`, `metric`, `baudrate`, `ipackets`, `ierrors`, `opackets`.
#[cfg(any(target_os = "macos", test))]
const IF_DATA_OPACKETS_OFFSET: usize = 8 + 5 * 4;

/// Read `ifi_opackets` from the bytes of a `struct if_data`.
#[cfg(any(target_os = "macos", test))]
fn if_data_opackets(data: &[u8]) -> Option<u32> {
    let bytes = data.get(IF_DATA_OPACKETS_OFFSET..IF_DATA_OPACKETS_OFFSET + 4)?;
    Some(u32::from_ne_bytes(bytes.try_into().ok()?))
}

/// Whether `awdl0` is up, and its sent-packet counter when the link-level entry carries one.
#[cfg(target_os = "macos")]
fn macos_awdl_interface() -> Option<(bool, Option<u32>)> {
    use core::ffi::{c_char, c_int, c_uint, c_void, CStr};

    #[repr(C)]
    struct IfAddrs {
        ifa_next: *mut IfAddrs,
        ifa_name: *mut c_char,
        ifa_flags: c_uint,
        ifa_addr: *mut SockAddr,
        ifa_netmask: *mut c_void,
        ifa_dstaddr: *mut c_void,
        ifa_data: *mut c_void,
    }

    /// The head of every BSD socket address.
    #[repr(C)]
    struct SockAddr {
        sa_len: u8,
        sa_family: u8,
    }

    const AF_LINK: u8 = 18; // <sys/socket.h>
    /// `sizeof(struct if_data)` is 96; only the first 32 bytes are read.
    const IF_DATA_READ: usize = IF_DATA_OPACKETS_OFFSET + 4;

    extern "C" {
        fn getifaddrs(ifap: *mut *mut IfAddrs) -> c_int;
        fn freeifaddrs(ifa: *mut IfAddrs);
    }

    let mut head: *mut IfAddrs = core::ptr::null_mut();
    // SAFETY: `getifaddrs` writes a valid linked-list head pointer to `head` when returning 0,
    // which we always release via `freeifaddrs` before returning.
    let rc = unsafe { getifaddrs(&mut head) };
    if rc != 0 || head.is_null() {
        return None;
    }

    let mut found: Option<(bool, Option<u32>)> = None;
    let mut cur = head;
    while !cur.is_null() {
        // SAFETY: `cur` is a non-null node in the linked list returned by `getifaddrs`.
        let node = unsafe { &*cur };
        cur = node.ifa_next;
        if node.ifa_name.is_null() {
            continue;
        }
        // SAFETY: `ifa_name` is a NUL-terminated C string owned by the `getifaddrs` list.
        let name = unsafe { CStr::from_ptr(node.ifa_name) };
        if name.to_bytes() != b"awdl0" {
            continue;
        }
        let up = is_awdl_up(name.to_bytes(), node.ifa_flags);
        // Only the link-level entry of an interface has `ifa_data`, a `struct if_data`.
        // SAFETY: a non-null `ifa_addr` points to a socket address of at least two bytes.
        let link_level = !node.ifa_addr.is_null() && unsafe { (*node.ifa_addr).sa_family } == AF_LINK;
        let sent = if link_level && !node.ifa_data.is_null() {
            let mut data = [0u8; IF_DATA_READ];
            // SAFETY: for an `AF_LINK` entry `ifa_data` points to a `struct if_data` of 96
            // bytes owned by the list; 32 of them are copied out, with no alignment assumed.
            unsafe {
                core::ptr::copy_nonoverlapping(node.ifa_data.cast::<u8>(), data.as_mut_ptr(), IF_DATA_READ);
            }
            if_data_opackets(&data)
        } else {
            None
        };
        let entry = found.get_or_insert((false, None));
        entry.0 |= up;
        entry.1 = entry.1.or(sent);
    }

    // SAFETY: `head` was allocated by `getifaddrs` above.
    unsafe { freeifaddrs(head) };
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dscp_to_tos_encodes_upper_six_bits() {
        assert_eq!(dscp_to_tos(DSCP_EF), 46 << 2);
        assert_eq!(dscp_to_tos(DSCP_AF41), 34 << 2);
        assert_eq!(dscp_to_tos(DSCP_CS1), 8 << 2);
        assert_eq!(dscp_to_tos(0), 0);
    }

    #[test]
    fn service_types_follow_the_lanes_and_leave_bulk_alone() {
        assert_eq!(ServiceType::for_udp_dscp(DSCP_EF), Some(ServiceType::Input));
        assert_eq!(ServiceType::for_udp_dscp(DSCP_AF41), Some(ServiceType::Audio));
        assert_eq!(ServiceType::for_udp_dscp(DSCP_CS1), None);
        // NET_SERVICE_TYPE_VO, _SIG and _RV in the macOS SDK header.
        assert_eq!(ServiceType::Input.macos_net_service_type(), 4);
        assert_eq!(ServiceType::Control.macos_net_service_type(), 2);
        assert_eq!(ServiceType::Audio.macos_net_service_type(), 5);
        let sock = Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )
        .unwrap();
        set_socket_service_type(&sock, ServiceType::Input);
    }

    #[test]
    fn collect_network_hints_reports_awdl_flag() {
        assert!(is_awdl_up(b"awdl0", 1));
        assert!(!is_awdl_up(b"awdl0", 0x40));
        assert!(!is_awdl_up(b"en0", 1));
        assert!(collect_network_hints(false).is_empty());
        assert_eq!(collect_network_hints(true), vec!["awdl".to_string()]);
    }

    #[test]
    fn the_sent_packet_counter_is_read_from_its_place_in_if_data() {
        // A `struct if_data` as macOS lays it out: type, lengths and quotas in eight bytes,
        // then mtu, metric, baudrate, ipackets, ierrors, opackets.
        let mut data = vec![0u8; 96];
        for (field, value) in [1484u32, 0, 0, 7, 0, 123_456, 9].into_iter().enumerate() {
            data[8 + field * 4..12 + field * 4].copy_from_slice(&value.to_ne_bytes());
        }
        assert_eq!(if_data_opackets(&data), Some(123_456));
        assert_eq!(if_data_opackets(&data[..30]), None);
        // Other systems have no such interface to read.
        #[cfg(not(target_os = "macos"))]
        assert_eq!(awdl_tx_packets(), None);
    }

    #[test]
    fn set_socket_dscp_is_best_effort_and_never_panics() {
        let sock = Socket::new(
            socket2::Domain::IPV4,
            socket2::Type::DGRAM,
            Some(socket2::Protocol::UDP),
        )
        .unwrap();
        set_socket_dscp(&sock, false, DSCP_EF);
        set_socket_dscp(&sock, false, DSCP_AF41);
        set_socket_dscp(&sock, false, DSCP_CS1);
    }
}

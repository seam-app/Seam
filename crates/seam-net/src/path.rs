//! Coarse classes for the numeric log and optional next-dial preference.
//! Opaque endpoints stay in memory and never participate in formatting.
use crate::gauges::Sample;
use std::collections::VecDeque;
use std::net::IpAddr;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Endpoints {
    local: Option<(IpAddr, u32)>,
    remote: Option<IpAddr>,
    connected: Option<Instant>,
    udp: bool,
}

impl std::fmt::Debug for Endpoints {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Endpoints")
    }
}

impl Endpoints {
    pub(crate) fn new(
        local: Option<(IpAddr, u32)>,
        remote: IpAddr,
        connected: Instant,
        udp: bool,
    ) -> Self {
        Self {
            local: local.map(|(ip, scope)| (ip.to_canonical(), scope)),
            remote: Some(remote.to_canonical()),
            connected: Some(connected),
            udp,
        }
    }
}

// Codes describe address ranges only. "Global" means global
// unicast address space, not proof of Internet reachability or a direct path.
fn classify(remote: IpAddr, local: Option<(IpAddr, u8)>) -> i64 {
    match remote.to_canonical() {
        a if a.is_loopback() => 8,
        IpAddr::V4(v) if v.is_private() => {
            let Some((IpAddr::V4(own), prefix @ 1..=32)) = local else {
                return 3;
            };
            let mask = u32::MAX << (32 - prefix);
            if (u32::from(v) ^ u32::from(own)) & mask == 0 {
                1
            } else {
                2
            }
        }
        IpAddr::V4(v) if v.is_link_local() => 4,
        IpAddr::V4(v) => match v.octets() {
            [100, 64..=127, ..] => 5,
            [0 | 224..=255, ..] | [198, 18..=19, ..] | [192, 0, 0, _] | [192, 88, 99, _] => 9,
            _ if v.is_documentation() => 9,
            _ => 7,
        },
        IpAddr::V6(v) => match v.segments() {
            [0xfe80..=0xfebf, ..] => 4,
            [0xfc00..=0xfdff, ..] => 6,
            [0x2001, 0xdb8, ..] | [0x3fff, 0..=0xfff, ..] => 9,
            [0x2000..=0x3fff, ..] => 7,
            _ => 9,
        },
    }
}

#[cfg(any(test, not(target_os = "macos")))]
fn unique<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let one = items.next()?;
    items.next().is_none().then_some(one)
}

fn owns((ip, scope): (IpAddr, u32), candidate: IpAddr, index: Option<u32>) -> bool {
    ip == candidate.to_canonical()
        && (!matches!(ip, IpAddr::V6(v) if v.is_unicast_link_local())
            || (scope != 0 && index == Some(scope)))
}

#[cfg(any(target_os = "macos", test))]
fn apple_kind(name: &str) -> i64 {
    for (prefix, kind) in [
        ("en", 5),
        ("utun", 3),
        ("ipsec", 3),
        ("tun", 3),
        ("tap", 3),
        ("ppp", 3),
        ("awdl", 6),
        ("llw", 6),
        ("bridge", 7),
        ("lo", 4),
    ] {
        if name
            .strip_prefix(prefix)
            .is_some_and(|tail| !tail.is_empty() && tail.bytes().all(|c| c.is_ascii_digit()))
        {
            return kind;
        }
    }
    8
}

#[cfg(any(target_os = "macos", test))]
fn apple_mask_prefix(mask: &[u8]) -> u8 {
    // Darwin's sockaddr_in has four bytes before sin_addr. Netmasks omit trailing
    // zero bytes and need not carry the address family. The caller bounds by sa_len.
    let mut padded = [0_u8; 16];
    let len = mask.len().min(padded.len());
    padded[..len].copy_from_slice(&mask[..len]);
    let bits = u32::from_be_bytes(padded[4..8].try_into().unwrap());
    if bits.leading_ones() == bits.count_ones() { bits.leading_ones() as u8 } else { 0 }
}

#[cfg(target_os = "macos")]
mod apple;
#[cfg(target_os = "macos")]
use apple::owner;

#[cfg(not(target_os = "macos"))]
fn owner(endpoint: (IpAddr, u32)) -> (u8, i64) {
    let (local, _scope) = endpoint;
    // if-addrs omits link-local IPv6 by default. On Windows the local
    // socket's zone for this scope is the owning interface index.
    #[cfg(windows)]
    if matches!(local, IpAddr::V6(v) if v.is_unicast_link_local()) {
        return (
            0,
            if _scope == 0 {
                -1
            } else {
                interface_kind(_scope)
            },
        );
    }
    if local.is_loopback() {
        return (0, 4);
    }
    let Ok(all) = if_addrs::get_if_addrs() else {
        return (0, -1);
    };
    let Some(iface) = unique(all.into_iter().filter(|a| owns(endpoint, a.ip(), a.index))) else {
        return (0, -1);
    };
    let prefix = match iface.addr {
        // Windows supplies OnLinkPrefixLength for this unicast address.
        #[cfg(windows)]
        if_addrs::IfAddr::V4(v) => v.prefixlen,
        #[cfg(not(windows))]
        if_addrs::IfAddr::V4(v)
            if u32::from(v.netmask).leading_ones() == u32::from(v.prefixlen) =>
        {
            v.prefixlen
        }
        _ => 0,
    };
    #[cfg(windows)]
    let kind = iface.index.map_or(-1, interface_kind);
    #[cfg(not(windows))]
    let kind = -1;
    (prefix, kind)
}

#[cfg(windows)]
fn interface_kind(index: u32) -> i64 {
    use windows_sys::Win32::NetworkManagement::IpHelper::*;
    let mut row = MIB_IF_ROW2 {
        InterfaceIndex: index,
        ..Default::default()
    };
    // SAFETY: one initialized, writable row. Only its type and hardware
    // flag are inspected, and only after the OS reports success.
    if unsafe { GetIfEntry2(&mut row) } != 0 {
        return -1;
    }
    match row.Type {
        IF_TYPE_SOFTWARE_LOOPBACK => 4,
        209 => 7, // IANA ifType bridge
        IF_TYPE_TUNNEL | IF_TYPE_PPP => 3,
        _ if row.InterfaceAndOperStatusFlags._bitfield & 1 == 0 => 3,
        IF_TYPE_ETHERNET_CSMACD => 1,
        IF_TYPE_IEEE80211 => 2,
        _ => 8,
    }
}

/// Only the optional disconnected dialler inspects a candidate's route.
/// A private prefix on a virtual interface never qualifies as a direct LAN.
pub(crate) struct DialRoute {
    pub(crate) source: IpAddr,
    pub(crate) direct: bool,
    pub(crate) tunnel: bool,
}

impl DialRoute {
    pub(crate) fn new(source: IpAddr, kind: i64, same_subnet: bool) -> Self {
        Self {
            source,
            direct: same_subnet && matches!(kind, 1 | 2 | 5),
            tunnel: kind == 3,
        }
    }
}

pub(crate) fn dial_route(addr: std::net::SocketAddr) -> Option<DialRoute> {
    use std::net::{Ipv4Addr, Ipv6Addr, UdpSocket};
    // Ask the OS for its source without transmitting a datagram. If the
    // owner or IPv4 mask cannot be identified, retain the old preference.
    let any = if addr.is_ipv4() {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    } else {
        IpAddr::V6(Ipv6Addr::UNSPECIFIED)
    };
    let socket = UdpSocket::bind((any, 0)).ok()?;
    socket.connect(addr).ok()?;
    let local = socket.local_addr().ok()?;
    let source = local.ip().to_canonical();
    let scope = match local {
        std::net::SocketAddr::V6(v) => v.scope_id(),
        _ => 0,
    };
    let (prefix, kind) = owner((source, scope));
    let same_subnet = classify(addr.ip(), Some((source, prefix))) == 1;
    Some(DialRoute::new(source, kind, same_subnet))
}

struct Record {
    conn: u64,
    endpoints: Endpoints,
    checked: Instant,
    prefix: u8,
    kind: i64,
    last_known: i64,
    changes: i64,
}

/// Owned by the log writer. Never enumerate interfaces in a packet callback.
#[derive(Default)]
pub struct PathCache(VecDeque<Record>);

impl PathCache {
    pub fn enrich(&mut self, conn: u64, ep: Endpoints, out: &mut Sample) {
        self.observe(conn, ep, out, Instant::now(), owner);
    }

    fn observe(
        &mut self,
        conn: u64,
        ep: Endpoints,
        out: &mut Sample,
        now: Instant,
        lookup: impl FnOnce((IpAddr, u32)) -> (u8, i64),
    ) {
        let Some(remote) = ep.remote else { return };
        let previous = self
            .0
            .iter()
            .position(|r| r.conn == conn && r.endpoints.connected == ep.connected)
            .and_then(|i| self.0.remove(i));
        let first = previous.is_none();
        let mut r = previous.unwrap_or(Record {
            conn,
            endpoints: ep,
            checked: now,
            prefix: 0,
            kind: -1,
            last_known: -1,
            changes: 0,
        });
        let moved = (ep.local, ep.remote) != (r.endpoints.local, r.endpoints.remote);
        if first || moved || now.duration_since(r.checked) >= Duration::from_secs(30) {
            let (prefix, kind) = ep.local.map_or((0, -1), lookup);
            if moved || (kind >= 0 && r.last_known >= 0 && r.last_known != kind) {
                r.changes += 1;
            }
            if kind >= 0 || moved {
                r.last_known = kind;
            }
            r.checked = now;
            r.endpoints = ep;
            r.prefix = prefix;
            r.kind = kind;
        }
        out.tcp_kind = classify(remote, ep.local.map(|(ip, _)| (ip, r.prefix)));
        // The primary input target is the normalized TCP peer IP. Learning
        // a return port never changes that IP. Extra test paths are separate.
        out.udp_kind = if ep.udp { out.tcp_kind } else { -1 };
        out.if_kind = r.kind;
        out.path_changes = r.changes;
        if self.0.len() >= crate::MAX_SPACE_MEMBERS {
            self.0.pop_front();
        }
        self.0.push_back(r);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn v4(n: u32) -> IpAddr {
        Ipv4Addr::from(n).into()
    }

    #[test]
    fn gauge_apple_trimmed_masks_use_only_the_declared_bytes() {
        assert_eq!(apple_mask_prefix(&[]), 0);
        for (len, expected) in [(0, 0), (4, 0), (5, 8), (6, 16), (7, 24), (8, 32), (16, 32)] {
            let mut bytes = [255; 16];
            bytes[0] = len as u8;
            bytes[1] = 0; // The mask need not repeat the address family.
            assert_eq!(apple_mask_prefix(&bytes[..len]), expected);
        }
        assert_eq!(apple_mask_prefix(&[7, 0, 0, 0, 255, 0, 255]), 0);
        assert_eq!(apple_mask_prefix(&[8, 0, 0, 0, 255, 255, 255, 128]), 25);
    }

    #[test]
    fn gauge_apple_prefix_requires_exactly_a_prefix_and_decimal_suffix() {
        for (prefix, expected) in [
            ("en", 5),
            ("utun", 3),
            ("ipsec", 3),
            ("tun", 3),
            ("tap", 3),
            ("ppp", 3),
            ("awdl", 6),
            ("llw", 6),
            ("bridge", 7),
            ("lo", 4),
        ] {
            for suffix in ["0", "12", "004"] {
                assert_eq!(apple_kind(&format!("{prefix}{suffix}")), expected);
            }
            for suffix in ["", "-1", " 0", "0x", "x", "１"] {
                assert_eq!(apple_kind(&format!("{prefix}{suffix}")), 8);
            }
        }
        for name in ["eth0", "xutun0", "EN1", ""] {
            assert_eq!(apple_kind(name), 8);
        }
    }

    #[test]
    fn gauge_scoped_v6_requires_both_ip_and_interface_index() {
        let a = IpAddr::V6(std::net::Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1));
        let b = IpAddr::V6(std::net::Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 2));
        assert!(owns((a, 4), a, Some(4)));
        assert!(!owns((a, 4), a, Some(3)));
        assert!(!owns((a, 4), b, Some(4)));
        assert!(!owns((a, 4), a, None));
        assert!(!owns((a, 0), a, Some(4)));
        assert!(owns(
            (v4(1), 0),
            Ipv4Addr::from(1u32).to_ipv6_mapped().into(),
            None
        ));
    }

    #[test]
    fn gauge_path_edges_and_mapped_v4() {
        for (lo, hi, code) in [
            (0x0a000000, 0x0affffff, 3),
            (0xac100000, 0xac1fffff, 3),
            (0xc0a80000, 0xc0a8ffff, 3),
            (0xa9fe0000, 0xa9feffff, 4),
            (0x64400000, 0x647fffff, 5),
            (0x7f000000, 0x7fffffff, 8),
        ] {
            for ip in [lo, hi] {
                assert_eq!(classify(v4(ip), None), code);
                assert_eq!(
                    classify(Ipv4Addr::from(ip).to_ipv6_mapped().into(), None),
                    code
                );
            }
            for ip in [lo - 1, hi + 1] {
                assert_ne!(classify(v4(ip), None), code);
            }
        }
        for (bits, code) in [
            (0xfbff, 9),
            (0xfc00, 6),
            (0xfdff, 6),
            (0xfe00, 9),
            (0xfe7f, 9),
            (0xfe80, 4),
            (0xfebf, 4),
            (0xfec0, 9),
            (0x1fff, 9),
            (0x2000, 7),
            (0x3fff, 9),
            (0x4000, 9),
        ] {
            assert_eq!(
                classify(
                    std::net::Ipv6Addr::new(bits, 0, 0, 0, 0, 0, 0, 1).into(),
                    None
                ),
                code
            );
        }
        for (second, code) in [(0x0fff, 9), (0x1000, 7), (0xffff, 7)] {
            assert_eq!(
                classify(
                    std::net::Ipv6Addr::new(0x3fff, second, 0, 0, 0, 0, 0, 1).into(),
                    None
                ),
                code
            );
        }
        assert_eq!(classify(std::net::Ipv6Addr::LOCALHOST.into(), None), 8);
        assert_eq!(classify(v4(0), None), 9);
        assert_eq!(classify(v4(0x08000001), None), 7);
        assert_eq!(classify(v4(0xe0000001), None), 9);
    }

    #[test]
    fn gauge_path_uses_only_the_unique_owner_and_its_mask() {
        let a = v4(0x0a000001);
        let b = v4(0x0a000002);
        let remote = v4(0x0a0000fe);
        let select = |ips: &[(IpAddr, u8)]| {
            let entry = unique(ips.iter().filter(|(ip, _)| *ip == b));
            classify(remote, entry.copied())
        };
        assert_eq!(select(&[(a, 24), (b, 25)]), 2);
        assert_eq!(select(&[(a, 25), (b, 24)]), 1);
        assert_eq!(select(&[(a, 24)]), 3);
        assert_eq!(select(&[(b, 0)]), 3);
        assert_eq!(select(&[(b, 33)]), 3);
        assert_eq!(select(&[(b, 24), (b, 24)]), 3);
    }

    #[test]
    fn gauge_path_changes_exclude_a_new_connection() {
        let now = Instant::now();
        let mut ep = Endpoints::new(Some((v4(0x0a000001), 0)), v4(0x0a000002), now, false);
        assert_eq!(format!("{ep:?}"), "Endpoints");
        let mut cache = PathCache::default();
        let mut s = Sample::default();
        let mut check = |conn, ep, sec, kind, expected| {
            cache.observe(conn, ep, &mut s, now + Duration::from_secs(sec), |_| {
                (24, kind)
            });
            assert_eq!(
                (s.tcp_kind, s.udp_kind, s.if_kind, s.path_changes),
                expected
            );
        };
        check(1, ep, 0, 1, (1, -1, 1, 0));
        ep.udp = true;
        check(1, ep, 1, 2, (1, 1, 1, 0));
        check(1, ep, 31, 2, (1, 1, 2, 1));
        ep.local = Some((v4(0x0a000101), 0));
        check(1, ep, 32, 2, (2, 2, 2, 2));
        ep.remote = Some(v4(0x64400001));
        check(1, ep, 33, 2, (5, 5, 2, 3));
        check(2, ep, 34, 3, (5, 5, 3, 0));
    }
}

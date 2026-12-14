//! Several network paths for input at once. A prototype, off unless `SEAM_MULTIPATH=1`.
//!
//! Two computers can often reach each other over more than one pair of interfaces: Wi-Fi and
//! Ethernet, a USB-C or Thunderbolt cable network, a second Wi-Fi band. A radio that leaves its
//! channel holds everything sent over it; a cable next to it does not. With this switch on:
//!
//! - Each side tells the other its further addresses in an authenticated datagram
//!   (`PathOffer`), probes the addresses it was told (`PathProbe`) and counts an address as a
//!   live path while the peer keeps answering (`PathEcho`).
//! - Every motion datagram is sent, byte for byte, to the usual address and to every live
//!   path. The copies carry the same sequence number, so the replay window that already
//!   protects the lane keeps the first one and drops the rest.
//! - Keys, buttons and scroll keep going over the TCP stream and are also sent as numbered
//!   datagrams over every path, each carrying the two events before it ([`ReliableTx`]). The
//!   receiver applies whichever copy comes first, once and in order ([`ReliableRx`]).
//!
//! The new behaviour needs both sides. A node with the switch on says so in a bench ping with
//! a reserved number ([`PATH_HELLO`]): a datagram every released version understands, answers
//! with a pong and otherwise ignores. Only a node with the switch on recognises the number,
//! and only after hearing it does a node send any of the new datagram kinds. So an older
//! peer, or one with the switch off, never sees a datagram it does not know, is never sent
//! anything twice, and gets its keys over the stream alone, as before.
//!
//! The same session keys protect every path. A path is only ever an address to send the same
//! authenticated datagrams to; it cannot be weaker than the first one.

use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use seam_proto::{InputAvailability, Message};

/// Further paths kept per peer, besides the address the connection was made to.
pub const MAX_PATHS: usize = 4;
/// How often each offered address is probed.
pub(crate) const PROBE_INTERVAL: Duration = Duration::from_millis(250);
/// A path stays live this long after its last answer: four probes.
pub(crate) const PATH_LIVE_FOR: Duration = Duration::from_millis(1000);
/// How often the list of local addresses is sent again. Datagrams can be lost.
pub(crate) const OFFER_INTERVAL: Duration = Duration::from_secs(2);
/// A peer's list may gain addresses at most this often (SEAM-09-04). An honest peer offers
/// every [`OFFER_INTERVAL`]; without the limit a member could walk this computer's probes
/// across addresses and ports as fast as it can send offers.
pub(crate) const OFFER_GROW_INTERVAL: Duration = Duration::from_secs(1);
/// The bench ping number that means "this node runs multipath" ("SEAMPATH"). Real bench
/// sessions count up from zero and never reach it.
pub(crate) const PATH_HELLO: u64 = 0x5345_414D_5041_5448;
/// How often the hello is repeated until the peer has said the same.
pub(crate) const HELLO_INTERVAL: Duration = Duration::from_secs(2);
/// The first hellos of a connection come this close together.
const QUICK_HELLO_INTERVAL: Duration = Duration::from_millis(200);
const QUICK_HELLOS: u32 = 5;
/// Events in one key datagram: the new one and the two before it.
pub(crate) const RELIABLE_EVENTS_PER_DATAGRAM: usize = 3;
/// Longest encoded event that still travels as a datagram. Larger ones use the stream only.
pub(crate) const MAX_RELIABLE_EVENT: usize = 72;

/// The multipath switch of one node.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MultipathConfig {
    /// `None` follows the `SEAM_MULTIPATH` environment variable (off unless `1` or `on`).
    pub enabled: Option<bool>,
    /// Tests and benches: announce exactly this address as the only further path, instead of
    /// the addresses of the local interfaces.
    pub announce: Option<SocketAddr>,
}

impl MultipathConfig {
    pub fn is_enabled(self) -> bool {
        self.enabled.unwrap_or_else(|| {
            std::env::var("SEAM_MULTIPATH")
                .is_ok_and(|v| matches!(v.trim(), "1" | "on" | "true"))
        })
    }
}

/// Whether `ip` is an address of a local network: private or link-local IPv4, or unique
/// local IPv6 (SEAM-09-03). A further path is a second cable or radio between two computers
/// that stand next to each other. Public addresses and the shared range that overlay
/// networks use (`100.64.0.0/10`) are never offered, and an offered one is never probed, so
/// the prototype neither tells peers a computer's public or overlay address nor sends
/// anything off the local network on a peer's word.
pub(crate) fn is_local_network_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.is_private() || v4.is_link_local(),
            None => (v6.segments()[0] & 0xfe00) == 0xfc00,
        },
    }
}

fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback()),
    }
}

/// Whether an address a peer offered may be probed (SEAM-09-03): a local-network address, or
/// a loopback one when the peer itself is on loopback (tests and benches on one computer).
/// A remote peer that offers loopback would aim this computer's probes at its own services.
pub(crate) fn offered_addr_allowed(addr: SocketAddr, peer_ip: IpAddr) -> bool {
    if is_loopback_ip(addr.ip()) {
        is_loopback_ip(peer_ip)
    } else {
        is_local_network_ip(addr.ip())
    }
}

/// Addresses of this computer that a peer could also reach it at, with the UDP port it
/// listens on. Loopback, tunnels, Apple's peer-to-peer interfaces and IPv6 link-local
/// addresses (which need a scope the peer does not have) are left out.
pub(crate) fn local_path_addrs(udp_port: u16) -> Vec<SocketAddr> {
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };
    let mut addrs: Vec<SocketAddr> = interfaces
        .into_iter()
        .filter(|i| !i.is_loopback())
        .filter(|i| {
            !["awdl", "llw", "utun", "tun", "tap"]
                .iter()
                .any(|prefix| i.name.starts_with(prefix))
        })
        .map(|i| i.ip())
        .filter(|ip| match ip {
            IpAddr::V4(v4) => !v4.is_unspecified() && !v4.is_multicast() && !v4.is_broadcast(),
            IpAddr::V6(v6) => {
                !v6.is_unspecified() && !v6.is_multicast() && (v6.segments()[0] & 0xffc0) != 0xfe80
            }
        })
        .filter(|ip| is_local_network_ip(*ip))
        .map(|ip| SocketAddr::new(ip, udp_port))
        .collect();
    // IPv4 first: a directly cabled pair usually has only link-local IPv4 in common.
    addrs.sort_by_key(|a| (a.is_ipv6(), *a));
    addrs.dedup();
    addrs.truncate(MAX_PATHS);
    addrs
}

/// `[count][family 4|6][address][port LE]...`
pub(crate) fn encode_offer(addrs: &[SocketAddr], out: &mut Vec<u8>) {
    let addrs = &addrs[..addrs.len().min(MAX_PATHS)];
    out.push(addrs.len() as u8);
    for addr in addrs {
        match addr.ip() {
            IpAddr::V4(v4) => {
                out.push(4);
                out.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                out.push(6);
                out.extend_from_slice(&v6.octets());
            }
        }
        out.extend_from_slice(&addr.port().to_le_bytes());
    }
}

pub(crate) fn decode_offer(mut bytes: &[u8]) -> Option<Vec<SocketAddr>> {
    let (&count, rest) = bytes.split_first()?;
    bytes = rest;
    if usize::from(count) > MAX_PATHS {
        return None;
    }
    let mut addrs = Vec::with_capacity(count.into());
    for _ in 0..count {
        let (&family, rest) = bytes.split_first()?;
        let ip_len = match family {
            4 => 4,
            6 => 16,
            _ => return None,
        };
        if rest.len() < ip_len + 2 {
            return None;
        }
        let ip = if family == 4 {
            IpAddr::V4(Ipv4Addr::from(<[u8; 4]>::try_from(&rest[..4]).ok()?))
        } else {
            IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(&rest[..16]).ok()?))
        };
        let port = u16::from_le_bytes([rest[ip_len], rest[ip_len + 1]]);
        addrs.push(SocketAddr::new(ip, port));
        bytes = &rest[ip_len + 2..];
    }
    bytes.is_empty().then_some(addrs)
}

struct Candidate {
    addr: SocketAddr,
    token: u64,
    last_probe: Option<Instant>,
    last_echo: Option<Instant>,
}

/// The further addresses of one peer and what is known about each.
#[derive(Default)]
pub(crate) struct PathSet {
    candidates: Vec<Candidate>,
    /// The peer has said that it runs multipath too.
    peer_capable: bool,
    last_hello: Option<Instant>,
    hellos: u32,
    last_offer: Option<Instant>,
    /// When the peer's list last gained an address.
    last_grown: Option<Instant>,
}

impl PathSet {
    pub fn is_peer_capable(&self) -> bool {
        self.peer_capable
    }

    /// The peer sent the hello, or one of the datagram kinds only a multipath node sends.
    pub fn peer_is_capable(&mut self) {
        self.peer_capable = true;
    }

    /// Whether to say (again) that this node runs multipath: until the peer has said so too.
    pub fn hello_due(&mut self, now: Instant) -> bool {
        // The first few go out quickly: the very first may leave before the peer can hear it.
        let every = if self.hellos < QUICK_HELLOS { QUICK_HELLO_INTERVAL } else { HELLO_INTERVAL };
        let due = !self.peer_capable
            && self.last_hello.is_none_or(|at| now.saturating_duration_since(at) >= every);
        if due {
            self.last_hello = Some(now);
            self.hellos = self.hellos.saturating_add(1);
        }
        due
    }

    /// Whether it is time to tell the peer our addresses again. Never before its hello.
    pub fn offer_due(&mut self, now: Instant) -> bool {
        let due = self.peer_capable
            && self
                .last_offer
                .is_none_or(|at| now.saturating_duration_since(at) >= OFFER_INTERVAL);
        if due {
            self.last_offer = Some(now);
        }
        due
    }

    /// The peer's list replaces the old one. What is known about an address that stays is kept.
    /// New addresses are taken at most once per [`OFFER_GROW_INTERVAL`]; an offer that comes
    /// sooner still removes what it no longer lists.
    pub fn set_candidates(&mut self, addrs: &[SocketAddr], primary: Option<SocketAddr>, now: Instant) {
        self.candidates.retain(|c| addrs.contains(&c.addr) && Some(c.addr) != primary);
        let grows = addrs.iter().any(|a| Some(*a) != primary && !self.is_candidate(*a));
        if !grows {
            return;
        }
        if self
            .last_grown
            .is_some_and(|at| now.saturating_duration_since(at) < OFFER_GROW_INTERVAL)
        {
            return;
        }
        self.last_grown = Some(now);
        for &addr in addrs {
            if Some(addr) == primary
                || self.candidates.len() >= MAX_PATHS
                || self.candidates.iter().any(|c| c.addr == addr)
            {
                continue;
            }
            self.candidates.push(Candidate {
                addr,
                token: rand::random(),
                last_probe: None,
                last_echo: None,
            });
        }
    }

    pub fn is_candidate(&self, addr: SocketAddr) -> bool {
        self.candidates.iter().any(|c| c.addr == addr)
    }

    /// Addresses to probe now, each with the token its answer must carry.
    pub fn probes_due(&mut self, now: Instant, out: &mut Vec<(SocketAddr, u64)>) {
        for c in &mut self.candidates {
            if c.last_probe
                .is_none_or(|at| now.saturating_duration_since(at) >= PROBE_INTERVAL)
            {
                c.last_probe = Some(now);
                out.push((c.addr, c.token));
            }
        }
    }

    /// The peer answered the probe that carried `token`.
    pub fn echoed(&mut self, token: u64, now: Instant) -> bool {
        match self.candidates.iter_mut().find(|c| c.token == token) {
            Some(c) => {
                c.last_echo = Some(now);
                true
            }
            None => false,
        }
    }

    /// Paths that answered a probe within [`PATH_LIVE_FOR`].
    pub fn live(&self, now: Instant, out: &mut Vec<SocketAddr>) {
        out.extend(
            self.candidates
                .iter()
                .filter(|c| {
                    c.last_echo
                        .is_some_and(|at| now.saturating_duration_since(at) < PATH_LIVE_FOR)
                })
                .map(|c| c.addr),
        );
    }
}

/// How a stream message takes part in the numbering that lets a datagram copy overtake it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Class {
    /// A key, button or scroll event. Numbered; may arrive first as a datagram.
    Event,
    /// A focus or availability message. An event never overtakes one sent before it.
    Barrier,
    /// Everything else. Not counted by either side.
    Other,
}

/// What the last availability report in one direction of a connection said.
///
/// A computer repeats its report every second or so to renew its lease. A repeat changes
/// nothing at the receiver, so an event may pass it; a report that says something new is a
/// barrier like a focus message. Both ends see the same reports in the same order, so both
/// reach the same verdict on each.
#[derive(Default)]
pub(crate) struct Standing(Option<(InputAvailability, Option<u64>)>);

impl Standing {
    pub fn classify(&self, msg: &Message) -> Class {
        match msg {
            Message::MouseButton { .. }
            | Message::Scroll { .. }
            | Message::Key { .. }
            | Message::KeyRepeat { .. } => Class::Event,
            Message::Availability { status, fence, .. } => {
                if self.0 == Some((*status, *fence)) {
                    Class::Other
                } else {
                    Class::Barrier
                }
            }
            Message::Focus { .. }
            | Message::FocusGrant { .. }
            | Message::FocusTake { .. }
            | Message::ReleaseAll => Class::Barrier,
            _ => Class::Other,
        }
    }

    fn note(&mut self, msg: &Message) {
        if let Message::Availability { status, fence, .. } = msg {
            self.0 = Some((*status, *fence));
        }
    }
}

/// Whether `msg` is of a kind the key lane looks at at all.
pub(crate) fn is_tracked(msg: &Message) -> bool {
    matches!(
        msg,
        Message::MouseButton { .. }
            | Message::Scroll { .. }
            | Message::Key { .. }
            | Message::KeyRepeat { .. }
            | Message::Availability { .. }
            | Message::Focus { .. }
            | Message::FocusGrant { .. }
            | Message::FocusTake { .. }
            | Message::ReleaseAll
    )
}

struct SentEvent {
    number: u32,
    barriers: u32,
    bytes: Vec<u8>,
}

/// Sender side of the key lane. Counts what goes into the TCP stream, in stream order: the
/// caller holds this state locked while it queues the message.
#[derive(Default)]
pub(crate) struct ReliableTx {
    standing: Standing,
    events: u32,
    barriers: u32,
    recent: VecDeque<SentEvent>,
}

impl ReliableTx {
    /// How `msg` will count if it is queued next.
    pub fn classify(&self, msg: &Message) -> Class {
        self.standing.classify(msg)
    }

    /// `msg`, of `class` as [`Self::classify`] said, was queued for the stream. `encoded` is
    /// the event's bytes when a datagram copy should go out too. Returns the datagram
    /// payload to send, if any.
    pub fn queued(
        &mut self,
        msg: &Message,
        class: Class,
        encoded: Option<Vec<u8>>,
    ) -> Option<Vec<u8>> {
        self.standing.note(msg);
        match class {
            Class::Other => None,
            Class::Barrier => {
                self.barriers = self.barriers.wrapping_add(1);
                None
            }
            Class::Event => {
                // After four billion events the numbers would repeat: stream only from then on.
                let Some(number) = self.events.checked_add(1) else {
                    self.recent.clear();
                    return None;
                };
                self.events = number;
                let Some(bytes) = encoded.filter(|b| b.len() <= MAX_RELIABLE_EVENT) else {
                    // The run of copies is broken; older events must not ride along later.
                    self.recent.clear();
                    return None;
                };
                if self.recent.len() == RELIABLE_EVENTS_PER_DATAGRAM {
                    self.recent.pop_front();
                }
                self.recent.push_back(SentEvent { number, barriers: self.barriers, bytes });
                let mut out = Vec::with_capacity(1 + self.recent.len() * (9 + MAX_RELIABLE_EVENT));
                out.push(self.recent.len() as u8);
                for ev in &self.recent {
                    out.extend_from_slice(&ev.number.to_le_bytes());
                    out.extend_from_slice(&ev.barriers.to_le_bytes());
                    out.push(ev.bytes.len() as u8);
                    out.extend_from_slice(&ev.bytes);
                }
                Some(out)
            }
        }
    }
}

/// Receiver side of the key lane: one event stream out of the TCP stream and the datagrams.
///
/// The TCP stream alone is complete and ordered. A datagram copy is applied early only when
/// it is exactly the next event and every focus or availability message sent before it has
/// already arrived; the stream's copy of that event is then skipped when it comes. So events
/// are applied once each, in the order they were sent, and never ahead of a focus change.
#[derive(Default)]
pub(crate) struct ReliableRx {
    standing: Standing,
    /// Events applied so far, from either source.
    applied: u32,
    /// Events read from the stream so far.
    stream_events: u32,
    /// Barrier messages read from the stream so far.
    barriers: u32,
}

impl ReliableRx {
    /// A message was read from the stream. `false`: it is an event whose datagram copy was
    /// already applied, and it must be dropped.
    pub fn take_stream(&mut self, msg: &Message) -> bool {
        let class = self.standing.classify(msg);
        self.standing.note(msg);
        match class {
            Class::Other => true,
            Class::Barrier => {
                self.barriers = self.barriers.wrapping_add(1);
                true
            }
            Class::Event => {
                let Some(number) = self.stream_events.checked_add(1) else {
                    return true;
                };
                self.stream_events = number;
                if number <= self.applied {
                    return false;
                }
                self.applied = number;
                true
            }
        }
    }

    /// A key datagram arrived. Calls `apply` for each of its events that is next in line now.
    pub fn take_datagram(&mut self, mut payload: &[u8], mut apply: impl FnMut(Message)) {
        let Some((&count, rest)) = payload.split_first() else {
            return;
        };
        payload = rest;
        for _ in 0..count {
            if payload.len() < 9 {
                return;
            }
            let number = u32::from_le_bytes(payload[..4].try_into().expect("4 bytes"));
            let barriers = u32::from_le_bytes(payload[4..8].try_into().expect("4 bytes"));
            let len = usize::from(payload[8]);
            if len > MAX_RELIABLE_EVENT || payload.len() < 9 + len {
                return;
            }
            let bytes = &payload[9..9 + len];
            payload = &payload[9 + len..];
            if number <= self.applied {
                continue;
            }
            // Not the next event, or a focus message sent before it is still on its way:
            // the stream will bring it in its place.
            if Some(number) != self.applied.checked_add(1) || barriers != self.barriers {
                return;
            }
            let Ok(msg) = seam_proto::decode_message(bytes) else {
                return;
            };
            if self.standing.classify(&msg) != Class::Event {
                return;
            }
            self.applied = number;
            apply(msg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use seam_proto::encode_message;

    fn key(n: u16) -> Message {
        Message::Key {
            epoch: 3,
            motion_seq: u64::from(n),
            cum_dx: 1.5,
            cum_dy: -2.0,
            usage: n,
            down: n.is_multiple_of(2),
            hops: 0,
        }
    }

    fn usage(msg: &Message) -> u16 {
        match msg {
            Message::Key { usage, .. } => *usage,
            other => panic!("not a key: {other:?}"),
        }
    }

    #[test]
    fn the_switch_is_off_unless_asked_for() {
        assert!(!MultipathConfig { enabled: Some(false), announce: None }.is_enabled());
        assert!(MultipathConfig { enabled: Some(true), announce: None }.is_enabled());
    }

    #[test]
    fn an_offer_survives_the_wire_and_a_damaged_one_is_refused() {
        let addrs: Vec<SocketAddr> =
            vec!["192.168.7.20:24800".parse().unwrap(), "[fd00::7]:24801".parse().unwrap()];
        let mut bytes = Vec::new();
        encode_offer(&addrs, &mut bytes);
        assert_eq!(decode_offer(&bytes), Some(addrs));
        assert_eq!(decode_offer(&[0]), Some(Vec::new()));
        assert_eq!(decode_offer(&bytes[..bytes.len() - 1]), None);
        assert_eq!(decode_offer(&[9]), None);
        bytes.push(0);
        assert_eq!(decode_offer(&bytes), None);
    }

    /// SEAM-09-03.
    #[test]
    fn only_local_network_addresses_are_offered_or_probed() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        for local in ["10.1.2.3", "172.16.0.9", "192.168.1.20", "169.254.9.2", "fd00::7", "::ffff:192.168.1.20"] {
            assert!(is_local_network_ip(ip(local)), "{local}");
        }
        // Public, overlay (100.64/10), global and link-local IPv6, loopback: not a further path.
        for other in ["8.8.8.8", "100.64.0.5", "172.32.0.1", "2001:db8::1", "fe80::1", "127.0.0.1", "::1", "::ffff:8.8.8.8"] {
            assert!(!is_local_network_ip(ip(other)), "{other}");
        }
        let lan_peer = ip("192.168.1.20");
        let at = |s: &str| s.parse::<SocketAddr>().unwrap();
        assert!(offered_addr_allowed(at("169.254.9.2:24800"), lan_peer));
        assert!(!offered_addr_allowed(at("8.8.8.8:53"), lan_peer));
        assert!(!offered_addr_allowed(at("100.64.0.5:24800"), lan_peer));
        // A remote peer cannot aim probes at this computer's own loopback services.
        assert!(!offered_addr_allowed(at("127.0.0.1:5432"), lan_peer));
        assert!(!offered_addr_allowed(at("[::1]:5432"), lan_peer));
        assert!(!offered_addr_allowed(at("[::ffff:127.0.0.1]:5432"), lan_peer));
        // Two nodes on one computer (tests, benches) are on loopback and may offer it.
        assert!(offered_addr_allowed(at("127.0.0.1:5432"), ip("127.0.0.1")));
        assert!(offered_addr_allowed(at("127.0.0.1:5432"), ip("::1")));
    }

    /// SEAM-09-04.
    #[test]
    fn a_peer_cannot_walk_probes_across_addresses_faster_than_once_a_second() {
        let start = Instant::now();
        let ms = |n: u64| start + Duration::from_millis(n);
        let at = |n: u16| SocketAddr::from(([192, 168, 1, 9], 1000 + n));
        let mut paths = PathSet::default();
        let mut probes = Vec::new();
        // 100 offers in 990 ms, each with four addresses never seen before.
        for i in 0..100u16 {
            let offer: Vec<SocketAddr> = (0..4).map(|k| at(i * 4 + k)).collect();
            paths.set_candidates(&offer, None, ms(u64::from(i) * 10));
            paths.probes_due(ms(u64::from(i) * 10), &mut probes);
        }
        let mut targets: Vec<SocketAddr> = probes.iter().map(|(a, _)| *a).collect();
        targets.sort();
        targets.dedup();
        assert_eq!(targets.len(), MAX_PATHS, "only the first offer's addresses were probed");
        // A later offer is taken again, and one that only removes is never delayed.
        paths.set_candidates(&[at(900)], None, ms(1_000));
        assert!(paths.is_candidate(at(900)));
        paths.set_candidates(&[], None, ms(1_001));
        assert!(!paths.is_candidate(at(900)));
    }

    #[test]
    fn a_path_is_live_only_while_the_peer_answers_its_probes() {
        let start = Instant::now();
        let ms = |n: u64| start + Duration::from_millis(n);
        let primary: SocketAddr = "10.0.0.2:24800".parse().unwrap();
        let cable: SocketAddr = "169.254.9.2:24800".parse().unwrap();
        let mut paths = PathSet::default();
        // Nothing but the hello is sent before the peer has said it takes part.
        assert!(paths.hello_due(ms(0)) && !paths.hello_due(ms(100)) && !paths.offer_due(ms(0)));
        paths.peer_is_capable();
        assert!(!paths.hello_due(ms(5_000)) && paths.offer_due(ms(0)) && !paths.offer_due(ms(100)));
        paths.set_candidates(&[primary, cable], Some(primary), ms(0));
        assert!(paths.is_candidate(cable) && !paths.is_candidate(primary));

        let (mut probes, mut live) = (Vec::new(), Vec::new());
        paths.probes_due(ms(0), &mut probes);
        assert_eq!(probes.len(), 1);
        let (addr, token) = probes[0];
        assert_eq!(addr, cable);
        // Not probed again before the interval, and not live before an answer.
        probes.clear();
        paths.probes_due(ms(100), &mut probes);
        paths.live(ms(100), &mut live);
        assert!(probes.is_empty() && live.is_empty());

        assert!(!paths.echoed(token ^ 1, ms(110)), "an unknown token proves nothing");
        assert!(paths.echoed(token, ms(110)));
        paths.live(ms(120), &mut live);
        assert_eq!(live, [cable]);

        // The same list again keeps the path; silence ends it after a second.
        paths.set_candidates(&[cable], Some(primary), ms(200));
        live.clear();
        paths.live(ms(1_000), &mut live);
        assert_eq!(live, [cable]);
        live.clear();
        paths.live(ms(1_111), &mut live);
        assert!(live.is_empty());

        // An address the peer no longer offers is forgotten at once.
        assert!(paths.echoed(token, ms(1_200)));
        paths.set_candidates(&[], Some(primary), ms(1_300));
        live.clear();
        paths.live(ms(1_201), &mut live);
        assert!(live.is_empty());
    }

    /// Queue `n` keys with a focus message after every `barrier_every` of them. Returns what
    /// the stream carries and the datagram sent with each stream message.
    fn send(n: u16, barrier_every: u16) -> Vec<(Message, Option<Vec<u8>>)> {
        let mut tx = ReliableTx::default();
        let mut sent = Vec::new();
        for i in 1..=n {
            let msg = key(i);
            let datagram = tx.queued(&msg, Class::Event, Some(encode_message(&msg).unwrap()));
            assert!(datagram.is_some());
            sent.push((msg, datagram));
            if barrier_every > 0 && i % barrier_every == 0 {
                assert!(tx.queued(&Message::ReleaseAll, Class::Barrier, None).is_none());
                sent.push((Message::ReleaseAll, None));
            }
        }
        sent
    }

    #[test]
    fn stream_alone_delivers_everything_once() {
        let mut rx = ReliableRx::default();
        let mut got = Vec::new();
        for (msg, _) in send(50, 7) {
            if rx.take_stream(&msg) {
                got.push(msg);
            }
        }
        let keys: Vec<u16> =
            got.iter().filter(|m| matches!(m, Message::Key { .. })).map(usage).collect();
        assert_eq!(keys, (1..=50).collect::<Vec<_>>());
    }

    #[test]
    fn any_mix_of_stream_and_datagrams_is_exact_and_ordered() {
        // The stream is late by a varying number of messages; datagrams arrive at once, are
        // lost, or arrive twice. Whatever happens the receiver must see every message once,
        // in the order sent, and no key before a focus message sent ahead of it.
        for seed in 0..400u64 {
            let sent = send(120, 1 + (seed % 9) as u16);
            let mut rx = ReliableRx::default();
            let mut got: Vec<Message> = Vec::new();
            let mut stream_next = 0;
            let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
            let mut random = || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            for (i, (_, datagram)) in sent.iter().enumerate() {
                let roll = random() % 10;
                if let Some(datagram) = datagram {
                    // 20% lost, 20% duplicated, the rest once.
                    for _ in 0..match roll { 0 | 1 => 0, 2 | 3 => 2, _ => 1 } {
                        rx.take_datagram(datagram, |m| got.push(m));
                    }
                }
                // The stream trails by up to 12 messages, and catches up now and then.
                let lag = (random() % 13) as usize;
                while stream_next + lag <= i {
                    let msg = &sent[stream_next].0;
                    if rx.take_stream(msg) {
                        got.push(msg.clone());
                    }
                    stream_next += 1;
                }
            }
            for (msg, _) in &sent[stream_next..] {
                if rx.take_stream(msg) {
                    got.push(msg.clone());
                }
            }
            let want: Vec<&Message> = sent.iter().map(|(m, _)| m).collect();
            assert_eq!(got.iter().collect::<Vec<_>>(), want, "seed {seed}");
        }
    }

    #[test]
    fn a_datagram_carries_the_two_events_before_it() {
        let sent = send(5, 0);
        let mut rx = ReliableRx::default();
        let mut got = Vec::new();
        // Datagrams 1 to 4 are lost. The fifth carries 3, 4 and 5, but 1 and 2 are missing:
        // nothing may be applied out of order.
        rx.take_datagram(sent[4].1.as_ref().unwrap(), |m| got.push(usage(&m)));
        assert!(got.is_empty());
        for (msg, _) in &sent[..2] {
            assert!(rx.take_stream(msg));
        }
        rx.take_datagram(sent[4].1.as_ref().unwrap(), |m| got.push(usage(&m)));
        assert_eq!(got, [3, 4, 5]);
        // Their stream copies come last and are dropped.
        for (msg, _) in &sent[2..] {
            assert!(!rx.take_stream(msg));
        }
    }

    #[test]
    fn a_key_never_overtakes_a_focus_change_sent_before_it() {
        let mut tx = ReliableTx::default();
        assert!(tx.queued(&Message::ReleaseAll, Class::Barrier, None).is_none());
        let msg = key(1);
        let datagram =
            tx.queued(&msg, Class::Event, Some(encode_message(&msg).unwrap())).unwrap();
        let mut rx = ReliableRx::default();
        let mut got = Vec::new();
        rx.take_datagram(&datagram, |m| got.push(usage(&m)));
        assert!(got.is_empty(), "the grant is still on its way");
        assert!(rx.take_stream(&Message::ReleaseAll));
        rx.take_datagram(&datagram, |m| got.push(usage(&m)));
        assert_eq!(got, [1]);
        assert!(!rx.take_stream(&msg));
    }

    #[test]
    fn a_key_may_pass_a_lease_renewal_but_not_a_changed_report() {
        let report = |serial, status| Message::Availability { serial, status, fence: Some(4) };
        let mut tx = ReliableTx::default();
        let mut rx = ReliableRx::default();
        let queue = |tx: &mut ReliableTx, msg: &Message| {
            let class = tx.classify(msg);
            let encoded = (class == Class::Event).then(|| encode_message(msg).unwrap());
            (class, tx.queued(msg, class, encoded))
        };
        // The first report says something new.
        let first = report(1, InputAvailability::Available);
        assert_eq!(queue(&mut tx, &first).0, Class::Barrier);
        assert!(rx.take_stream(&first));
        // Its repeat is on its way when a key is pressed: the key's datagram is applied.
        let renewal = report(2, InputAvailability::Available);
        assert_eq!(queue(&mut tx, &renewal).0, Class::Other);
        let datagram = queue(&mut tx, &key(1)).1.unwrap();
        let mut got = Vec::new();
        rx.take_datagram(&datagram, |m| got.push(usage(&m)));
        assert_eq!(got, [1]);
        assert!(rx.take_stream(&renewal));
        assert!(!rx.take_stream(&key(1)));
        // A report that changes the status holds the next key back until it has arrived.
        let asleep = report(3, InputAvailability::Asleep);
        assert_eq!(queue(&mut tx, &asleep).0, Class::Barrier);
        let datagram = queue(&mut tx, &key(2)).1.unwrap();
        rx.take_datagram(&datagram, |m| got.push(usage(&m)));
        assert_eq!(got, [1]);
        assert!(rx.take_stream(&asleep));
        rx.take_datagram(&datagram, |m| got.push(usage(&m)));
        assert_eq!(got, [1, 2]);
    }

    #[test]
    fn damaged_or_foreign_payloads_apply_nothing() {
        let mut rx = ReliableRx::default();
        let mut applied = 0;
        let mut count = |_m: Message| applied += 1;
        rx.take_datagram(&[], &mut count);
        rx.take_datagram(&[3, 1, 0, 0, 0], &mut count);
        // A well-formed envelope around a message that is not an input event.
        let bytes = encode_message(&Message::ReleaseAll).unwrap();
        let mut payload = vec![1, 1, 0, 0, 0, 0, 0, 0, 0, bytes.len() as u8];
        payload.extend_from_slice(&bytes);
        rx.take_datagram(&payload, &mut count);
        assert_eq!(applied, 0);
        // The stream is still complete afterwards.
        assert!(rx.take_stream(&key(1)));
    }

    #[test]
    fn an_event_too_large_for_a_datagram_goes_by_stream_and_breaks_the_run() {
        let mut tx = ReliableTx::default();
        let small = encode_message(&key(1)).unwrap();
        let msg = key(1);
        assert!(tx.queued(&msg, Class::Event, Some(small.clone())).is_some());
        assert!(tx.queued(&msg, Class::Event, Some(vec![0; MAX_RELIABLE_EVENT + 1])).is_none());
        let next = tx.queued(&msg, Class::Event, Some(small)).unwrap();
        assert_eq!(next[0], 1, "only the new event: the one before it had no copy");
        assert_eq!(u32::from_le_bytes(next[1..5].try_into().unwrap()), 3);
    }
}

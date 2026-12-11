use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use seam_proto::{HostId, HostInfo, Os, PROTOCOL_VERSION};
use tokio::sync::mpsc;

/// mDNS service type advertised and browsed by Seam nodes.
pub const MDNS_SERVICE_TYPE: &str = "_seam._tcp.local.";

/// A peer discovered via mDNS that matches our Space tag or join-code tag.
#[derive(Debug, Clone)]
pub struct DiscoveredPeer {
    pub host_id: HostId,
    pub name: String,
    pub os: Option<Os>,
    pub version: u16,
    pub is_owner: bool,
    pub addrs: Vec<SocketAddr>,
}

/// Maximum addresses retained per mDNS-discovered peer.
pub const MAX_DISCOVERED_ADDRS_PER_PEER: usize = 8;

/// Maximum UTF-8 byte length of a peer name accepted from mDNS TXT records.
const MAX_MDNS_NAME_BYTES: usize = 128;

/// Prefer likely private LAN candidates over known overlay ranges, public IPs and loopback.
pub fn addr_preference_rank(ip: IpAddr) -> u8 {
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_private() {
                // RFC 1918 LAN: 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16
                0
            } else if v4.is_link_local() {
                3
            } else if is_cgnat_v4(v4) {
                // Carrier-grade NAT / Tailscale / overlay VPN (100.64.0.0/10)
                4
            } else if v4.is_loopback() {
                7
            } else {
                5
            }
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                addr_preference_rank(IpAddr::V4(v4))
            } else if v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0] {
                // Tailscale's IPv6 overlay is inside the ULA range.
                4
            } else if is_ula_v6(v6) {
                // Unique Local Address (fc00::/7) — LAN IPv6
                1
            } else if is_link_local_v6(v6) {
                // fe80::/10
                2
            } else if v6.is_loopback() {
                8
            } else {
                6
            }
        }
    }
}

#[inline]
fn is_cgnat_v4(v4: std::net::Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 100 && (o[1] & 0b1100_0000) == 64
}

#[inline]
fn is_ula_v6(v6: std::net::Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xfe00) == 0xfc00
}

#[inline]
fn is_link_local_v6(v6: std::net::Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xffc0) == 0xfe80
}

/// Sort and deduplicate candidate peer addresses in-place, preferring direct LAN routes first.
pub fn sort_preferred_addrs(addrs: &mut Vec<SocketAddr>) {
    addrs.sort_by_key(|a| (addr_preference_rank(a.ip()), *a));
    addrs.dedup();
}

/// Returns `true` if `addr` is a valid unicast peer endpoint to dial (non-zero port, not
/// unspecified/multicast/broadcast).
pub(crate) fn is_dialable_peer_addr(addr: SocketAddr) -> bool {
    if addr.port() == 0 {
        return false;
    }
    match addr.ip() {
        IpAddr::V4(v4) => {
            !v4.is_unspecified() && !v4.is_multicast() && !v4.is_broadcast()
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                !v4.is_unspecified() && !v4.is_multicast() && !v4.is_broadcast()
            } else {
                !v6.is_unspecified() && !v6.is_multicast()
            }
        }
    }
}

/// Returns `true` if `addr` learned from unauthenticated mDNS is safe to dial.
///
/// Rejects loopback addresses (`127.0.0.0/8`, `::1`, `::ffff:127.0.0.0/104`) so LAN mDNS
/// spoofers cannot steer outbound dials onto local loopback services, while keeping explicit
/// manual/test loopback addresses allowed via [`is_dialable_peer_addr`].
pub(crate) fn is_mdns_dialable_peer_addr(addr: SocketAddr) -> bool {
    if !is_dialable_peer_addr(addr) {
        return false;
    }
    #[cfg(all(test, feature = "input-bench"))]
    if std::env::var_os("SEAM_MDNS_ROAM").is_some() {
        return true;
    }
    match addr.ip() {
        IpAddr::V4(v4) => !v4.is_loopback(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                !v4.is_loopback()
            } else {
                !v6.is_loopback()
            }
        }
    }
}

/// Keep Seam's own mDNS off Apple's peer-to-peer Wi-Fi interfaces (AirDrop, low-latency WLAN).
/// Seam cannot connect over them, and multicast there is one more reason for the radio to
/// leave the access point's channel. Type-checked only: never run on a Mac.
#[cfg(target_os = "macos")]
fn leave_peer_to_peer_interfaces(daemon: &ServiceDaemon) {
    for name in ["awdl0", "llw0"] {
        let _ = daemon.disable_interface(mdns_sd::IfKind::Name(name.to_string()));
    }
}

/// Active mDNS advertiser + browser handle. Calling [`Self::shutdown`] unregisters our service.
pub struct DiscoveryHandle {
    daemon: ServiceDaemon,
    fullname: String,
    browse_task: tokio::task::JoinHandle<()>,
}

impl DiscoveryHandle {
    /// Start advertising this host over `_seam._tcp.local.` and browsing for same-Space peers.
    ///
    /// - `space_tag_hex`: 16-char hex tag derived from `space_id` (existing members discover each
    ///   other via this even after join password or code changes).
    /// - `join_code_tag_hex`: optional hex discovery tag (TXT `jt`) derived ONLY from the normalized join code
    ///   (never from the password) so new joiners can locate the Space owner.
    /// - `is_owner`: advertised in TXT `role=owner|member` so joiners dial the owner first.
    pub fn start(
        host: &HostInfo,
        port: u16,
        space_tag_hex: &str,
        join_code_tag_hex: Option<&str>,
        is_owner: bool,
        tx: mpsc::Sender<DiscoveredPeer>,
    ) -> anyhow::Result<Self> {
        let daemon = ServiceDaemon::new()?;
        #[cfg(target_os = "macos")]
        leave_peer_to_peer_interfaces(&daemon);
        #[cfg(all(test, feature = "input-bench"))]
        if std::env::var_os("SEAM_MDNS_ROAM").is_some() {
            daemon.disable_interface(mdns_sd::IfKind::All)?;
            daemon.enable_interface(mdns_sd::IfKind::LoopbackV4)?;
        }
        let instance_name = format!("seam-{}", host.id.simple());
        let host_label = format!("seam-{}.local.", &host.id.simple().to_string()[..12]);

        let props = build_txt_props(host, space_tag_hex, join_code_tag_hex, is_owner);

        let service_info = ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            &instance_name,
            &host_label,
            "",
            port,
            Some(props),
        )?
        .enable_addr_auto();

        let fullname = service_info.get_fullname().to_string();
        daemon.register(service_info)?;

        let browse_rx = daemon.browse(MDNS_SERVICE_TYPE)?;
        let local_id = host.id;
        let expected_tag = space_tag_hex.to_string();

        let browse_task = tokio::spawn(async move {
            while let Ok(event) = browse_rx.recv_async().await {
                if let ServiceEvent::ServiceResolved(info) = event {
                    let Some(tag) = info.get_property_val_str("space") else {
                        continue;
                    };
                    if tag != expected_tag {
                        continue;
                    }
                    if let Some(peer) = parse_discovered_peer(&info, local_id) {
                        match tx.try_send(peer) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                tracing::debug!("dropping mDNS peer event: discovery queue full");
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    }
                }
            }
        });

        Ok(Self {
            daemon,
            fullname,
            browse_task,
        })
    }

    /// Re-register TXT records (e.g. after owner regenerates the join code).
    pub fn update_advertisement(
        &self,
        host: &HostInfo,
        port: u16,
        space_tag_hex: &str,
        join_code_tag_hex: Option<&str>,
        is_owner: bool,
    ) -> anyhow::Result<()> {
        let instance_name = format!("seam-{}", host.id.simple());
        let host_label = format!("seam-{}.local.", &host.id.simple().to_string()[..12]);
        let props = build_txt_props(host, space_tag_hex, join_code_tag_hex, is_owner);
        let service_info = ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            &instance_name,
            &host_label,
            "",
            port,
            Some(props),
        )?
        .enable_addr_auto();
        self.daemon.register(service_info)?;
        Ok(())
    }

    /// Unregister the local service and shut down the mDNS daemon cleanly.
    pub fn shutdown(self) {
        self.browse_task.abort();
        let _ = self.daemon.unregister(&self.fullname);
        let _ = self.daemon.shutdown();
    }
}

/// Temporary browse-only mDNS handle used by `join_space` to locate peers advertising
/// the typed code's tag on the local network.
pub struct JoinDiscoveryHandle {
    daemon: ServiceDaemon,
    browse_task: tokio::task::JoinHandle<()>,
}

impl JoinDiscoveryHandle {
    /// Start browsing `_seam._tcp.local.` for owners that advertise the typed code: `jt` equal
    /// to `code_tag_hex` (0.8.5 and newer) or `join` equal to `legacy_tag_hex` (0.8.4 and older).
    pub fn start(
        local_id: HostId,
        code_tag_hex: &str,
        legacy_tag_hex: &str,
        tx: mpsc::Sender<DiscoveredPeer>,
    ) -> anyhow::Result<Self> {
        let daemon = ServiceDaemon::new()?;
        #[cfg(target_os = "macos")]
        leave_peer_to_peer_interfaces(&daemon);
        let browse_rx = daemon.browse(MDNS_SERVICE_TYPE)?;
        let expected = code_tag_hex.to_string();
        let expected_legacy = legacy_tag_hex.to_string();

        let browse_task = tokio::spawn(async move {
            while let Ok(event) = browse_rx.recv_async().await {
                if let ServiceEvent::ServiceResolved(info) = event {
                    if !advertises_code(
                        info.get_property_val_str(TXT_CODE_TAG),
                        info.get_property_val_str(TXT_LEGACY_CODE_TAG),
                        &expected,
                        &expected_legacy,
                    ) {
                        continue;
                    }
                    if let Some(peer) = parse_discovered_peer(&info, local_id) {
                        match tx.try_send(peer) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                tracing::debug!("dropping join mDNS event: queue full");
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    }
                }
            }
        });

        Ok(Self {
            daemon,
            browse_task,
        })
    }

    pub fn shutdown(self) {
        drop(self);
    }
}

/// Stops the browse when the handle goes away, also when a join is cancelled half-way.
impl Drop for JoinDiscoveryHandle {
    fn drop(&mut self) {
        self.browse_task.abort();
        let _ = self.daemon.shutdown();
    }
}

/// TXT key of the discovery tag since 0.8.5 ([`crate::secret::CODE_TAG_LEN`] bytes of Argon2id).
const TXT_CODE_TAG: &str = "jt";
/// TXT key of the tag 0.8.4 and older advertise: a fast hash of the code (SEAM-08-22). Read, to
/// find an owner that has not updated; never written.
const TXT_LEGACY_CODE_TAG: &str = "join";

/// Whether a record with these TXT values is a candidate owner for the typed code. A match is
/// only a reason to try the join handshake: the short tag can collide with another Space, whose
/// owner then simply fails the handshake like any computer that does not know the secret.
fn advertises_code(
    code_tag: Option<&str>,
    legacy_tag: Option<&str>,
    expected: &str,
    expected_legacy: &str,
) -> bool {
    code_tag.is_some_and(|tag| tag == expected)
        || legacy_tag.is_some_and(|tag| tag == expected_legacy)
}

fn build_txt_props(
    host: &HostInfo,
    space_tag_hex: &str,
    join_code_tag_hex: Option<&str>,
    is_owner: bool,
) -> HashMap<String, String> {
    let mut props = HashMap::new();
    props.insert("id".to_string(), host.id.to_string());
    // No `name`: mDNS is readable by everyone on the network, and nothing needs the computer's
    // name before it has authenticated (the handshake carries it, encrypted). Older peers that
    // still send it are parsed as before.
    props.insert("os".to_string(), os_str(host.os).to_string());
    props.insert("ver".to_string(), PROTOCOL_VERSION.to_string());
    props.insert("space".to_string(), space_tag_hex.to_string());
    props.insert(
        "role".to_string(),
        if is_owner { "owner" } else { "member" }.to_string(),
    );
    if is_owner {
        if let Some(jtag) = join_code_tag_hex {
            props.insert(TXT_CODE_TAG.to_string(), jtag.to_string());
        }
    }
    props
}

fn parse_discovered_peer(info: &ServiceInfo, local_id: HostId) -> Option<DiscoveredPeer> {
    let id_str = info.get_property_val_str("id")?;
    let peer_id = id_str.parse::<HostId>().ok()?;
    if peer_id == local_id || peer_id.is_nil() {
        return None;
    }

    let raw_name = info.get_property_val_str("name").unwrap_or("Unknown");
    let peer_name = crate::membership::sanitize_name(raw_name, MAX_MDNS_NAME_BYTES, "Unknown");
    let peer_os = info.get_property_val_str("os").and_then(parse_os);
    let version = info
        .get_property_val_str("ver")
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(0);
    let is_owner = info
        .get_property_val_str("role")
        .is_some_and(|r| r.eq_ignore_ascii_case("owner"));
    let peer_port = info.get_port();
    if peer_port == 0 {
        return None;
    }

    let mut addrs: Vec<SocketAddr> = info
        .get_addresses()
        .iter()
        .map(|ip| SocketAddr::new(*ip, peer_port))
        .filter(|addr| is_mdns_dialable_peer_addr(*addr))
        .collect();
    sort_preferred_addrs(&mut addrs);
    addrs.truncate(MAX_DISCOVERED_ADDRS_PER_PEER);

    if addrs.is_empty() {
        return None;
    }

    Some(DiscoveredPeer {
        host_id: peer_id,
        name: peer_name,
        os: peer_os,
        version,
        is_owner,
        addrs,
    })
}

fn os_str(os: Os) -> &'static str {
    match os {
        Os::Windows => "windows",
        Os::MacOs => "macos",
    }
}

fn parse_os(s: &str) -> Option<Os> {
    match s.to_ascii_lowercase().as_str() {
        "windows" => Some(Os::Windows),
        "macos" => Some(Os::MacOs),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn sort_preferred_addrs_prioritizes_private_lan_over_vpn_public_and_loopback() {
        let mut addrs = vec![
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 24800),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 24800),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 100, 1, 2)), 24800), // Tailscale/CGNAT
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 24800),     // Public
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(169, 254, 1, 5)), 24800), // Link-local v4
            SocketAddr::new(IpAddr::V6("fe80::1".parse().unwrap()), 24800),    // Link-local v6
            SocketAddr::new(IpAddr::V6("fd12:3456::1".parse().unwrap()), 24800), // ULA LAN v6
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)), 24800),  // RFC 1918 LAN v4
        ];
        sort_preferred_addrs(&mut addrs);
        assert_eq!(addrs[0].ip(), IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)));
        assert_eq!(addrs[1].ip(), IpAddr::V6("fd12:3456::1".parse().unwrap()));
        assert_eq!(addrs[2].ip(), IpAddr::V6("fe80::1".parse().unwrap()));
        assert_eq!(addrs[3].ip(), IpAddr::V4(Ipv4Addr::new(169, 254, 1, 5)));
        assert_eq!(addrs[4].ip(), IpAddr::V4(Ipv4Addr::new(100, 100, 1, 2)));
        assert_eq!(addrs[5].ip(), IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)));
        assert_eq!(addrs[6].ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(addrs[7].ip(), IpAddr::V6(Ipv6Addr::LOCALHOST));
    }

    #[test]
    fn parse_discovered_peer_rejects_loopback_addrs() {
        let peer_id = uuid::Uuid::from_u128(0xdead_beef);
        let local_id = uuid::Uuid::from_u128(0x1111_2222);
        let host = HostInfo {
            id: peer_id,
            name: "Spoofer".into(),
            os: Os::Windows,
            displays: Vec::new(),
        };
        let props = build_txt_props(&host, "0123456789abcdef", None, false);

        // Loopback-only mDNS record must be rejected completely.
        let loopback_only = ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            "seam-loopback",
            "seam-loopback.local.",
            &[
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V6(Ipv6Addr::LOCALHOST),
                IpAddr::V6(Ipv4Addr::LOCALHOST.to_ipv6_mapped()),
            ][..],
            24800,
            Some(props.clone()),
        )
        .unwrap();
        assert!(
            parse_discovered_peer(&loopback_only, local_id).is_none(),
            "loopback-only mDNS advertisement must be rejected"
        );

        // Mixed loopback + LAN record must strip loopback and keep only the LAN address.
        let mixed = ServiceInfo::new(
            MDNS_SERVICE_TYPE,
            "seam-mixed",
            "seam-mixed.local.",
            &[
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)),
            ][..],
            24800,
            Some(props),
        )
        .unwrap();
        let parsed = parse_discovered_peer(&mixed, local_id).expect("LAN addr should be kept");
        assert_eq!(
            parsed.addrs,
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42)), 24800)]
        );

        // Explicit loopback addresses remain dialable for local/manual tests.
        assert!(is_dialable_peer_addr(SocketAddr::new(
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            24800
        )));
    }

    #[test]
    fn build_txt_props_omits_join_tag_for_non_owner() {
        let host = HostInfo {
            id: uuid::Uuid::from_u128(0x5555),
            name: "Member".into(),
            os: Os::MacOs,
            displays: Vec::new(),
        };
        let member_props = build_txt_props(&host, "spacetag12345678", Some("jointag123456789"), false);
        assert!(
            !member_props.contains_key("jt") && !member_props.contains_key("join"),
            "non-owner must never advertise a code tag"
        );
        let owner_open = build_txt_props(&host, "spacetag12345678", Some("jointag123456789"), true);
        assert_eq!(
            owner_open.get("jt").map(String::as_str),
            Some("jointag123456789")
        );
        let owner_closed = build_txt_props(&host, "spacetag12345678", None, true);
        assert!(!owner_closed.contains_key("jt"));
    }

    /// SEAM-08-22: an owner advertises the slow tag under `jt` and never the old fast hash
    /// under `join`, in any state.
    #[test]
    fn owner_never_advertises_the_legacy_code_tag() {
        let host = HostInfo {
            id: uuid::Uuid::from_u128(0x5555),
            name: "Owner".into(),
            os: Os::Windows,
            displays: Vec::new(),
        };
        let secret = crate::SpaceSecret::from_code_and_password("K7QF2-M9X01", None).unwrap();
        let tag = secret.code_tag_hex();
        for is_owner in [false, true] {
            let props = build_txt_props(&host, "spacetag12345678", Some(&tag), is_owner);
            assert!(!props.contains_key("join"));
            assert!(props.values().all(|v| *v != secret.legacy_code_tag_hex()));
        }
        let props = build_txt_props(&host, "spacetag12345678", Some(&tag), true);
        assert_eq!(props.get("jt"), Some(&tag));
    }

    /// Who finds whom by code across versions, from the TXT values alone.
    #[test]
    fn a_joiner_recognises_new_and_old_owners_and_ignores_other_spaces() {
        let secret = crate::SpaceSecret::from_code_and_password("K7QF2-M9X01", None).unwrap();
        let (new, old) = (secret.code_tag_hex(), secret.legacy_code_tag_hex());
        let found = |jt: Option<&str>, join: Option<&str>| advertises_code(jt, join, &new, &old);

        // 0.8.5 owner: `jt` only.
        assert!(found(Some(&new), None));
        // 0.8.4 or older owner: `join` only.
        assert!(found(None, Some(&old)));
        // Another Space, new or old, and a member that advertises no tag.
        let other = crate::SpaceSecret::from_code_and_password("K7QF2-M9X02", None).unwrap();
        assert!(!found(Some(&other.code_tag_hex()), None));
        assert!(!found(None, Some(&other.legacy_code_tag_hex())));
        assert!(!found(None, None));
        // The keys are not interchangeable: an old tag under the new key is not a match.
        assert!(!found(Some(&old), None));
        assert!(!found(None, Some(&new)));

        // What a 0.8.4 joiner does: it looks only for `join` equal to the old tag, which a
        // 0.8.5 owner does not send. It reports that it found no Space with this code.
        let owner_085 = build_txt_props(
            &HostInfo {
                id: uuid::Uuid::from_u128(0x5555),
                name: "Owner".into(),
                os: Os::Windows,
                displays: Vec::new(),
            },
            "spacetag12345678",
            Some(&new),
            true,
        );
        assert_ne!(owner_085.get("join"), Some(&old));
    }

    #[test]
    fn advertisement_does_not_carry_the_computer_name() {
        let host = HostInfo {
            id: uuid::Uuid::from_u128(0x5555),
            name: "Private computer name".into(),
            os: Os::Windows,
            displays: Vec::new(),
        };
        for is_owner in [false, true] {
            let props = build_txt_props(&host, "spacetag12345678", Some("jointag123456789"), is_owner);
            assert!(!props.contains_key("name"));
            assert!(
                props.values().all(|v| !v.contains(&host.name)),
                "the computer name must not be advertised in any TXT value"
            );
        }
    }
}

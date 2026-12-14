//! Space security, membership management, v0.1 config migration, and manual address resolution
//! (SPEC §C).

use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use anyhow::{anyhow, Result};
use seam_net::{
    compute_code_tag_hex, create_initial_space_state, decode_hex_32, encode_hex,
    generate_member_psk, space_state_remove_member, space_state_set_allow_joins,
    space_state_set_has_password, verify_space_state_self, JoinAccepted, NodeIdentity,
    SpaceMembership, SpaceSecret,
};
use seam_proto::{HostId, HostInfo, SpaceState};
use tokio::time::timeout;

use crate::config::{Config, SpaceConfig};
use crate::types::{CodeAdvice, EngineNotice, SpaceMemberSnapshot, SpaceSnapshot};

/// Timeout for DNS lookup in `connect_manual`.
const MANUAL_RESOLVE_TIMEOUT: Duration = Duration::from_secs(4);

/// Detect and migrate a legacy v0.1 / v0.2-alpha owner-less Space in `config`, and scrub any
/// persisted `join_psk_hex` left over on non-owner Space configs.
///
/// Returns `true` if a legacy Space was reset (setting `config.pending_notice = Some(SpaceReset)`).
pub fn migrate_legacy_space(config: &mut Config) -> bool {
    let is_legacy = config
        .space
        .as_ref()
        .is_some_and(SpaceConfig::is_legacy_v1);
    if is_legacy {
        tracing::warn!("detected legacy v0.1 owner-less Space in config.json; resetting with SpaceReset notice");
        config.space = None;
        config.known_peers.clear();
        config.layout = None;
        config.pending_notice = Some(EngineNotice::SpaceReset);
        return true;
    }

    // SEAM-08-12: non-owner members must not retain persisted join credentials.
    if let Some(ref mut space) = config.space {
        if let Some(ref state) = space.space_state {
            if state.owner_id != config.host_id && space.join_psk_hex.is_some() {
                tracing::info!("dropping persisted join_psk_hex from non-owner Space config");
                space.join_psk_hex = None;
            }
        }
    }
    false
}

/// Normalize an optional user-entered password so `Some("")` is treated identically to `None`.
#[inline]
pub fn normalize_password(password: Option<&str>) -> Option<&str> {
    password.filter(|p| !p.is_empty())
}

/// Create a brand-new owner [`SpaceConfig`] and live [`SpaceMembership`] for `create_space`.
pub fn create_owner_space(
    owner_host: &HostInfo,
    space_name: String,
    password: Option<&str>,
    identity: &NodeIdentity,
) -> (String, SpaceConfig, SpaceMembership) {
    let pw = normalize_password(password);
    let secret = SpaceSecret::generate_with_password(pw);
    let code = secret.code().to_string();
    let member_psk = generate_member_psk();
    let space_state =
        create_initial_space_state(owner_host, space_name.clone(), secret.has_password(), identity);

    let cfg = SpaceConfig {
        code: code.clone(),
        name: space_name,
        space_state: Some(space_state.clone()),
        member_psk_hex: Some(encode_hex(&member_psk)),
        join_psk_hex: Some(encode_hex(secret.psk())),
        has_password: secret.has_password(),
        code_unexposed: true,
    };
    let membership = SpaceMembership {
        space_state,
        member_psk,
        join_psk: Some(*secret.psk()),
        join_code_tag_hex: Some(secret.code_tag_hex()),
        is_owner: true,
    };
    (code, cfg, membership)
}

/// Build a member [`SpaceConfig`] and live [`SpaceMembership`] after owner admission.
pub fn build_joined_space(
    secret: &SpaceSecret,
    accepted: &JoinAccepted,
    identity: &NodeIdentity,
) -> (SpaceConfig, SpaceMembership) {
    let is_owner = accepted.space_state.owner_signing_pub == *identity.signing_public();
    let cfg = SpaceConfig {
        code: secret.code().to_string(),
        name: accepted.space_state.name.clone(),
        space_state: Some(accepted.space_state.clone()),
        member_psk_hex: Some(encode_hex(&accepted.member_psk)),
        // SEAM-08-12: non-owners never admit joiners and must not persist join_psk_hex.
        join_psk_hex: is_owner.then(|| encode_hex(secret.psk())),
        has_password: accepted.space_state.has_password,
        // A member's copy of the code plays no part in discovery.
        code_unexposed: true,
    };
    let membership = SpaceMembership {
        space_state: accepted.space_state.clone(),
        member_psk: accepted.member_psk,
        join_psk: is_owner.then(|| *secret.psk()),
        join_code_tag_hex: is_owner.then(|| secret.code_tag_hex()),
        is_owner,
    };
    (cfg, membership)
}

/// Reconstruct a live [`SpaceMembership`] from a persisted v0.2 [`SpaceConfig`] and local
/// [`NodeIdentity`], verifying the persisted `SpaceState` signature.
pub fn membership_from_config(
    space: &SpaceConfig,
    identity: &NodeIdentity,
) -> Result<SpaceMembership> {
    let state = space
        .space_state
        .clone()
        .ok_or_else(|| anyhow!("SpaceConfig missing signed SpaceState"))?;
    if !verify_space_state_self(&state) {
        return Err(anyhow!("persisted SpaceState failed Ed25519 signature verification"));
    }
    let member_psk_hex = space
        .member_psk_hex
        .as_deref()
        .ok_or_else(|| anyhow!("SpaceConfig missing member PSK"))?;
    let member_psk = decode_hex_32(member_psk_hex).map_err(|e| anyhow!("{e}"))?;
    let is_owner = state.owner_signing_pub == *identity.signing_public();
    // SEAM-08-12: only the Space owner keeps or loads join credentials / mDNS join tag.
    let join_psk = if is_owner {
        match space.join_psk_hex.as_deref() {
            Some(hex) => Some(decode_hex_32(hex).map_err(|e| anyhow!("{e}"))?),
            None => None,
        }
    } else {
        None
    };
    let join_code_tag_hex = if is_owner {
        compute_code_tag_hex(&space.code).ok()
    } else {
        None
    };
    Ok(SpaceMembership {
        space_state: state,
        member_psk,
        join_psk,
        join_code_tag_hex,
        is_owner,
    })
}

/// Build the camelCase UI [`SpaceSnapshot`] from persisted [`SpaceConfig`] and currently online
/// peer IDs.
pub fn build_space_snapshot(
    space: &SpaceConfig,
    local_id: HostId,
    online_peers: &HashSet<HostId>,
) -> Option<SpaceSnapshot> {
    let state = space.space_state.as_ref()?;
    let is_owner = state.owner_id == local_id;
    let mut members: Vec<SpaceMemberSnapshot> = state
        .members
        .iter()
        .map(|m| SpaceMemberSnapshot {
            host_id: m.host_id,
            name: m.name.clone(),
            os: seam_proto::Platform::from_wire(m.os),
            online: m.host_id == local_id || online_peers.contains(&m.host_id),
        })
        .collect();
    members.sort_by(|a, b| {
        (b.host_id == state.owner_id)
            .cmp(&(a.host_id == state.owner_id))
            .then_with(|| (b.host_id == local_id).cmp(&(a.host_id == local_id)))
            .then_with(|| b.online.cmp(&a.online))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.host_id.cmp(&b.host_id))
    });

    Some(SpaceSnapshot {
        code: space.code.clone(),
        name: state.name.clone(),
        is_owner,
        owner_id: state.owner_id,
        allow_joins: state.allow_joins,
        has_password: state.has_password,
        members,
    })
}

/// What the owner should be told about the join code, if anything.
pub fn code_advice(config: &Config) -> Option<CodeAdvice> {
    let space = config.space.as_ref()?;
    let state = space.space_state.as_ref()?;
    if state.owner_id != config.host_id {
        return None;
    }
    if config.new_code_required {
        Some(CodeAdvice::Required)
    } else if !space.code_unexposed && !config.code_advice_dismissed {
        Some(CodeAdvice::Recommended)
    } else {
        None
    }
}

/// Whether a member that receives `next` after `current` can still trust the join code it
/// keeps. The signed state does not carry the code, so the member reasons from what it can
/// see: a new code bumps the version without any visible change, and removing a computer
/// makes a new code. When in doubt the answer is no, and the member stops showing its copy.
pub fn member_code_still_current(current: &SpaceState, next: &SpaceState) -> bool {
    let before: HashSet<HostId> = current.members.iter().map(|m| m.host_id).collect();
    let after: HashSet<HostId> = next.members.iter().map(|m| m.host_id).collect();
    if before.difference(&after).next().is_some() {
        return false;
    }
    let visible = after.difference(&before).count() as u64
        + u64::from(current.allow_joins != next.allow_joins)
        + u64::from(current.has_password != next.has_password)
        + u64::from(current.name != next.name);
    next.version.saturating_sub(current.version) <= visible
}

/// Owner-only helper: toggle `allow_joins` on `space` and return the newly signed [`SpaceState`].
pub fn apply_set_allow_joins(
    space: &mut SpaceConfig,
    allow: bool,
    identity: &NodeIdentity,
) -> Result<SpaceState> {
    let current = space
        .space_state
        .as_ref()
        .ok_or_else(|| anyhow!("not in a Space"))?;
    let next = space_state_set_allow_joins(current, allow, identity).map_err(|e| anyhow!("{e}"))?;
    space.space_state = Some(next.clone());
    Ok(next)
}

/// Owner-only helper: remove `host_id` from `space` and return the newly signed [`SpaceState`].
pub fn apply_remove_member(
    space: &mut SpaceConfig,
    host_id: HostId,
    identity: &NodeIdentity,
) -> Result<SpaceState> {
    let current = space
        .space_state
        .as_ref()
        .ok_or_else(|| anyhow!("not in a Space"))?;
    let next =
        space_state_remove_member(current, host_id, identity).map_err(|e| anyhow!("{e}"))?;
    space.space_state = Some(next.clone());
    Ok(next)
}

/// Owner-only helper: change (or clear with `None`/empty) the Space join password, re-deriving
/// `join_psk` without altering `member_psk` so existing members remain connected.
///
/// Returns `(new_join_psk, code_tag_hex, new_signed_state)`.
pub fn apply_change_password(
    space: &mut SpaceConfig,
    password: Option<&str>,
    identity: &NodeIdentity,
) -> Result<([u8; 32], String, SpaceState)> {
    let current = space
        .space_state
        .as_ref()
        .ok_or_else(|| anyhow!("not in a Space"))?;
    let pw = normalize_password(password);
    let secret = SpaceSecret::from_code_and_password(&space.code, pw).map_err(|e| anyhow!("{e}"))?;
    let next = space_state_set_has_password(current, secret.has_password(), identity)
        .map_err(|e| anyhow!("{e}"))?;
    space.space_state = Some(next.clone());
    space.join_psk_hex = Some(encode_hex(secret.psk()));
    space.has_password = secret.has_password();
    Ok((*secret.psk(), secret.code_tag_hex(), next))
}

/// Owner-only helper: regenerate the 10-character join code (with optional password), re-deriving
/// `join_psk` while keeping `member_psk` unchanged so existing members keep working.
///
/// Returns `(new_code, new_join_psk, new_code_tag_hex, new_signed_state)`.
pub fn apply_regenerate_code(
    space: &mut SpaceConfig,
    password: Option<&str>,
    identity: &NodeIdentity,
) -> Result<(String, [u8; 32], String, SpaceState)> {
    let current = space
        .space_state
        .as_ref()
        .ok_or_else(|| anyhow!("not in a Space"))?;
    let pw = normalize_password(password);
    let secret = SpaceSecret::generate_with_password(pw);
    let next = space_state_set_has_password(current, secret.has_password(), identity)
        .map_err(|e| anyhow!("{e}"))?;
    let code = secret.code().to_string();
    space.code = code.clone();
    space.code_unexposed = true;
    space.space_state = Some(next.clone());
    space.join_psk_hex = Some(encode_hex(secret.psk()));
    space.has_password = secret.has_password();
    Ok((code, *secret.psk(), secret.code_tag_hex(), next))
}

/// Parse and resolve a user-entered manual peer address accepting either `"host"` (defaults to
/// `default_port`, e.g. `24800`) or `"host:port"`, supporting IPv4, IPv6 (`[::1]:24800`, `::1`),
/// and DNS/mDNS hostnames.
pub async fn resolve_manual_addrs(input: &str, default_port: u16) -> Result<Vec<SocketAddr>> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("Address is empty"));
    }

    // 1. Direct `ip:port` (IPv4 or bracketed IPv6).
    if let Ok(addr) = trimmed.parse::<SocketAddr>() {
        return Ok(vec![addr]);
    }

    // 2. Bare IP address (IPv4 `192.168.1.20` or bare IPv6 `::1`).
    if let Ok(ip) = trimmed.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, default_port)]);
    }

    // 3. Bracketed IPv6 without port (`[::1]`).
    if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        if let Ok(ip) = inner.parse::<IpAddr>() {
            return Ok(vec![SocketAddr::new(ip, default_port)]);
        }
    }

    // 4. Hostname with or without port.
    let lookup_target = if trimmed.contains(':') {
        trimmed.to_string()
    } else {
        format!("{trimmed}:{default_port}")
    };

    let resolved = timeout(MANUAL_RESOLVE_TIMEOUT, tokio::net::lookup_host(&lookup_target))
        .await
        .map_err(|_| anyhow!("Timed out resolving {trimmed}"))?
        .map_err(|e| anyhow!("Can't resolve {trimmed}: {e}"))?;

    let mut addrs: Vec<SocketAddr> = resolved.collect();
    if addrs.is_empty() {
        return Err(anyhow!("No addresses found for {trimmed}"));
    }
    addrs.sort_by_key(|a| match a.ip() {
        IpAddr::V4(v4) if !v4.is_loopback() => 0,
        IpAddr::V4(_) => 1,
        IpAddr::V6(v6) if !v6.is_loopback() => 2,
        IpAddr::V6(_) => 3,
    });
    Ok(addrs)
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::path::PathBuf;
    use std::time::Instant;

    use seam_net::{
        JoinError, NetConfig, NetNode, UdpFaultConfig, DEFAULT_UDP_FALLBACK_TIMEOUT,
        DEFAULT_UDP_KEEPALIVE_INTERVAL,
    };
    use seam_proto::{DisplayInfo, Os};
    use uuid::Uuid;

    use super::*;
    use crate::mock::MockPlatform;
    use crate::{Engine, EngineStartOptions};

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("seam-sec-{label}-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn disp(id: u32) -> DisplayInfo {
        DisplayInfo {
            id,
            name: format!("Display {id}"),
            local_x: 0,
            local_y: 0,
            width: 1920,
            height: 1080,
            scale: 1.0,
            primary: true,
        }
    }

    fn opts(host_id: Uuid, host_name: &str) -> EngineStartOptions {
        EngineStartOptions {
            // These add several computers in a row; joining that closes by itself has its own tests.
            auto_close_joins: false,
            bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            enable_mdns: false,
            ping_interval: Duration::from_millis(100),
            peer_timeout: Duration::from_millis(500),
            udp_keepalive_interval: DEFAULT_UDP_KEEPALIVE_INTERVAL,
            udp_fallback_timeout: DEFAULT_UDP_FALLBACK_TIMEOUT,
            udp_fault: UdpFaultConfig::default(),
            ip_backoff: seam_net::IpBackoffConfig::default(),
            host_id: Some(host_id),
            host_name: Some(host_name.to_string()),
            ..EngineStartOptions::default()
        }
    }

    fn wait_until<F: FnMut() -> bool>(limit: Duration, mut cond: F) -> bool {
        let deadline = Instant::now() + limit;
        while !cond() {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        true
    }

    #[tokio::test]
    async fn resolve_manual_addrs_parses_host_and_host_port() {
        let v4_bare = resolve_manual_addrs("192.168.1.20", 24800).await.unwrap();
        assert_eq!(v4_bare, vec!["192.168.1.20:24800".parse().unwrap()]);

        let v4_port = resolve_manual_addrs("127.0.0.1:25000", 24800).await.unwrap();
        assert_eq!(v4_port, vec!["127.0.0.1:25000".parse().unwrap()]);

        let v6_bare = resolve_manual_addrs("::1", 24800).await.unwrap();
        assert_eq!(v6_bare, vec!["[::1]:24800".parse().unwrap()]);

        let v6_bracketed = resolve_manual_addrs("[::1]:25100", 24800).await.unwrap();
        assert_eq!(v6_bracketed, vec!["[::1]:25100".parse().unwrap()]);

        let localhost = resolve_manual_addrs("localhost", 24800).await.unwrap();
        assert!(!localhost.is_empty());
        assert!(localhost.iter().all(|a| a.port() == 24800));

        assert!(resolve_manual_addrs("   ", 24800).await.is_err());
    }

    /// Join with code + password succeeds; verifies exact camelCase Snapshot JSON schema
    /// (`space.{code, name, isOwner, ownerId, allowJoins, hasPassword, members[]}`, `notice`)
    /// and verifies `members[].os` uses the exact same values as `peers[].os`.
    #[test]
    fn join_with_code_and_password_ok_and_snapshot_json_schema() {
        let dir_a = temp_dir("pw-ok-a");
        let dir_b = temp_dir("pw-ok-b");
        let id_a = Uuid::from_u128(7001);
        let id_b = Uuid::from_u128(7002);

        let (_ma, ba) = MockPlatform::with_os(Os::Windows, vec![disp(1)]);
        let (_mb, bb) = MockPlatform::with_os(Os::MacOs, vec![disp(2)]);

        let engine_a = Engine::start_with_backend(dir_a.clone(), ba, opts(id_a, "OwnerPC")).unwrap();
        let engine_b = Engine::start_with_backend(dir_b.clone(), bb, opts(id_b, "MacBook")).unwrap();

        let code = engine_a
            .create_space("Studio", Some("correct-horse-battery".to_string()))
            .unwrap();
        let addr_a = engine_a.listen_addr().unwrap();

        // Plaintext password MUST NOT be stored in config.json!
        let raw_cfg = std::fs::read_to_string(Config::file_path(&dir_a)).unwrap();
        assert!(!raw_cfg.contains("correct-horse-battery"));

        engine_b
            .join_space_at(&code, Some("correct-horse-battery".to_string()), &[addr_a])
            .unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            let sa = engine_a.snapshot();
            let sb = engine_b.snapshot();
            sa.peers.iter().any(|p| p.id == id_b && p.online)
                && sb.peers.iter().any(|p| p.id == id_a && p.online)
                && sa.space.as_ref().is_some_and(|s| s.members.len() == 2)
                && sb.space.as_ref().is_some_and(|s| s.members.len() == 2)
        }));

        let snap_a = serde_json::to_value(engine_a.snapshot()).unwrap();
        let snap_b = serde_json::to_value(engine_b.snapshot()).unwrap();

        assert_eq!(snap_a["notice"], serde_json::Value::Null);
        assert_eq!(snap_a["space"]["code"], serde_json::json!(code));
        assert_eq!(snap_a["space"]["name"], serde_json::json!("Studio"));
        assert_eq!(snap_a["space"]["isOwner"], serde_json::json!(true));
        assert_eq!(snap_a["space"]["ownerId"], serde_json::json!(id_a.to_string()));
        assert_eq!(snap_a["space"]["allowJoins"], serde_json::json!(true));
        assert_eq!(snap_a["space"]["hasPassword"], serde_json::json!(true));

        assert_eq!(snap_b["space"]["isOwner"], serde_json::json!(false));
        assert_eq!(snap_b["space"]["ownerId"], serde_json::json!(id_a.to_string()));
        assert_eq!(snap_b["space"]["hasPassword"], serde_json::json!(true));

        // Verify members[].os matches peers[].os exact serialization ("Windows" / "MacOs").
        let members = snap_a["space"]["members"].as_array().unwrap();
        let peer_b = &snap_a["peers"][0];
        let member_b = members
            .iter()
            .find(|m| m["hostId"] == serde_json::json!(id_b.to_string()))
            .expect("member B in space.members");
        assert_eq!(member_b["name"], serde_json::json!("MacBook"));
        assert_eq!(member_b["os"], peer_b["os"]);
        assert_eq!(member_b["online"], serde_json::json!(true));

        // Unreachable manual address returns Err; reachable existing peer returns Ok.
        assert!(engine_a.connect_manual("127.0.0.1:1").is_err());
        assert!(engine_a
            .connect_manual(&engine_b.listen_addr().unwrap().to_string())
            .is_ok());

        engine_a.shutdown();
        engine_b.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    /// Wrong password and wrong code MUST return the exact same typed error: `"wrongCredentials"`.
    #[test]
    fn wrong_password_and_wrong_code_return_identical_wrong_credentials() {
        let dir_a = temp_dir("wrong-a");
        let dir_b = temp_dir("wrong-b");
        let id_a = Uuid::from_u128(7011);
        let id_b = Uuid::from_u128(7012);

        let (_ma, ba) = MockPlatform::with_os(Os::Windows, vec![disp(1)]);
        let (_mb, bb) = MockPlatform::with_os(Os::MacOs, vec![disp(2)]);

        let engine_a = Engine::start_with_backend(dir_a.clone(), ba, opts(id_a, "Owner")).unwrap();
        let engine_b = Engine::start_with_backend(dir_b.clone(), bb, opts(id_b, "Joiner")).unwrap();

        let code = engine_a
            .create_space("SecretDesk", Some("right-pw".to_string()))
            .unwrap();
        let addr_a = engine_a.listen_addr().unwrap();

        // 1. Right code, wrong password -> WrongCredentials ("wrongCredentials")
        let err_wrong_pw = engine_b
            .join_space_at(&code, Some("wrong-pw".to_string()), &[addr_a])
            .unwrap_err();
        assert_eq!(err_wrong_pw, JoinError::WrongCredentials);
        assert_eq!(err_wrong_pw.to_string(), "wrongCredentials");
        assert_eq!(
            serde_json::to_string(&err_wrong_pw).unwrap(),
            "\"wrongCredentials\""
        );

        // 2. Right code, missing password -> WrongCredentials
        let err_no_pw = engine_b.join_space_at(&code, None, &[addr_a]).unwrap_err();
        assert_eq!(err_no_pw, JoinError::WrongCredentials);

        // 3. Wrong code, right password -> identical WrongCredentials!
        let mut wrong_code = seam_net::generate_join_code();
        if wrong_code == code {
            wrong_code = seam_net::generate_join_code();
        }
        let err_wrong_code = engine_b
            .join_space_at(&wrong_code, Some("right-pw".to_string()), &[addr_a])
            .unwrap_err();
        assert_eq!(err_wrong_code, JoinError::WrongCredentials);
        assert_eq!(err_wrong_code.to_string(), err_wrong_pw.to_string());

        // Joiner must NOT have entered any Space.
        assert!(engine_b.snapshot().space.is_none());

        engine_a.shutdown();
        engine_b.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    /// `allow_joins = false` rejects new joiners with `"joinsClosed"` even with correct code +
    /// password, while an existing member can disconnect, restart, and reconnect normally.
    #[test]
    fn allow_joins_false_rejects_new_joiner_while_existing_member_reconnects() {
        let dir_a = temp_dir("closed-a");
        let dir_b = temp_dir("closed-b");
        let dir_c = temp_dir("closed-c");
        let id_a = Uuid::from_u128(7021);
        let id_b = Uuid::from_u128(7022);
        let id_c = Uuid::from_u128(7023);

        let (_ma, ba) = MockPlatform::with_os(Os::Windows, vec![disp(1)]);
        let (_mb, bb) = MockPlatform::with_os(Os::MacOs, vec![disp(2)]);
        let (_mc, bc) = MockPlatform::with_os(Os::MacOs, vec![disp(3)]);

        let engine_a = Engine::start_with_backend(dir_a.clone(), ba, opts(id_a, "Owner")).unwrap();
        let engine_b = Engine::start_with_backend(dir_b.clone(), bb, opts(id_b, "ExistingB")).unwrap();
        let engine_c = Engine::start_with_backend(dir_c.clone(), bc, opts(id_c, "NewC")).unwrap();

        let code = engine_a
            .create_space("LockedDesk", Some("pw123".to_string()))
            .unwrap();
        let addr_a = engine_a.listen_addr().unwrap();

        // B joins while allow_joins == true.
        engine_b
            .join_space_at(&code, Some("pw123".to_string()), &[addr_a])
            .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            engine_a.snapshot().peers.iter().any(|p| p.id == id_b && p.online)
        }));

        // Non-owner B cannot toggle allow_joins.
        assert!(engine_b.set_allow_joins(false).is_err());

        // Owner A closes joins!
        engine_a.set_allow_joins(false).unwrap();
        assert!(!engine_a.snapshot().space.as_ref().unwrap().allow_joins);
        assert!(wait_until(Duration::from_secs(3), || {
            engine_b
                .snapshot()
                .space
                .as_ref()
                .is_some_and(|s| !s.allow_joins)
        }));

        // New joiner C with CORRECT code + password is rejected with JoinsClosed!
        let err_c = engine_c
            .join_space_at(&code, Some("pw123".to_string()), &[addr_a])
            .unwrap_err();
        assert_eq!(err_c, JoinError::JoinsClosed);
        assert_eq!(err_c.to_string(), "joinsClosed");
        assert!(engine_c.snapshot().space.is_none());

        // Wrong password while allow_joins == false STILL returns WrongCredentials (doesn't leak).
        let err_c_bad = engine_c
            .join_space_at(&code, Some("wrong".to_string()), &[addr_a])
            .unwrap_err();
        assert_eq!(err_c_bad, JoinError::WrongCredentials);

        // Existing member B shuts down, restarts, and reconnects normally even with allow_joins == false!
        engine_b.shutdown();
        let (_mb2, bb2) = MockPlatform::with_os(Os::MacOs, vec![disp(2)]);
        let engine_b2 =
            Engine::start_with_backend(dir_b.clone(), bb2, opts(id_b, "ExistingB")).unwrap();
        engine_b2.connect_manual(&addr_a.to_string()).unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            engine_a.snapshot().peers.iter().any(|p| p.id == id_b && p.online)
                && engine_b2.snapshot().peers.iter().any(|p| p.id == id_a && p.online)
        }));

        engine_a.shutdown();
        engine_b2.shutdown();
        engine_c.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        let _ = std::fs::remove_dir_all(&dir_c);
    }

    /// When the owner is offline and only a non-owner member is reachable, joining through the
    /// non-owner's address returns `"ownerOffline"` regardless of password (SEAM-08-12: non-owners
    /// do not keep `join_psk` and reject `CONN_MODE_JOIN` before verifying credentials).
    #[test]
    fn owner_offline_returns_owner_offline_error() {
        let dir_a = temp_dir("offline-owner-a");
        let dir_b = temp_dir("offline-owner-b");
        let dir_c = temp_dir("offline-owner-c");
        let id_a = Uuid::from_u128(7031);
        let id_b = Uuid::from_u128(7032);
        let id_c = Uuid::from_u128(7033);

        let (_ma, ba) = MockPlatform::with_os(Os::Windows, vec![disp(1)]);
        let (_mb, bb) = MockPlatform::with_os(Os::MacOs, vec![disp(2)]);
        let (_mc, bc) = MockPlatform::with_os(Os::MacOs, vec![disp(3)]);

        let engine_a = Engine::start_with_backend(dir_a.clone(), ba, opts(id_a, "Owner")).unwrap();
        let engine_b = Engine::start_with_backend(dir_b.clone(), bb, opts(id_b, "MemberB")).unwrap();
        let engine_c = Engine::start_with_backend(dir_c.clone(), bc, opts(id_c, "JoinerC")).unwrap();

        let code = engine_a
            .create_space("OfflineOwnerTest", Some("pass".to_string()))
            .unwrap();
        let addr_a = engine_a.listen_addr().unwrap();

        engine_b
            .join_space_at(&code, Some("pass".to_string()), &[addr_a])
            .unwrap();
        let addr_b = engine_b.listen_addr().unwrap();

        // Owner goes offline!
        engine_a.shutdown();

        // Joining via online non-owner member B with correct creds -> OwnerOffline!
        let err = engine_c
            .join_space_at(&code, Some("pass".to_string()), &[addr_b])
            .unwrap_err();
        assert_eq!(err, JoinError::OwnerOffline);
        assert_eq!(err.to_string(), "ownerOffline");

        // Joining via online non-owner member B with WRONG password also returns OwnerOffline
        // (non-owner has no join_psk and must not act as a credential oracle).
        let err_bad = engine_c
            .join_space_at(&code, Some("nope".to_string()), &[addr_b])
            .unwrap_err();
        assert_eq!(err_bad, JoinError::OwnerOffline);

        engine_b.shutdown();
        engine_c.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        let _ = std::fs::remove_dir_all(&dir_c);
    }

    #[test]
    fn non_owner_drops_join_psk_on_save_and_load_while_owner_restart_keeps_working() {
        let dir_a = temp_dir("seam12-owner");
        let dir_b = temp_dir("seam12-member");
        let dir_c = temp_dir("seam12-joiner");
        let id_a = Uuid::from_u128(7091);
        let id_b = Uuid::from_u128(7092);
        let id_c = Uuid::from_u128(7093);

        let (_ma, ba) = MockPlatform::with_os(Os::Windows, vec![disp(1)]);
        let (_mb, bb) = MockPlatform::with_os(Os::MacOs, vec![disp(2)]);
        let engine_a = Engine::start_with_backend(dir_a.clone(), ba, opts(id_a, "Owner")).unwrap();
        let engine_b = Engine::start_with_backend(dir_b.clone(), bb, opts(id_b, "MemberB")).unwrap();

        let code = engine_a
            .create_space("CredScope", Some("secret-pw".to_string()))
            .unwrap();
        let addr_a = engine_a.listen_addr().unwrap();

        engine_b
            .join_space_at(&code, Some("secret-pw".to_string()), &[addr_a])
            .unwrap();

        // 1. Newly joined non-owner B must NOT persist join_psk_hex on disk or in membership.
        let b_cfg = Config::load_or_create(&dir_b, None, None).unwrap();
        let b_space = b_cfg.space.as_ref().expect("member config must have Space");
        assert!(
            b_space.join_psk_hex.is_none(),
            "non-owner must not persist join_psk_hex"
        );
        let b_mem = membership_from_config(b_space, engine_b.identity()).unwrap();
        assert!(b_mem.join_psk.is_none());
        assert!(b_mem.join_code_tag_hex.is_none());
        assert!(!b_mem.is_owner);

        // 2. Simulate an existing pre-0.8 non-owner config.json that still had join_psk_hex set,
        //    then restart B and verify it is scrubbed from disk and memory on load!
        engine_b.shutdown();
        let mut legacy_b_cfg = Config::load_or_create(&dir_b, None, None).unwrap();
        legacy_b_cfg.space.as_mut().unwrap().join_psk_hex = Some("ab".repeat(32));
        legacy_b_cfg.save(&dir_b).unwrap();

        let (_mb2, bb2) = MockPlatform::with_os(Os::MacOs, vec![disp(2)]);
        let engine_b2 =
            Engine::start_with_backend(dir_b.clone(), bb2, opts(id_b, "MemberB")).unwrap();
        let reloaded_b_cfg = Config::load_or_create(&dir_b, None, None).unwrap();
        assert!(
            reloaded_b_cfg.space.as_ref().unwrap().join_psk_hex.is_none(),
            "startup must scrub legacy join_psk_hex from non-owner config on disk"
        );
        let reloaded_b_mem =
            membership_from_config(reloaded_b_cfg.space.as_ref().unwrap(), engine_b2.identity())
                .unwrap();
        assert!(reloaded_b_mem.join_psk.is_none());
        assert!(reloaded_b_mem.join_code_tag_hex.is_none());

        // 3. Owner A restarts and MUST still retain join_psk_hex and admit new computer C!
        engine_a.shutdown();
        let a_cfg = Config::load_or_create(&dir_a, None, None).unwrap();
        assert!(
            a_cfg.space.as_ref().unwrap().join_psk_hex.is_some(),
            "owner must keep join_psk_hex across restart"
        );

        let (_ma2, ba2) = MockPlatform::with_os(Os::Windows, vec![disp(1)]);
        let engine_a2 =
            Engine::start_with_backend(dir_a.clone(), ba2, opts(id_a, "Owner")).unwrap();
        let addr_a2 = engine_a2.listen_addr().unwrap();

        let (_mc, bc) = MockPlatform::with_os(Os::MacOs, vec![disp(3)]);
        let engine_c =
            Engine::start_with_backend(dir_c.clone(), bc, opts(id_c, "JoinerC")).unwrap();
        engine_c
            .join_space_at(&code, Some("secret-pw".to_string()), &[addr_a2])
            .expect("owner must still admit new joiners after restart");

        engine_a2.shutdown();
        engine_b2.shutdown();
        engine_c.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        let _ = std::fs::remove_dir_all(&dir_c);
    }

    /// Removing a member causes:
    /// 1. The removed member's engine to leave the Space automatically and set `notice == "removed"`
    ///    (cleared by `dismiss_notice()`).
    /// 2. The removed member's static key to be rejected everywhere (both by owner A AND by
    ///    remaining member C), even if a rogue copy still holds the old `member_psk` and old `SpaceState`.
    #[test]
    fn removed_member_leaves_with_notice_and_is_rejected_everywhere() {
        let dir_a = temp_dir("rem-a");
        let dir_b = temp_dir("rem-b");
        let dir_c = temp_dir("rem-c");
        let id_a = Uuid::from_u128(7041);
        let id_b = Uuid::from_u128(7042);
        let id_c = Uuid::from_u128(7043);

        let (_ma, ba) = MockPlatform::with_os(Os::Windows, vec![disp(1)]);
        let (_mb, bb) = MockPlatform::with_os(Os::MacOs, vec![disp(2)]);
        let (_mc, bc) = MockPlatform::with_os(Os::MacOs, vec![disp(3)]);

        let engine_a = Engine::start_with_backend(dir_a.clone(), ba, opts(id_a, "OwnerA")).unwrap();
        let engine_b = Engine::start_with_backend(dir_b.clone(), bb, opts(id_b, "MemberB")).unwrap();
        let engine_c = Engine::start_with_backend(dir_c.clone(), bc, opts(id_c, "MemberC")).unwrap();

        let code = engine_a.create_space("TeamSpace", None).unwrap();
        let addr_a = engine_a.listen_addr().unwrap();

        engine_b.join_space_at(&code, None, &[addr_a]).unwrap();
        engine_c.join_space_at(&code, None, &[addr_a]).unwrap();
        let addr_c = engine_c.listen_addr().unwrap();
        engine_b.connect_manual(&addr_c.to_string()).unwrap();

        assert!(wait_until(Duration::from_secs(5), || {
            engine_a.snapshot().peers.iter().filter(|p| p.online).count() == 2
                && engine_b.snapshot().peers.iter().filter(|p| p.online).count() == 2
                && engine_c.snapshot().peers.iter().filter(|p| p.online).count() == 2
        }));

        // Snapshot B's pre-removal credentials so we can test a rogue reconnect with B's old key!
        let b_cfg_before = Config::load_or_create(&dir_b, None, None).unwrap();
        let b_identity = engine_b.identity().clone();
        let b_old_membership =
            membership_from_config(b_cfg_before.space.as_ref().unwrap(), &b_identity).unwrap();

        // Non-owner C cannot remove B; owner A cannot remove self.
        assert!(engine_c.remove_member(id_b).is_err());
        assert!(engine_a.remove_member(id_a).is_err());

        // Owner A removes B!
        engine_a.remove_member(id_b).unwrap();

        // B's engine automatically leaves the Space and sets notice == "removed"!
        assert!(
            wait_until(Duration::from_secs(5), || {
                let sb = engine_b.snapshot();
                sb.space.is_none() && sb.notice == Some(EngineNotice::Removed)
            }),
            "removed member B must leave Space and set notice=removed; got {:?}",
            engine_b.snapshot().notice
        );
        let snap_b_json = serde_json::to_value(engine_b.snapshot()).unwrap();
        assert_eq!(snap_b_json["notice"], serde_json::json!("removed"));
        assert_eq!(snap_b_json["space"], serde_json::Value::Null);

        // `dismiss_notice()` clears it to null.
        engine_b.dismiss_notice();
        assert_eq!(engine_b.snapshot().notice, None);

        // Wait until C has also adopted the removal SpaceState and disconnected B.
        assert!(wait_until(Duration::from_secs(5), || {
            let sc = engine_c.snapshot();
            sc.space
                .as_ref()
                .is_some_and(|s| !s.members.iter().any(|m| m.host_id == id_b))
                && !sc.peers.iter().any(|p| p.id == id_b && p.online)
        }));

        // Now launch a rogue NetNode using B's old static key + old member_psk + old SpaceState
        // and verify BOTH Owner A and Member C reject it!
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let rogue_host = HostInfo {
                id: id_b,
                name: "RogueB".to_string(),
                os: Os::MacOs,
                displays: Vec::new(),
            };
            let mut cfg = NetConfig::new(rogue_host, b_identity, b_old_membership);
            cfg.bind_addr = Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0));
            cfg.port = 0;
            cfg.enable_mdns = false;
            let (rogue, _rx) = NetNode::start(cfg).await.unwrap();

            assert!(
                rogue.connect_manual_wait(addr_a).await.is_err(),
                "Owner A must reject removed member B's static key"
            );
            assert!(
                rogue.connect_manual_wait(addr_c).await.is_err(),
                "Member C must reject removed member B's static key"
            );
            rogue.shutdown();
        });

        engine_a.shutdown();
        engine_b.shutdown();
        engine_c.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        let _ = std::fs::remove_dir_all(&dir_c);
    }

    /// Changing the password (and regenerating the code):
    /// - Existing members keep working without needing the new password/code (even after restart!).
    /// - New joiners fail with the old password/code (`"wrongCredentials"`) and succeed with the new.
    /// - `change_password(None)` removes the password (`hasPassword == false`).
    #[test]
    fn change_password_and_regenerate_code_keep_existing_members_while_new_join_needs_new_creds() {
        let dir_a = temp_dir("chpw-a");
        let dir_b = temp_dir("chpw-b");
        let dir_c = temp_dir("chpw-c");
        let dir_d = temp_dir("chpw-d");
        let id_a = Uuid::from_u128(7051);
        let id_b = Uuid::from_u128(7052);
        let id_c = Uuid::from_u128(7053);
        let id_d = Uuid::from_u128(7054);

        let (_ma, ba) = MockPlatform::with_os(Os::Windows, vec![disp(1)]);
        let (_mb, bb) = MockPlatform::with_os(Os::MacOs, vec![disp(2)]);
        let (_mc, bc) = MockPlatform::with_os(Os::MacOs, vec![disp(3)]);
        let (_md, bd) = MockPlatform::with_os(Os::Windows, vec![disp(4)]);

        let engine_a = Engine::start_with_backend(dir_a.clone(), ba, opts(id_a, "OwnerA")).unwrap();
        let engine_b = Engine::start_with_backend(dir_b.clone(), bb, opts(id_b, "MemberB")).unwrap();
        let engine_c = Engine::start_with_backend(dir_c.clone(), bc, opts(id_c, "NewC")).unwrap();
        let engine_d = Engine::start_with_backend(dir_d.clone(), bd, opts(id_d, "NewD")).unwrap();

        let old_code = engine_a
            .create_space("RotatingSpace", Some("old-pw".to_string()))
            .unwrap();
        let addr_a = engine_a.listen_addr().unwrap();

        engine_b
            .join_space_at(&old_code, Some("old-pw".to_string()), &[addr_a])
            .unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            engine_a.snapshot().peers.iter().any(|p| p.id == id_b && p.online)
        }));

        // Non-owner cannot change password.
        assert!(engine_b.change_password(Some("hack".to_string())).is_err());

        // Owner changes password to "new-pw"!
        engine_a
            .change_password(Some("new-pw".to_string()))
            .unwrap();
        assert!(engine_a.snapshot().space.as_ref().unwrap().has_password);

        // Existing member B stays connected AND can restart and reconnect WITHOUT knowing "new-pw"!
        assert!(engine_a.snapshot().peers.iter().any(|p| p.id == id_b && p.online));
        engine_b.shutdown();
        let (_mb2, bb2) = MockPlatform::with_os(Os::MacOs, vec![disp(2)]);
        let engine_b2 =
            Engine::start_with_backend(dir_b.clone(), bb2, opts(id_b, "MemberB")).unwrap();
        engine_b2.connect_manual(&addr_a.to_string()).unwrap();
        assert!(wait_until(Duration::from_secs(5), || {
            engine_a.snapshot().peers.iter().any(|p| p.id == id_b && p.online)
        }));

        // New joiner C fails with old password, succeeds with new password!
        assert_eq!(
            engine_c
                .join_space_at(&old_code, Some("old-pw".to_string()), &[addr_a])
                .unwrap_err(),
            JoinError::WrongCredentials
        );
        engine_c
            .join_space_at(&old_code, Some("new-pw".to_string()), &[addr_a])
            .unwrap();

        // Owner removes password (`None`) -> hasPassword becomes false, new joiner D joins without pw!
        engine_a.change_password(None).unwrap();
        assert!(!engine_a.snapshot().space.as_ref().unwrap().has_password);
        assert!(wait_until(Duration::from_secs(3), || {
            engine_b2
                .snapshot()
                .space
                .as_ref()
                .is_some_and(|s| !s.has_password)
        }));

        // Owner regenerates join code with password -> old code fails, new code works, existing B stays!
        let new_code = engine_a
            .regenerate_code(Some("regen-pw".to_string()))
            .unwrap();
        assert_ne!(new_code, old_code);
        assert_eq!(
            engine_d
                .join_space_at(&old_code, None, &[addr_a])
                .unwrap_err(),
            JoinError::WrongCredentials
        );
        engine_d
            .join_space_at(&new_code, Some("regen-pw".to_string()), &[addr_a])
            .unwrap();
        assert!(engine_a.snapshot().peers.iter().any(|p| p.id == id_b && p.online));

        engine_a.shutdown();
        engine_b2.shutdown();
        engine_c.shutdown();
        engine_d.shutdown();
        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
        let _ = std::fs::remove_dir_all(&dir_c);
        let _ = std::fs::remove_dir_all(&dir_d);
    }

    /// Legacy v0.1 / v0.2-alpha owner-less Space in `config.json` is cleared on startup and sets
    /// the one-time `notice: "spaceReset"` until dismissed via `dismiss_notice()`.
    #[test]
    fn v01_migration_resets_ownerless_space_and_sets_space_reset_notice() {
        let dir = temp_dir("v01-migrate");
        let id = Uuid::from_u128(7061);
        let legacy_json = format!(
            r#"{{
                "hostId": "{id}",
                "hostName": "LegacyPC",
                "space": {{ "code": "K7QF2-M9X01", "name": "OldDesk" }},
                "options": {{ "swapCmdCtrl": true }}
            }}"#
        );
        std::fs::write(Config::file_path(&dir), legacy_json).unwrap();

        let (_m, backend) = MockPlatform::with_os(Os::Windows, vec![disp(1)]);
        let engine = Engine::start_with_backend(dir.clone(), backend, opts(id, "LegacyPC")).unwrap();

        let snap = engine.snapshot();
        assert!(snap.space.is_none(), "legacy v0.1 space must be cleared");
        assert_eq!(snap.notice, Some(EngineNotice::SpaceReset));
        let snap_json = serde_json::to_value(&snap).unwrap();
        assert_eq!(snap_json["notice"], serde_json::json!("spaceReset"));
        assert_eq!(snap_json["space"], serde_json::Value::Null);

        engine.dismiss_notice();
        assert_eq!(engine.snapshot().notice, None);
        engine.shutdown();

        // After restart, the one-time notice stays dismissed!
        let (_m2, backend2) = MockPlatform::with_os(Os::Windows, vec![disp(1)]);
        let engine2 =
            Engine::start_with_backend(dir.clone(), backend2, opts(id, "LegacyPC")).unwrap();
        assert_eq!(engine2.snapshot().notice, None);
        assert!(engine2.snapshot().space.is_none());
        engine2.shutdown();

        let _ = std::fs::remove_dir_all(&dir);
    }
}

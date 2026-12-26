//! Optional extra connect on a previously authenticated path. The winner
//! still has to pass the normal membership handshake. No addresses leave memory.
use super::{connect_first, SharedState, DIAL_CONNECT_TIMEOUT};
use crate::path::DialRoute;
use seam_proto::HostId;
use std::collections::{HashMap, HashSet};
use std::future::{poll_fn, Future};
use std::net::SocketAddr;
use std::sync::Mutex;
use std::task::Poll;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{Notify, RwLock, RwLockReadGuard};
use tokio::time::timeout;

/// SEAM_DIAL_LAN=on permits one extra concurrent TCP connect per member per
/// minute at reconnect. A stale LAN endpoint that accepts TCP but never
/// authenticates can cost the existing handshake timeout. Off by default.
const DIAL_LAN_DEFAULT: bool = false;
const COOLDOWN: Duration = Duration::from_secs(60);
const HISTORY: usize = 4;

pub(super) fn enabled(value: Option<&str>) -> bool {
    #[cfg(test)]
    if let Ok(on) = TEST_SWITCH.try_with(|on| *on) {
        return on;
    }
    match value {
        Some("on") => true,
        Some("off") => false,
        _ => DIAL_LAN_DEFAULT,
    }
}

#[cfg(test)]
tokio::task_local! {
    pub(super) static TEST_SWITCH: bool;
    pub(super) static TEST_ROUTE: TestRoute;
}

#[cfg(test)]
#[derive(Clone)]
pub(super) struct TestRoute {
    pub(super) direct: SocketAddr,
    pub(super) interrupt: Option<std::sync::Arc<Interruption>>,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct Interruption {
    extra_started: Notify,
    pub(super) first_failed: Notify,
}

#[cfg(test)]
impl TestRoute {
    pub(super) fn classify(&self, addr: SocketAddr) -> Option<DialRoute> {
        use std::net::{Ipv4Addr, Ipv6Addr};
        Some(if addr == self.direct {
            DialRoute::new(Ipv6Addr::LOCALHOST.into(), 2, true)
        } else {
            DialRoute::new(Ipv4Addr::LOCALHOST.into(), 3, true)
        })
    }

    async fn attempt(
        addr: SocketAddr,
        first: SocketAddr,
        extra: bool,
    ) -> Result<TcpStream, AttemptError> {
        if let Ok(route) = TEST_ROUTE.try_with(Clone::clone) {
            // Hold the first slot while classification runs. For preemption,
            // finish the first attempt before the manual dial interrupts.
            match (addr == first, extra, route.interrupt) {
                (true, _, None) => return std::future::pending().await,
                (true, _, Some(sync)) => {
                    sync.extra_started.notified().await;
                    sync.first_failed.notify_one();
                    return Err(AttemptError::Failed);
                }
                (_, true, Some(sync)) => {
                    sync.extra_started.notify_one();
                    return std::future::pending().await;
                }
                _ => {}
            }
        }
        open(addr).await
    }
}

#[derive(Default)]
struct Member {
    endpoints: Vec<SocketAddr>,
    last_race: Option<Instant>,
}

#[derive(Default)]
pub(super) struct Registry {
    peers: Mutex<HashMap<HostId, Member>>,
    // A manual connect may not yet know its peer. Let it preempt an
    // extra attempt and exclude races until its handshake finishes.
    manual: RwLock<()>,
    preempt: Notify,
}

impl Registry {
    pub(super) fn authenticated(
        &self,
        id: HostId,
        addr: SocketAddr,
        outbound: bool,
        hello_port: u16,
    ) {
        // The inbound source port is ephemeral. Hello authenticates the
        // shared UDP/TCP listening port, independently of advertisements.
        let port = if outbound { addr.port() } else { hello_port };
        if port != 0 {
            self.record(id, SocketAddr::new(addr.ip().to_canonical(), port));
        }
    }

    pub(super) fn record(&self, id: HostId, addr: SocketAddr) {
        let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        let endpoints = &mut peers.entry(id).or_default().endpoints;
        endpoints.retain(|a| *a != addr);
        endpoints.insert(0, addr);
        endpoints.truncate(HISTORY);
    }

    pub(super) fn handshake_failed(&self, id: HostId, addr: SocketAddr) {
        let addr = SocketAddr::new(addr.ip().to_canonical(), addr.port());
        let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(member) = peers.get_mut(&id) {
            // Keep last_race even if this was the only endpoint.
            member.endpoints.retain(|a| *a != addr);
        }
    }

    pub(super) fn retain(&self, members: &HashSet<HostId>) {
        self.peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|id, _| members.contains(id));
    }

    pub(super) fn forget(&self, id: HostId) {
        self.peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }

    pub(super) async fn manual(&self) -> RwLockReadGuard<'_, ()> {
        if let Ok(guard) = self.manual.try_read() {
            return guard;
        }
        self.preempt.notify_waiters();
        self.manual.read().await
    }

    pub(super) fn known(&self, id: HostId, now: Instant) -> Option<Vec<SocketAddr>> {
        let peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        let member = peers.get(&id)?;
        if member
            .last_race
            .is_some_and(|at| now.saturating_duration_since(at) < COOLDOWN)
        {
            return None;
        }
        Some(member.endpoints.clone())
    }

    pub(super) fn reserve(
        &self,
        id: HostId,
        addr: SocketAddr,
        now: Instant,
    ) -> Option<tokio::sync::RwLockWriteGuard<'_, ()>> {
        let guard = self.manual.try_write().ok()?;
        let mut peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        let member = peers.get_mut(&id)?;
        if !member.endpoints.contains(&addr)
            || member
                .last_race
                .is_some_and(|at| now.saturating_duration_since(at) < COOLDOWN)
        {
            return None;
        }
        member.last_race = Some(now);
        Some(guard)
    }
}

// Only routes to already listed candidates are inspected. Neither an mDNS
// announcement nor a private prefix grants any preference by itself.
pub(super) fn select(
    known: &[SocketAddr],
    candidates: &[SocketAddr],
    active: bool,
    mut route: impl FnMut(SocketAddr) -> Option<DialRoute>,
) -> Option<SocketAddr> {
    if active || candidates.len() < 2 {
        return None;
    }
    let first = candidates[0];
    if !known.contains(&first) {
        return None;
    }
    let primary = route(first)?;
    if !primary.tunnel {
        return None;
    }
    let mut choice = None;
    for &other in &candidates[1..] {
        if !known.contains(&other) {
            continue;
        }
        let r = route(other)?;
        if r.direct && r.source != primary.source {
            choice = Some((other, r.source));
            break;
        }
    }
    let (lan, source) = choice?;
    // An ordinary attempt using the extra attempt's source could fill
    // both per-source inbound slots at an older peer.
    for &other in &candidates[1..] {
        if other != lan && route(other)?.source == source {
            return None;
        }
    }
    Some(lan)
}

pub(super) async fn connect(
    shared: &SharedState,
    id: HostId,
    candidates: &[SocketAddr],
    active: bool,
) -> Option<(SocketAddr, TcpStream)> {
    let normal = || connect_first(candidates, shared.dial_stagger);
    let (Some(registry), Some(stagger)) = (&shared.dial_lan, shared.dial_stagger) else {
        return normal().await;
    };
    if active || candidates.len() < 2 {
        return normal().await;
    }
    let Some(known) = registry.known(id, Instant::now()) else {
        return normal().await;
    };
    if !known.contains(&candidates[0]) || !candidates[1..].iter().any(|a| known.contains(a)) {
        return normal().await;
    }
    // The existing first attempt and its stagger do not wait for route
    // enumeration. If the first slot ends during lookup, skip the extra.
    let list = candidates.to_vec();
    #[cfg(test)]
    let fixture = TEST_ROUTE.try_with(Clone::clone).ok();
    let plan = async {
        let lan = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some(route) = fixture {
                return select(&known, &list, false, |addr| route.classify(addr));
            }
            select(&known, &list, false, crate::path::dial_route)
        })
        .await
        .ok()??;
        let preempt = registry.preempt.notified();
        if shared.is_shutdown() || shared.peers.read().expect("peers lock").contains_key(&id) {
            return None;
        }
        let permit = registry.reserve(id, lan, Instant::now())?;
        Some((lan, (permit, preempt)))
    };
    let attempt = race(candidates, plan, stagger, |addr, extra| async move {
        #[cfg(test)]
        let connect = TestRoute::attempt(addr, candidates[0], extra.is_some());
        #[cfg(not(test))]
        let connect = open(addr);
        if let Some((_permit, preempt)) = extra {
            tokio::select! {
                biased;
                _ = preempt => Err(AttemptError::Preempted),
                result = connect => result,
            }
        } else {
            connect.await
        }
    });
    tokio::select! {
        biased;
        _ = shared.shutdown_notify.notified() => None,
        result = attempt => result,
    }
}

#[derive(Debug)]
pub(super) enum AttemptError {
    Failed,
    Preempted,
}

pub(super) async fn open(addr: SocketAddr) -> Result<TcpStream, AttemptError> {
    timeout(DIAL_CONNECT_TIMEOUT, TcpStream::connect(addr))
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or(AttemptError::Failed)
}

/// Poll in preference order. No tasks own sockets. Dropping this future
/// closes all losers before the caller can send a handshake byte.
pub(super) async fn race<T, P, F: Future<Output = Result<T, AttemptError>>>(
    candidates: &[SocketAddr],
    plan: impl Future<Output = Option<(SocketAddr, P)>>,
    stagger: Duration,
    mut start: impl FnMut(SocketAddr, Option<P>) -> F,
) -> Option<(SocketAddr, T)> {
    let (&first, rest) = candidates.split_first()?;
    let mut rest = rest.to_vec();
    let mut pending = vec![(first, Box::pin(start(first, None)))];
    let mut deciding = true;
    let mut extra = None;
    let delay = tokio::time::sleep(stagger);
    tokio::pin!(plan, delay);
    while !pending.is_empty() {
        let poll = poll_fn(|cx| {
            for (i, (_, f)) in pending.iter_mut().enumerate() {
                if let Poll::Ready(result) = f.as_mut().poll(cx) {
                    return Poll::Ready((i, result));
                }
            }
            Poll::Pending
        });
        tokio::select! {
            biased;
            choice = &mut plan, if deciding => {
                deciding = false;
                if let Some((addr, token)) = choice {
                    rest.retain(|a| *a != addr);
                    pending.insert(0, (addr, Box::pin(start(addr, Some(token)))));
                    extra = Some(addr);
                }
                continue;
            }
            (index, result) = poll => {
                let (addr, _) = pending.remove(index);
                match result {
                    Ok(socket) => return Some((addr, socket)),
                    Err(AttemptError::Preempted) => rest.push(addr),
                    Err(AttemptError::Failed) => {}
                }
                if Some(addr) == extra {
                    extra = None;
                    // Keep the ordinary stagger, unless no other attempt
                    // is left to advance it after a manual interruption.
                    if !pending.is_empty() { continue; }
                }
            }
            _ = &mut delay, if !rest.is_empty() => {}
        }
        deciding = false;
        if !rest.is_empty() {
            let next = rest.remove(0);
            pending.push((next, Box::pin(start(next, None))));
            delay.set(tokio::time::sleep(stagger));
        }
    }
    None
}

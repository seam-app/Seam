//! Connection-local observations. No field here participates in routing or replay.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

// A single declaration drives the writer and Save logs allowlist. Durations use
// value + 1 internally so a measured zero is distinct from an empty window.
macro_rules! counters {
    ($($count:ident),* ; $($peak:ident),* ; $($tail:ident),*) => {
        pub const COLUMNS: &[&str] = &[$(stringify!($count),)* $(stringify!($peak),)* $(stringify!($tail),)*];
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct Sample {
            /// Internal episode clock, absent from COLUMNS and values().
            pub peer_udp_report_age_us: i64,
            $(pub $count: i64,)* $(pub $peak: i64,)* $(pub $tail: i64,)*
        }
        impl Default for Sample {
            fn default() -> Self {
                Self { peer_udp_report_age_us: -1, $($count: 0,)* $($peak: -1,)* $($tail: 0,)* }
            }
        }
        impl Sample {
            pub fn values(self) -> [i64; COLUMNS.len()] {
                [$(self.$count,)* $(self.$peak,)* $(self.$tail,)*]
            }
        }
        #[derive(Debug, Default)]
        struct Window {
            $($count: AtomicU64,)* $($peak: AtomicU64,)* $($tail: AtomicU64,)*
        }
        impl Window {
            fn take(&self) -> Sample {
                Sample {
                    peer_udp_report_age_us: -1,
                    $($count: self.$count.swap(0, Relaxed) as i64,)*
                    $($peak: (self.$peak.swap(0, Relaxed) as i64).saturating_sub(1),)*
                    $($tail: self.$tail.swap(0, Relaxed) as i64,)*
                }
            }
        }
    };
}

// Append columns only at the end from beta.6 onward. Long rotated headers must be exact prefixes.
counters! {
    udp_gap_ge100_n, tcp_gap_ge100_n, overwritten_n, unmatched_n, late_rtt_n,
    motion_rx_n, calls_n, ordinary_calls_n, early_calls_n, age_ge100_n, age_ge500_n,
    age_ge2000_n, drops_n, noop_n, invalid_n, censored_n, pending_n,
    udp_ka_tx_n, udp_motion_tx_n, udp_probe_tx_n, udp_aux_tx_n,
    udp_busy_n, udp_denied_n, udp_route_n, udp_other_n, udp_accept_n,
    udp_source_n, udp_format_n, udp_auth_n, udp_replay_n, udp_unassigned_n,
    rx_ping_yes_n, rx_ping_no_n, rx_pong_yes_n, rx_pong_no_n,
    tx_ping_yes_n, tx_ping_no_n, tx_pong_yes_n, tx_pong_no_n,
    pong_rejected_n, transport_switch_n, reconnects, path_changes;
    tcp_kind, udp_kind, if_kind,
    last_udp_input_us, transport_age_us, udp_port_changed,
    udp_motion_gap_all_max_us, tcp_motion_gap_all_max_us, udp_open_gap_us, tcp_open_gap_us,
    late_rtt_max_us, pending_oldest_us, rx_to_call_max_us, call_duration_max_us,
    pending_oldest_motion_us, ordinary_age_max_us, early_age_max_us;
    retired_ping_n, peer_udp_report, call_duration_sum_us
}

#[derive(Debug)]
pub struct Gauges {
    start: Instant,
    last: [AtomicU64; 2],
    oldest_ping: AtomicU64,
    w: Window,
    pending: Box<[AtomicU64]>,
    cursor: AtomicU64,
    last_input: AtomicU64,
    transport: AtomicU64,
    report: AtomicU64,
    changed: AtomicU64,
}

impl Default for Gauges {
    fn default() -> Self {
        Self {
            start: Instant::now(),
            last: Default::default(),
            oldest_ping: AtomicU64::new(0),
            w: Window::default(),
            pending: (0..8192).map(|_| AtomicU64::new(0)).collect(),
            cursor: AtomicU64::new(0),
            last_input: AtomicU64::new(0),
            transport: AtomicU64::new(1 << 2),
            report: AtomicU64::new(0),
            changed: AtomicU64::new(0),
        }
    }
}

fn age(now: u64, stamp: u64) -> i64 {
    if stamp == 0 {
        -1
    } else {
        now.saturating_sub(stamp) as i64
    }
}

impl Gauges {
    fn stamp(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.start).as_micros() as u64 + 1
    }

    pub(crate) fn motion(&self, tcp: bool, at: Instant) {
        let now = self.stamp(at);
        let last = self.last[tcp as usize].swap(now, Relaxed);
        if last != 0 {
            let gap = now.saturating_sub(last);
            let (max, n) = if tcp {
                (&self.w.tcp_motion_gap_all_max_us, &self.w.tcp_gap_ge100_n)
            } else {
                (&self.w.udp_motion_gap_all_max_us, &self.w.udp_gap_ge100_n)
            };
            max.fetch_max(gap + 1, Relaxed);
            if gap >= 100_000 {
                n.fetch_add(1, Relaxed);
            }
        }
    }

    pub fn take(&self, at: Instant) -> Sample {
        self.take_with_transport(at).1
    }

    pub(crate) fn take_with_transport(&self, at: Instant) -> (u8, Sample) {
        let now = self.stamp(at);
        let mut row = self.w.take();
        // Only the reporting tick walks the table. Slots are single-owner.
        // Before the first receipt there is no table traffic to inspect.
        if self.cursor.load(Relaxed) != 0 {
            for slot in &self.pending {
                let stamp = slot.load(Relaxed);
                if stamp != 0 {
                    row.pending_n += 1;
                    row.pending_oldest_motion_us =
                        row.pending_oldest_motion_us.max(age(now, stamp));
                }
            }
        }
        row.udp_open_gap_us = age(now, self.last[0].load(Relaxed));
        row.tcp_open_gap_us = age(now, self.last[1].load(Relaxed));
        row.last_udp_input_us = age(now, self.last_input.load(Relaxed));
        let transport = self.transport.load(Relaxed);
        row.transport_age_us = age(now, transport >> 2);
        let report = self.report.load(Relaxed);
        row.peer_udp_report = (report & 3) as i64;
        row.peer_udp_report_age_us = age(now, report >> 2);
        row.udp_port_changed = self.changed.load(Relaxed) as i64 - 1;
        row.pending_oldest_us = age(now, self.oldest_ping.load(Relaxed));
        ((transport & 3) as u8, row)
    }
}

pub(crate) enum Outbound {
    Keepalive,
    Motion,
    Probe,
    Auxiliary,
}
pub(crate) enum Reject {
    Source,
    Format,
    Auth,
    Replay,
}

fn busy(error: &std::io::Error, no_buffers: Option<i32>) -> bool {
    matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
        || no_buffers.is_some_and(|code| error.raw_os_error() == Some(code))
}

impl Gauges {
    pub(crate) fn sent(&self, kind: Outbound, result: std::io::Result<usize>) -> bool {
        use std::io::ErrorKind::*;
        #[cfg(target_os = "macos")]
        let no_buffers = Some(libc::ENOBUFS);
        #[cfg(not(target_os = "macos"))]
        let no_buffers = None;
        let counter = match &result {
            Ok(_) => match kind {
                Outbound::Keepalive => &self.w.udp_ka_tx_n,
                Outbound::Motion => &self.w.udp_motion_tx_n,
                Outbound::Probe => &self.w.udp_probe_tx_n,
                Outbound::Auxiliary => &self.w.udp_aux_tx_n,
            },
            Err(err) => match err.kind() {
                _ if busy(err, no_buffers) => &self.w.udp_busy_n,
                PermissionDenied => &self.w.udp_denied_n,
                NetworkUnreachable | HostUnreachable => &self.w.udp_route_n,
                _ => &self.w.udp_other_n,
            },
        };
        counter.fetch_add(1, Relaxed);
        result.is_ok()
    }

    pub(crate) fn accepted(&self, at: Instant) {
        self.last_input.store(self.stamp(at), Relaxed);
        self.w.udp_accept_n.fetch_add(1, Relaxed);
    }

    pub(crate) fn rejected(&self, reason: Reject) {
        match reason {
            Reject::Source => &self.w.udp_source_n,
            Reject::Format => &self.w.udp_format_n,
            Reject::Auth => &self.w.udp_auth_n,
            Reject::Replay => &self.w.udp_replay_n,
        }
        .fetch_add(1, Relaxed);
    }

    // Only the control writer updates this pair. Keep the last successful
    // Ping/Pong report and the time it changed together across reporting ticks.
    fn report_at(&self, seen: bool, at: Instant) {
        let code = if seen { 1 } else { 2 };
        let previous = self.report.load(Relaxed);
        if previous & 3 == code {
            return;
        }
        let mut stamp = self.stamp(at);
        if previous == 0 && !seen {
            // At startup a negative report is normal while the peer tries UDP.
            stamp = stamp.max(crate::DEFAULT_UDP_FALLBACK_TIMEOUT.as_micros() as u64 + 1);
        }
        self.report.store((stamp << 2) | code, Relaxed);
    }

    pub(crate) fn confirm(&self, sent: bool, pong: bool, seen: bool) {
        if sent {
            self.report_at(seen, Instant::now());
        }
        match (sent, pong, seen) {
            (false, false, true) => &self.w.rx_ping_yes_n,
            (false, false, false) => &self.w.rx_ping_no_n,
            (false, true, true) => &self.w.rx_pong_yes_n,
            (false, true, false) => &self.w.rx_pong_no_n,
            (true, false, true) => &self.w.tx_ping_yes_n,
            (true, false, false) => &self.w.tx_ping_no_n,
            (true, true, true) => &self.w.tx_pong_yes_n,
            (true, true, false) => &self.w.tx_pong_no_n,
        }
        .fetch_add(1, Relaxed);
    }

    pub(crate) fn pong_rejected(&self) {
        self.w.pong_rejected_n.fetch_add(1, Relaxed);
    }

    pub(crate) fn transport(&self, state: u64, at: Instant) {
        // One word for a coherent state and start time, even if a tick races a switch.
        let stamp = self.stamp(at);
        let changed = self.transport.try_update(Relaxed, Relaxed, |old| {
            (old & 3 != state && old >> 2 <= stamp).then_some((stamp << 2) | state)
        });
        if changed.is_ok() {
            self.w.transport_switch_n.fetch_add(1, Relaxed);
        }
    }

    pub(crate) fn port_changed(&self, changed: bool) {
        self.changed.store(1 + u64::from(changed), Relaxed);
    }
}

use std::sync::Arc;

/// A receipt is owned by exactly one queued payload. No wire fields, no
/// per-event heap allocation. Dropping an unconsumed receipt censors it.
#[derive(Debug)]
pub struct Receipt {
    gauges: Arc<Gauges>,
    at: Instant,
    slot: Option<std::num::NonZeroU16>,
    staged: bool,
    resolved: bool,
}

impl Gauges {
    pub fn receive(self: &Arc<Self>, at: Instant) -> Receipt {
        self.w.motion_rx_n.fetch_add(1, Relaxed);
        let index = self.cursor.fetch_add(1, Relaxed) as usize;
        // A very old staged sample may survive a wrap. Never displace it.
        let slot = (0..4).map(|i| (index + i) % self.pending.len()).find(|&i| {
            self.pending[i]
                .compare_exchange(0, self.stamp(at), Relaxed, Relaxed)
                .is_ok()
        });
        if slot.is_none() {
            self.w.invalid_n.fetch_add(1, Relaxed);
        }
        Receipt {
            gauges: self.clone(),
            at,
            slot: slot.and_then(|i| std::num::NonZeroU16::new((i + 1) as u16)),
            staged: false,
            resolved: false,
        }
    }

    pub(crate) fn for_message(
        self: &Arc<Self>,
        at: Instant,
        m: &seam_proto::Message,
    ) -> Option<Receipt> {
        use seam_proto::Message::*;
        match m {
            Motion(m) if m.seq != 0 && m.epoch != 0 => Some(self.receive(at)),
            _ => None,
        }
    }
}

impl Receipt {
    pub fn received_at(&self) -> Instant {
        self.at
    }

    pub fn stage(&mut self) {
        self.staged = true;
    }

    /// An equal or newer position already covered this motion. Retire it silently,
    /// regardless of whether a motion or a reliable checkpoint arrived first.
    pub fn covered(mut self) {
        self.resolved = true;
    }

    pub fn dropped(&mut self) {
        self.gauges.w.drops_n.fetch_add(1, Relaxed);
        self.resolved = true;
    }

    pub fn noop(mut self) {
        self.gauges.w.noop_n.fetch_add(1, Relaxed);
        self.resolved = true;
    }

    pub fn finish(mut self, start: Instant, end: Instant) {
        let w = &self.gauges.w;
        self.resolved = true;
        let Some(elapsed) = start.checked_duration_since(self.at) else {
            w.invalid_n.fetch_add(1, Relaxed);
            return;
        };
        let us = elapsed.as_micros() as u64;
        w.calls_n.fetch_add(1, Relaxed);
        w.rx_to_call_max_us.fetch_max(us + 1, Relaxed);
        let duration = end.saturating_duration_since(start).as_micros() as u64;
        w.call_duration_max_us.fetch_max(duration + 1, Relaxed);
        w.call_duration_sum_us.fetch_add(duration, Relaxed);
        if !self.staged {
            w.ordinary_calls_n.fetch_add(1, Relaxed);
            w.ordinary_age_max_us.fetch_max(us + 1, Relaxed);
        }
        if self.staged {
            w.early_calls_n.fetch_add(1, Relaxed);
            w.early_age_max_us.fetch_max(us + 1, Relaxed);
        }
        if us >= 100_000 {
            w.age_ge100_n.fetch_add(1, Relaxed);
        }
        if us >= 500_000 {
            w.age_ge500_n.fetch_add(1, Relaxed);
        }
        if us >= 2_000_000 {
            w.age_ge2000_n.fetch_add(1, Relaxed);
        }
    }
}

impl Drop for Receipt {
    fn drop(&mut self) {
        if let Some(i) = self.slot {
            self.gauges.pending[usize::from(i.get()) - 1].store(0, Relaxed);
        }
        if !self.resolved {
            self.gauges.w.censored_n.fetch_add(1, Relaxed);
        }
    }
}

// Only accessed under the existing PendingPings guard. No result can
// validate a token, update RTT or change the transport.
struct Entry {
    token: u64,
    at: Instant,
}
pub(crate) struct Shadow {
    slots: [Option<Entry>; 64],
    next: usize,
}

impl Default for Shadow {
    fn default() -> Self {
        Self {
            slots: [const { None }; 64],
            next: 0,
        }
    }
}

impl Shadow {
    fn publish(&self, g: &Gauges) {
        let oldest = self.slots.iter().flatten().map(|s| s.at).min();
        g.oldest_ping
            .store(oldest.map_or(0, |t| g.stamp(t)), Relaxed);
    }

    pub(crate) fn sent(&mut self, token: u64, at: Instant, g: &Gauges) {
        if self.slots[self.next].replace(Entry { token, at }).is_some() {
            g.w.overwritten_n.fetch_add(1, Relaxed);
        }
        self.next = (self.next + 1) % self.slots.len();
        self.publish(g);
    }

    pub(crate) fn reply(&mut self, token: u64, at: Instant, matched: bool, g: &Gauges) {
        let Some(index) = self.slots.iter().position(|s| s.as_ref().is_some_and(|e| e.token == token)) else {
            g.w.unmatched_n.fetch_add(1, Relaxed);
            return;
        };
        // TCP orders replies, and the peer may omit replies to bunched Pings.
        // Walk from the oldest possible admission, even across a wrap or equal send times.
        let mut i = self.next;
        let mut retired = 0;
        while i != index {
            retired += u64::from(self.slots[i].take().is_some());
            i = (i + 1) % self.slots.len();
        }
        if retired != 0 {
            g.w.retired_ping_n.fetch_add(retired, Relaxed);
        }
        if let Some(entry) = self.slots[index].take() {
            if !matched {
                let us = at.saturating_duration_since(entry.at).as_micros() as u64;
                g.w.late_rtt_n.fetch_add(1, Relaxed);
                g.w.late_rtt_max_us.fetch_max(us + 1, Relaxed);
            }
        }
        self.publish(g);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn gauge_transport_transition_cannot_mix_a_new_state_with_the_old_age() {
        let g = Gauges::default();
        g.transport(1, g.start);
        let later = g.start + Duration::from_secs(60);
        let before = g.transport.load(Relaxed);
        // A switch between loading the observation and computing the age.
        g.transport(2, later);
        let after = g.transport.load(Relaxed);
        let sample = |word: u64| (word & 3, age(g.stamp(later), word >> 2));
        assert_eq!(sample(before), (1, 60_000_000));
        assert_eq!(sample(after), (2, 0));
        let (state, row) = g.take_with_transport(later);
        assert_eq!((state, row.transport_age_us), (2, 0));
    }

    #[test]
    fn gauge_fallback_until_late_confirmation() {
        let g = Gauges::default();
        let now = g.start;
        let later = now + Duration::from_secs(7200);
        assert_eq!(g.take(now).last_udp_input_us, -1);
        g.transport(2, now);
        g.transport(2, later);
        g.confirm(false, false, false);
        g.confirm(true, true, true);
        let s = g.take(later);
        assert_eq!(
            (s.transport_age_us, s.transport_switch_n),
            (7_200_000_000, 1)
        );
        assert_eq!(
            (s.rx_ping_no_n, s.tx_pong_yes_n, s.udp_port_changed),
            (1, 1, -1)
        );
        g.transport(1, later);
        g.accepted(now);
        g.port_changed(true);
        g.confirm(false, true, true);
        g.confirm(true, false, false);
        let s = g.take(later);
        assert_eq!((s.last_udp_input_us, s.udp_accept_n), (7_200_000_000, 1));
        assert_eq!(
            (s.rx_pong_yes_n, s.tx_ping_no_n, s.udp_port_changed),
            (1, 1, 1)
        );
        assert_eq!((s.transport_age_us, s.transport_switch_n), (0, 1));
        assert_eq!(g.take(later).transport_switch_n, 0);
        assert_eq!(Gauges::default().take(later).last_udp_input_us, -1);
    }

    #[test]
    fn gauge_udp_counts_socket_results() {
        use std::io::ErrorKind::*;
        let g = Gauges::default();
        for kind in [
            WouldBlock,
            TimedOut,
            PermissionDenied,
            NetworkUnreachable,
            HostUnreachable,
            Other,
        ] {
            assert!(!g.sent(Outbound::Keepalive, Err(kind.into())));
        }
        assert!(g.sent(Outbound::Keepalive, Ok(1)));
        assert!(g.sent(Outbound::Motion, Ok(1)));
        let s = g.take(g.start);
        assert_eq!((s.udp_ka_tx_n, s.udp_motion_tx_n), (1, 1));
        assert_eq!(
            (s.udp_busy_n, s.udp_denied_n, s.udp_route_n, s.udp_other_n),
            (2, 1, 2, 1)
        );
    }

    #[test]
    #[ignore = "manual observer cost, no sockets or real input"]
    fn cost_of_motion_gauges() {
        use std::hint::black_box;
        let g = Arc::new(Gauges::default());
        let run = |on: bool| {
            let begin = Instant::now();
            for _ in 0..100_000 {
                // Both sides already have the receive timestamp. Include
                // the two additional clock reads around a mock backend.
                let at = black_box(Instant::now());
                if on {
                    g.sent(Outbound::Motion, Ok(44));
                    g.accepted(at);
                    g.motion(false, at);
                    let receipt = g.receive(at);
                    let start = Instant::now();
                    black_box(());
                    receipt.finish(start, Instant::now());
                } else {
                    black_box(());
                }
            }
            begin.elapsed().as_nanos() as i64 / 100_000
        };
        let _ = run(true);
        let pairs: Vec<_> = (0..9)
            .map(|i| {
                if i % 2 == 0 {
                    let off = run(false);
                    run(true) - off
                } else {
                    let on = run(true);
                    on - run(false)
                }
            })
            .collect();
        let start = Instant::now();
        for _ in 0..1000 {
            black_box(g.take(Instant::now()));
        }
        println!(
            "gauge extra ns/report {pairs:?}, tick ns {}",
            start.elapsed().as_nanos() / 1000
        );
        println!(
            "gauge bytes fixed={} ring={} slots={} receipt={} sample={}",
            size_of::<Gauges>(),
            size_of::<Shadow>(),
            std::mem::size_of_val(&*g.pending),
            size_of::<Option<Receipt>>(),
            size_of::<Sample>()
        );
    }

    #[test]
    fn gauge_duration_sum_counts_only_timed_calls_and_resets() {
        let g = Arc::new(Gauges::default());
        let t = g.start;
        let us = Duration::from_micros;
        g.receive(t).finish(t, t + us(350));
        let mut early = g.receive(t);
        early.stage();
        early.finish(t + us(20), t + us(120));
        g.receive(t + us(10)).finish(t, t + us(800));
        g.receive(t).noop();
        drop(g.receive(t));
        let row = g.take(t + us(1000));
        assert_eq!((row.calls_n, row.call_duration_max_us), (2, 350));
        assert_eq!(COLUMNS.last(), Some(&"call_duration_sum_us"));
        assert_eq!(row.values().last(), Some(&450));
        assert_eq!(g.take(t + us(1100)).values().last(), Some(&0));
    }

    #[test]
    fn gauge_pending_and_resolved_motion_have_distinct_windows() {
        let g = std::sync::Arc::new(Gauges::default());
        let now = g.start;
        let normal = g.receive(now);
        normal.finish(now, now);
        let normal = g.take(now);
        assert_eq!(
            (normal.ordinary_calls_n, normal.ordinary_age_max_us),
            (1, 0)
        );
        let mut early = g.receive(now);
        early.stage();
        let due = now + Duration::from_secs(2);
        let row = g.take(due);
        assert_eq!(
            (
                row.pending_n,
                row.pending_oldest_motion_us,
                row.rx_to_call_max_us
            ),
            (1, 2_000_000, -1)
        );
        early.finish(due, due + Duration::from_micros(20));
        for ms in [99, 100, 499, 500, 1999, 2000] {
            g.receive(now)
                .finish(now + Duration::from_millis(ms), due);
        }
        let s = g.take(due);
        assert_eq!(
            (s.calls_n, s.early_calls_n, s.ordinary_calls_n),
            (7, 1, 6)
        );
        assert_eq!((s.age_ge100_n, s.age_ge500_n, s.age_ge2000_n), (6, 4, 2));
        assert_eq!(
            (s.rx_to_call_max_us, s.pending_oldest_motion_us),
            (2_000_000, -1)
        );
        assert_eq!((s.ordinary_calls_n, s.ordinary_age_max_us), (6, 2_000_000));
        assert_eq!(g.take(due).rx_to_call_max_us, -1);
        let mut lost = g.receive(due);
        lost.stage();
        drop(lost);
        g.receive(due).noop();
        let s = g.take(due);
        assert_eq!((s.censored_n, s.noop_n, s.calls_n), (1, 1, 0));
        assert_eq!(Gauges::default().take(due).pending_n, 0);
    }

    #[test]
    fn gauge_lane_gaps_include_100ms_and_stay_open_across_ticks() {
        let g = Gauges::default();
        let mut now = g.start;
        assert_eq!(g.take(now).udp_open_gap_us, -1);
        for lane in [false, true] {
            g.motion(lane, now);
        }
        for ms in [99, 100, 101] {
            now += Duration::from_millis(ms);
            g.motion(false, now);
            let s = g.take(now);
            assert_eq!(s.udp_motion_gap_all_max_us, ms as i64 * 1000);
            assert_eq!(s.udp_gap_ge100_n, i64::from(ms >= 100));
            assert_eq!(s.tcp_motion_gap_all_max_us, -1);
        }
        assert_eq!(g.take(now).tcp_open_gap_us, 300_000);
        g.motion(true, now);
        assert_eq!(g.take(now).tcp_gap_ge100_n, 1);
        assert_eq!(Gauges::default().take(now).tcp_open_gap_us, -1);
    }

    #[test]
    fn gauge_udp_recovery_does_not_hide_a_second_of_tcp_silence() {
        let g = Gauges::default();
        let mut ring = Shadow::default();
        for i in 0..=4 {
            let at = g.start + Duration::from_millis(250 * i);
            ring.sent(i, at, &g);
            g.accepted(at);
            g.motion(false, at);
        }
        let now = g.start + Duration::from_secs(1);
        let row = g.take(now);
        assert_eq!((row.pending_oldest_us, row.udp_accept_n, row.udp_open_gap_us), (1_000_000, 5, 0));
        // Reverse path held replies. A fresh Pong retires the older unanswered probes.
        ring.reply(4, now, true, &g);
        let row = g.take(now);
        assert_eq!((row.pending_oldest_us, row.retired_ping_n, row.late_rtt_max_us), (-1, 4, -1));

        // A reply for the oldest probe cannot exonerate newer probes by itself.
        ring.sent(5, now, &g);
        ring.sent(6, now + Duration::from_millis(250), &g);
        let end = now + Duration::from_secs(1);
        ring.reply(5, end, true, &g);
        assert_eq!(g.take(end).pending_oldest_us, 750_000);
        ring.reply(6, end, true, &g);
        assert_eq!(g.take(end).pending_oldest_us, -1);
    }

    #[test]
    fn gauge_shadow_retires_skipped_pings_in_send_order_after_a_burst() {
        let g = Gauges::default();
        let mut shadow = Shadow::default();
        for i in 0..61 {
            shadow.sent(i, g.start, &g);
            shadow.reply(i, g.start, true, &g);
        }
        // Cross the ring boundary. Equal timestamps and unordered tokens are intentional.
        for token in [31, 12, 40, 2, 9] {
            shadow.sent(token, g.start, &g);
        }
        let at = g.start + Duration::from_secs(3);
        shadow.reply(31, at, true, &g);
        shadow.reply(2, at, true, &g);
        let row = g.take(at);
        assert_eq!((row.pending_oldest_us, row.retired_ping_n), (3_000_000, 2));
        shadow.reply(9, at, true, &g);
        assert_eq!(g.take(at).pending_oldest_us, -1);
        shadow.reply(12, at, false, &g);
        assert_eq!(g.take(at).unmatched_n, 1);
    }

    #[test]
    fn gauge_checkpoints_leave_all_motion_counters_unchanged() {
        use seam_proto::{Button, Message, Motion, ScrollEvent};
        for moving in [false, true] {
            let g = std::sync::Arc::new(Gauges::default());
            let at = g.start;
            let (epoch, motion_seq, cum_dx, cum_dy, usage, hops) = (2, 7, 4.0, 1.0, 4, 0);
            let held = moving.then(|| g.for_message(at, &Message::Motion(Motion {
                epoch, seq: motion_seq, cum_dx, cum_dy,
            })).unwrap());
            let _ = g.take(at);
            let baseline = g.take(at);
            for message in [
                Message::Key { epoch, motion_seq, cum_dx, cum_dy, usage, down: true, hops },
                Message::KeyRepeat { epoch, motion_seq, cum_dx, cum_dy, usage, hops },
                Message::Key { epoch, motion_seq, cum_dx, cum_dy, usage, down: false, hops },
                Message::MouseButton { epoch, motion_seq, cum_dx, cum_dy, button: Button::Left, down: true, hops },
                Message::MouseButton { epoch, motion_seq, cum_dx, cum_dy, button: Button::Left, down: false, hops },
                Message::Scroll { epoch, motion_seq, cum_dx, cum_dy, ev: ScrollEvent { dy: 120.0, ..Default::default() }, hops },
            ] {
                let receipt = g.for_message(at, &message);
                assert_eq!(g.take(at), baseline);
                assert!(receipt.is_none());
                drop(receipt);
                assert_eq!(g.take(at), baseline);
            }
            drop(held);
        }
    }
    #[test]
    fn gauge_no_buffer_space_is_busy_only_on_the_matching_system() {
        let full = std::io::Error::from_raw_os_error(55);
        assert!(busy(&full, Some(55)));
        assert!(!busy(&full, None));
        assert!(!busy(&std::io::ErrorKind::PermissionDenied.into(), Some(55)));
    }

    #[test]
    fn gauge_peer_udp_report_tracks_only_our_writes_and_ignores_startup_grace() {
        let g = Gauges::default();
        let at = |ms| g.start + Duration::from_millis(ms);
        g.confirm(false, false, false);
        assert_eq!(g.take(at(0)).peer_udp_report, 0);
        g.report_at(false, at(100));
        g.report_at(false, at(1900));
        assert_eq!(g.take(at(2000)).peer_udp_report_age_us, 0);
        let row = g.take(at(7000));
        assert_eq!((row.peer_udp_report, row.peer_udp_report_age_us), (2, 5_000_000));
        g.report_at(true, at(7000));
        g.report_at(true, at(8000));
        let row = g.take(at(10000));
        assert_eq!((row.peer_udp_report, row.peer_udp_report_age_us), (1, 3_000_000));
        g.report_at(false, at(10001));
        assert_eq!(g.take(at(10002)).peer_udp_report_age_us, 1_000);
        let live = Gauges::default();
        live.confirm(true, true, false);
        assert_eq!(live.take(Instant::now()).peer_udp_report, 2);
        live.confirm(true, false, true);
        assert_eq!(live.take(Instant::now()).peer_udp_report, 1);
    }

    #[test]
    fn gauge_shadow_sees_three_second_reply_but_cannot_confirm_udp() {
        let g = Gauges::default();
        let mut shadow = Shadow::default();
        for i in 0..9 {
            shadow.sent(i, g.start, &g);
        }
        let now = g.start + Duration::from_secs(3);
        assert_eq!(g.take(now).pending_oldest_us, 3_000_000);
        shadow.reply(0, now, false, &g);
        shadow.reply(0, now, false, &g);
        let row = g.take(now);
        assert_eq!((row.late_rtt_max_us, row.unmatched_n), (3_000_000, 1));
        for i in 9..65 {
            shadow.sent(i, now, &g);
        }
        assert_eq!(g.take(now).overwritten_n, 0);
        shadow.sent(65, now, &g);
        shadow.reply(1, now, false, &g);
        let row = g.take(now);
        assert_eq!(
            (row.overwritten_n, row.unmatched_n, row.late_rtt_max_us),
            (1, 1, -1)
        );
    }
}

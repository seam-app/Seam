//! Always-on link diagnostics: one numeric row per connected peer per second in
//! `link-quality.tsv`, so that a stall can be attributed to this process, the peer or the network.
//!
//! The hot paths only update relaxed atomics in `seam-net`. A one-second tick on the control
//! runtime drains them and offers the row to a bounded channel; only the `seam-link-log` thread
//! touches the file. Rotates once to `link-quality.previous.tsv`. Rows hold numbers only: no
//! peer names, device names, addresses or keys.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use seam_net::LinkTelemetry;

use crate::types::LinkHint;
use seam_proto::HostId;

pub(crate) const FILE_NAME: &str = "link-quality.tsv";
pub(crate) const PREVIOUS_FILE_NAME: &str = "link-quality.previous.tsv";
/// About 3 to 3.5 hours for one peer per file, depending on row width.
const LIMIT: u64 = 4 * 1024 * 1024;

/// Column names, in row order. `unix_s` is written by the logger thread; the rest mirror
/// [`LinkSample::values`].
pub(crate) const COLUMNS: [&str; 40] = [
    "unix_s",
    "conn",
    "transport",
    "rtt_n",
    "rtt_min_us",
    "rtt_avg_us",
    "rtt_max_us",
    "ka_n",
    "ka_off_min_us",
    "ka_off_max_us",
    "motion_gap_us",
    "tx_pkts",
    "rx_pkts",
    "udp_loss_pkts",
    "tx_drops",
    "udp_tx_late_us",
    "udp_rx_busy_us",
    "net_wake_late_us",
    "ctl_wake_late_us",
    "udp_q_max_us",
    "tcp_q_max_us",
    "tcp_write_max_us",
    "tx_input_bytes",
    "tx_audio_bytes",
    "tx_ctrl_bytes",
    "tx_bulk_bytes",
    "rx_udp_bytes",
    "rx_audio_bytes",
    "motion_held_pkts",
    "motion_hold_max_us",
    "awdl_tx_pkts",
    "awdl_rhythm",
    "awdl_period_us",
    "awdl_session",
    "udp_pace_late_us",
    "udp_keepalive_late_us",
    "udp_qos_result",
    "udp_qos_class",
    "udp_latency_policy",
    "udp_pace_slice_us",
];

/// One row. Counts and bytes are per second; `*_us` values are the peak of that second.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LinkSample {
    endpoints: seam_net::path::Endpoints,
    gauges: seam_net::gauges::Sample,
    /// Connection generation: changes when the link to the peer is re-established.
    pub conn: u64,
    /// Motion transport: 0 = not confirmed yet, 1 = UDP, 2 = TCP fallback.
    pub transport: u8,
    /// TCP heartbeat round trips measured (normally 4) and their min / mean / max.
    pub rtt_n: u64,
    pub rtt_min_us: u64,
    pub rtt_avg_us: u64,
    pub rtt_max_us: u64,
    /// UDP keepalives received and the min / max one-way offset (receive time minus send time,
    /// each on its own connection clock). Only changes of the offset are meaningful.
    pub ka_n: u64,
    pub ka_off_min_us: i64,
    pub ka_off_max_us: i64,
    /// Longest gap between received motion packets inside a burst.
    pub motion_gap_us: u64,
    pub tx_pkts: u64,
    pub rx_pkts: u64,
    /// UDP datagrams missing on receive.
    pub udp_loss_pkts: u64,
    /// Packets this side gave up sending (late audio, socket errors, full queues).
    pub tx_drops: u64,
    /// How late `seam-udp-tx` woke from a timed sleep (process-wide).
    pub udp_tx_late_us: u64,
    /// Longest handling of one datagram on `seam-udp-rx` (process-wide).
    pub udp_rx_busy_us: u64,
    /// How late the `seam-net-io` heartbeat timer fired.
    pub net_wake_late_us: u64,
    /// How late this one-second tick fired on the normal-priority control runtime.
    pub ctl_wake_late_us: u64,
    /// Longest wait in the UDP send queue (motion includes up to 3 ms of deliberate pacing).
    pub udp_q_max_us: u64,
    /// Longest wait in the TCP control queues.
    pub tcp_q_max_us: u64,
    /// Longest TCP control write.
    pub tcp_write_max_us: u64,
    pub tx_input_bytes: u64,
    pub tx_audio_bytes: u64,
    pub tx_ctrl_bytes: u64,
    pub tx_bulk_bytes: u64,
    pub rx_udp_bytes: u64,
    /// The audio-lane share of `rx_udp_bytes`.
    pub rx_audio_bytes: u64,
    /// Motion packets that arrived in a bunch after a stall and were replayed over time, and
    /// the longest time one of them was held (process-wide).
    pub motion_held_pkts: u64,
    pub motion_hold_max_us: u64,
    /// Packets this Mac sent on its `awdl0` interface (process-wide; 0 on other systems).
    pub awdl_tx_pkts: u64,
    /// How strongly this link's delays follow a grid of about 262 ms: 0 = not at all or too
    /// little to judge, about 120 = an AWDL session, 200 = the most. And the period found.
    pub awdl_rhythm: u64,
    pub awdl_period_us: u64,
    /// AWDL session recognised in this second: 0 = no, 1 = by this link's rhythm, the peer
    /// being a Mac, 2 = by this Mac's `awdl0` counter together with held-up seconds.
    pub awdl_session: u8,
    pub udp_pace_late_us: u64,
    pub udp_keepalive_late_us: u64,
    pub udp_qos_result: i32,
    pub udp_qos_class: u64,
    pub udp_latency_policy: u64,
    pub udp_pace_slice_us: u64,
}

impl LinkSample {
    fn values(&self) -> [i128; COLUMNS.len() - 1] {
        [
            self.conn.into(),
            self.transport.into(),
            self.rtt_n.into(),
            self.rtt_min_us.into(),
            self.rtt_avg_us.into(),
            self.rtt_max_us.into(),
            self.ka_n.into(),
            self.ka_off_min_us.into(),
            self.ka_off_max_us.into(),
            self.motion_gap_us.into(),
            self.tx_pkts.into(),
            self.rx_pkts.into(),
            self.udp_loss_pkts.into(),
            self.tx_drops.into(),
            self.udp_tx_late_us.into(),
            self.udp_rx_busy_us.into(),
            self.net_wake_late_us.into(),
            self.ctl_wake_late_us.into(),
            self.udp_q_max_us.into(),
            self.tcp_q_max_us.into(),
            self.tcp_write_max_us.into(),
            self.tx_input_bytes.into(),
            self.tx_audio_bytes.into(),
            self.tx_ctrl_bytes.into(),
            self.tx_bulk_bytes.into(),
            self.rx_udp_bytes.into(),
            self.rx_audio_bytes.into(),
            self.motion_held_pkts.into(),
            self.motion_hold_max_us.into(),
            self.awdl_tx_pkts.into(),
            self.awdl_rhythm.into(),
            self.awdl_period_us.into(),
            self.awdl_session.into(),
            self.udp_pace_late_us.into(),
            self.udp_keepalive_late_us.into(),
            self.udp_qos_result.into(),
            self.udp_qos_class.into(),
            self.udp_latency_policy.into(),
            self.udp_pace_slice_us.into(),
        ]
    }
}

#[derive(Default)]
struct LinkLogState {
    tx: Option<flume::Sender<LinkSample>>,
    thread: Option<JoinHandle<()>>,
    closed: bool,
}

/// Bounded, best-effort writer for `link-quality.tsv`. Only the logger thread owns file handles.
pub(crate) struct LinkLog {
    dir: PathBuf,
    state: Mutex<LinkLogState>,
}

impl LinkLog {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            state: Mutex::new(LinkLogState::default()),
        }
    }

    /// Offer one row without blocking; a full channel drops it. The logger thread starts with the
    /// first row, so a computer that never connects creates neither a thread nor a file.
    pub(crate) fn record(&self, sample: LinkSample) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return;
        }
        if st.tx.is_none() {
            let dir = self.dir.clone();
            let (tx, rx) = flume::bounded::<LinkSample>(32);
            let Ok(handle) = std::thread::Builder::new()
                .name("seam-link-log".into())
                .spawn(move || {
                    let mut file = None;
                    let mut paths = seam_net::path::PathCache::default();
                    for mut item in rx {
                        paths.enrich(item.conn, item.endpoints, &mut item.gauges);
                        if append(&dir, &mut file, item, LIMIT).is_err() {
                            file = None;
                        }
                    }
                })
            else {
                return;
            };
            st.tx = Some(tx);
            st.thread = Some(handle);
        }
        if let Some(ref tx) = st.tx {
            let _ = tx.try_send(sample);
        }
    }

    /// Write the queued rows and stop the logger thread, which closes the file.
    pub(crate) fn shutdown(&self) {
        let thread = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.closed = true;
            st.tx.take();
            st.thread.take()
        };
        if let Some(handle) = thread {
            let _ = handle.join();
        }
    }
}

impl Drop for LinkLog {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct PrevCounters {
    tx_packets: u64,
    rx_packets: u64,
    udp_lost_packets: u64,
    tx_drops: u64,
    tx_input_bytes: u64,
    tx_audio_bytes: u64,
    tx_ctrl_bytes: u64,
    tx_bulk_bytes: u64,
    rx_udp_bytes: u64,
    rx_audio_bytes: u64,
}

/// Turns the cumulative per-connection counters of [`LinkTelemetry`] into per-second rows.
#[derive(Debug, Default)]
pub(crate) struct LinkSampler {
    prev: HashMap<u64, PrevCounters>,
    generations: HashMap<HostId, (u64, i64)>,
}

impl LinkSampler {
    /// UDP packets lost on this connection since the row before, as [`Self::sample`] will
    /// write it. Call before `sample`.
    pub(crate) fn lost_since_last(&self, p: &seam_net::PeerLinkTelemetrySnapshot) -> u64 {
        let before = self.prev.get(&p.conn_id).map_or(0, |prev| prev.udp_lost_packets);
        p.udp_lost_packets_total.saturating_sub(before)
    }

    /// `bulk_tx_bytes` returns the cumulative bulk bytes sent to a peer, or `None` when it cannot
    /// be read without waiting; the bytes then appear in a later row.
    pub(crate) fn sample(
        &mut self,
        telemetry: &LinkTelemetry,
        ctl_wake_late_us: u64,
        (motion_held_pkts, motion_hold_max_us): (u64, u64),
        awdl: &crate::awdl::AwdlReport,
        mut bulk_tx_bytes: impl FnMut(HostId) -> Option<u64>,
        mut emit: impl FnMut(LinkSample),
    ) {
        let peers = &telemetry.peers;
        self.prev
            .retain(|conn_id, _| peers.iter().any(|p| p.conn_id == *conn_id));

        for p in peers {
            // Counts observed generations only. Bound historical peers even
            // when membership changes repeatedly during a long session.
            if self.generations.len() >= seam_net::MAX_SPACE_MEMBERS
                && !self.generations.contains_key(&p.host_id)
            {
                self.generations.retain(|id, _| peers.iter().any(|p| p.host_id == *id));
            }
            let (conn, reconnects) = self.generations.entry(p.host_id).or_insert((p.conn_id, 0));
            if *conn != p.conn_id {
                *conn = p.conn_id;
                *reconnects += 1;
            }
            let known = self.prev.get(&p.conn_id).copied();
            let prev = known.unwrap_or_default();
            let bulk_total = bulk_tx_bytes(p.host_id).unwrap_or(prev.tx_bulk_bytes);
            // The file link keeps its own per-peer counter, replaced on reconnect. The first
            // reading for a connection is only a baseline, and a counter that went down restarted.
            let bulk_delta = match known {
                None => 0,
                Some(k) if bulk_total < k.tx_bulk_bytes => bulk_total,
                Some(k) => bulk_total - k.tx_bulk_bytes,
            };
            // A late packet that fills a gap lowers the running loss total. Keep the highest
            // total seen so the same loss is not counted again when the total climbs back.
            let lost_total = p.udp_lost_packets_total.max(prev.udp_lost_packets);
            let link_awdl = awdl.links.get(&p.host_id).copied().unwrap_or_default();
            emit(LinkSample {
                conn: p.conn_id,
                transport: p.transport,
                rtt_n: p.rtt_samples,
                rtt_min_us: p.rtt_min_us,
                rtt_avg_us: p.rtt_sum_us.checked_div(p.rtt_samples).unwrap_or(0),
                rtt_max_us: p.rtt_max_us,
                ka_n: p.keepalive_samples,
                ka_off_min_us: p.keepalive_offset_min_us,
                ka_off_max_us: p.keepalive_offset_max_us,
                motion_gap_us: p.motion_gap_max_us,
                tx_pkts: p.tx_packets_total.saturating_sub(prev.tx_packets),
                rx_pkts: p.rx_packets_total.saturating_sub(prev.rx_packets),
                udp_loss_pkts: lost_total - prev.udp_lost_packets,
                tx_drops: p.tx_drops_total.saturating_sub(prev.tx_drops),
                udp_tx_late_us: telemetry.udp_tx_late_max_us,
                udp_rx_busy_us: telemetry.udp_rx_busy_max_us,
                net_wake_late_us: p.net_wake_late_max_us,
                ctl_wake_late_us,
                udp_q_max_us: p.udp_queue_max_us,
                tcp_q_max_us: p.tcp_queue_max_us,
                tcp_write_max_us: p.tcp_write_max_us,
                tx_input_bytes: p.tx_input_bytes_total.saturating_sub(prev.tx_input_bytes),
                tx_audio_bytes: p.tx_audio_bytes_total.saturating_sub(prev.tx_audio_bytes),
                tx_ctrl_bytes: p.tx_ctrl_bytes_total.saturating_sub(prev.tx_ctrl_bytes),
                tx_bulk_bytes: bulk_delta,
                rx_udp_bytes: p.rx_udp_bytes_total.saturating_sub(prev.rx_udp_bytes),
                rx_audio_bytes: p.rx_audio_bytes_total.saturating_sub(prev.rx_audio_bytes),
                motion_held_pkts,
                motion_hold_max_us,
                awdl_tx_pkts: awdl.tx_pkts,
                awdl_rhythm: link_awdl.contrast_pct.into(),
                awdl_period_us: link_awdl.period_us.into(),
                awdl_session: link_awdl.session,
                udp_pace_late_us: telemetry.udp_pace_late_us,
                udp_keepalive_late_us: telemetry.udp_keepalive_late_us,
                udp_qos_result: telemetry.udp_qos_result,
                udp_qos_class: telemetry.udp_qos_class,
                udp_latency_policy: telemetry.udp_latency_policy,
                endpoints: p.endpoints,
                gauges: seam_net::gauges::Sample { reconnects: *reconnects, ..p.gauges },
                udp_pace_slice_us: telemetry.udp_pace_slice_us,
            });
            self.prev.insert(
                p.conn_id,
                PrevCounters {
                    tx_packets: p.tx_packets_total,
                    rx_packets: p.rx_packets_total,
                    udp_lost_packets: lost_total,
                    tx_drops: p.tx_drops_total,
                    tx_input_bytes: p.tx_input_bytes_total,
                    tx_audio_bytes: p.tx_audio_bytes_total,
                    tx_ctrl_bytes: p.tx_ctrl_bytes_total,
                    tx_bulk_bytes: bulk_total,
                    rx_udp_bytes: p.rx_udp_bytes_total,
                    rx_audio_bytes: p.rx_audio_bytes_total,
                },
            );
        }
    }
}

/// A second counts as a burst when one heartbeat took this long to come back.
const BURST_RTT_US: u64 = 50_000;
/// How far back the hint looks, how many burst seconds make a link unstable, and how few a
/// link may have, with at least a minute of history, to count as calm. An episode on the
/// measured link held 18 to 48 burst seconds; single ones came about once a minute.
const STABILITY_WINDOW: usize = 120;
const UNSTABLE_BURSTS: usize = 8;
const CALM_BURSTS: usize = 1;
const CALM_HISTORY: usize = 60;

/// Tells, from the per-second round trips, which links keep having latency bursts and on
/// whose side: the peer's when another link of this computer stays calm, this computer's
/// when all of its links burst together.
#[derive(Debug, Default)]
pub(crate) struct LinkStability {
    links: HashMap<HostId, std::collections::VecDeque<bool>>,
}

impl LinkStability {
    /// Feed one second of telemetry and return the hint for every link that needs one.
    pub(crate) fn update(&mut self, telemetry: &LinkTelemetry) -> HashMap<HostId, LinkHint> {
        let peers = &telemetry.peers;
        self.links
            .retain(|host, _| peers.iter().any(|p| p.host_id == *host));
        for p in peers {
            let seconds = self.links.entry(p.host_id).or_default();
            if seconds.len() == STABILITY_WINDOW {
                seconds.pop_front();
            }
            seconds.push_back(p.rtt_samples > 0 && p.rtt_max_us >= BURST_RTT_US);
        }
        let bursts = |seconds: &std::collections::VecDeque<bool>| {
            seconds.iter().filter(|burst| **burst).count()
        };
        let unstable = self
            .links
            .values()
            .filter(|s| bursts(s) >= UNSTABLE_BURSTS)
            .count();
        let calm = self
            .links
            .values()
            .any(|s| s.len() >= CALM_HISTORY && bursts(s) <= CALM_BURSTS);
        let hint = if calm {
            LinkHint::PeerUnstable
        } else if unstable >= 2 && unstable == self.links.len() {
            LinkHint::LocalUnstable
        } else {
            LinkHint::Unstable
        };
        self.links
            .iter()
            .filter(|(_, s)| bursts(s) >= UNSTABLE_BURSTS)
            .map(|(host, _)| (*host, hint))
            .collect()
    }
}

pub(crate) fn header() -> String {
    let mut line = COLUMNS.join("\t");
    line.push('\t');
    line.push_str(&seam_net::gauges::COLUMNS.join("\t"));
    line.push('\n');
    line
}

fn format_row(timestamp: u64, sample: LinkSample) -> String {
    let mut line = timestamp.to_string();
    for value in sample.values().into_iter().chain(sample.gauges.values().map(i128::from)) {
        line.push('\t');
        line.push_str(&value.to_string());
    }
    line.push('\n');
    line
}

fn append(
    dir: &Path,
    state: &mut Option<(File, u64)>,
    sample: LinkSample,
    limit: u64,
) -> io::Result<()> {
    let path = dir.join(FILE_NAME);
    if state.is_none() {
        // A file written by a version with other columns is put aside, so that every row of a
        // file matches its header.
        let other_columns = File::open(&path).is_ok_and(|file| {
            let mut first = String::new();
            let _ = io::BufRead::read_line(&mut io::BufReader::new(file), &mut first);
            !first.is_empty() && first != header()
        });
        if other_columns {
            rotate(dir, &path)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let size = file.metadata()?.len();
        *state = Some((file, size));
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let line = format_row(timestamp, sample);
    if state.as_ref().unwrap().1 + line.len() as u64 > limit {
        state.take();
        rotate(dir, &path)?;
        *state = Some((File::create(&path)?, 0));
    }
    let (file, size) = state.as_mut().unwrap();
    if *size == 0 {
        let header = header();
        file.write_all(header.as_bytes())?;
        *size = header.len() as u64;
    }
    file.write_all(line.as_bytes())?;
    *size += line.len() as u64;
    Ok(())
}

/// Make the current file the previous one, replacing the older previous file.
fn rotate(dir: &Path, path: &Path) -> io::Result<()> {
    let previous = dir.join(PREVIOUS_FILE_NAME);
    match fs::remove_file(&previous) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    fs::rename(path, previous)
}

#[cfg(test)]
mod tests {
    use super::*;
    use seam_net::PeerLinkTelemetrySnapshot;
    use uuid::Uuid;

    fn assert_numeric_rows(content: &str) -> usize {
        let mut lines = content.lines();
        assert_eq!(lines.next(), Some(header().trim_end()));
        let mut rows = 0;
        for row in lines {
            rows += 1;
            let cols: Vec<&str> = row.split('\t').collect();
            assert_eq!(cols.len(), COLUMNS.len() + seam_net::gauges::COLUMNS.len());
            for field in cols {
                assert!(field.parse::<i64>().is_ok(), "non-numeric field {field:?}");
            }
        }
        rows
    }

    #[test]
    fn a_file_with_other_columns_is_put_aside_before_the_first_row() {
        let dir = std::env::temp_dir().join(format!("seam-link-cols-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(FILE_NAME), "unix_s\tconn\n1\t2\n").unwrap();
        let mut state = None;
        append(&dir, &mut state, LinkSample::default(), LIMIT).unwrap();
        // The same columns on the next start: the file is kept and grows.
        state = None;
        append(&dir, &mut state, LinkSample::default(), LIMIT).unwrap();
        drop(state);
        assert_eq!(
            fs::read_to_string(dir.join(PREVIOUS_FILE_NAME)).unwrap(),
            "unix_s\tconn\n1\t2\n"
        );
        let current = fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        assert_eq!(assert_numeric_rows(&current), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotates_once_and_writes_only_numbers() {
        let dir = std::env::temp_dir().join(format!("seam-link-log-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let mut state = None;
        let sample = LinkSample {
            conn: 1,
            transport: 1,
            rtt_n: 4,
            rtt_min_us: 1200,
            ka_n: 9,
            ka_off_min_us: -3500,
            ka_off_max_us: 2100,
            tx_bulk_bytes: 65536,
            ..LinkSample::default()
        };
        let row_len = format_row(1_700_000_000, sample).len() as u64;
        let limit = header().len() as u64 + 3 * row_len;

        for _ in 0..8 {
            append(&dir, &mut state, sample, limit).unwrap();
        }
        drop(state);

        // Eight rows with three per file: the oldest file is gone, 3 + 2 rows remain.
        let previous = fs::read_to_string(dir.join(PREVIOUS_FILE_NAME)).unwrap();
        let current = fs::read_to_string(dir.join(FILE_NAME)).unwrap();
        assert_eq!(assert_numeric_rows(&previous), 3);
        assert_eq!(assert_numeric_rows(&current), 2);
        assert!(previous.len() as u64 <= limit && current.len() as u64 <= limit);
        assert!(current.contains("\t-3500\t2100\t"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sampler_turns_totals_into_per_second_values() {
        let mut sampler = LinkSampler::default();
        let peer_id = Uuid::new_v4();
        let mut out = Vec::new();

        let first = PeerLinkTelemetrySnapshot {
            endpoints: Default::default(),
            gauges: Default::default(),
            host_id: peer_id,
            conn_id: 1,
            transport: 1,
            rtt_samples: 4,
            rtt_min_us: 1000,
            rtt_sum_us: 6000,
            rtt_max_us: 2000,
            tx_packets_total: 100,
            rx_packets_total: 90,
            udp_lost_packets_total: 1,
            tx_drops_total: 2,
            motion_gap_max_us: 5000,
            keepalive_samples: 10,
            keepalive_offset_min_us: -40,
            keepalive_offset_max_us: 300,
            net_wake_late_max_us: 400,
            udp_queue_max_us: 250,
            tcp_queue_max_us: 60,
            tcp_write_max_us: 90,
            tx_input_bytes_total: 2000,
            tx_audio_bytes_total: 10_000,
            tx_ctrl_bytes_total: 300,
            rx_udp_bytes_total: 700,
            rx_audio_bytes_total: 500,
            delay_samples: seam_net::DelaySamples::default(),
        };
        let telemetry = LinkTelemetry {
            udp_tx_late_max_us: 10_500,
            udp_pace_late_us: 2200,
            udp_keepalive_late_us: 10500,
            udp_qos_result: -1,
            udp_qos_class: 33,
            udp_latency_policy: 4,
            udp_pace_slice_us: 200,
            udp_rx_busy_max_us: 35,
            peers: vec![first],
        };
        let awdl = crate::awdl::AwdlReport {
            tx_pkts: 12,
            links: HashMap::from([(
                peer_id,
                crate::awdl::LinkAwdl { session: 2, contrast_pct: 118, period_us: 262_250 },
            )]),
            ..Default::default()
        };
        assert_eq!(sampler.lost_since_last(&first), 1);
        sampler.sample(&telemetry, 120, (7, 31_000), &awdl, |_| Some(50_000), |s| out.push(s));
        let awdl = crate::awdl::AwdlReport::default();
        assert_eq!(
            out[0],
            LinkSample {
                endpoints: Default::default(),
                gauges: Default::default(),
                conn: 1,
                transport: 1,
                rtt_n: 4,
                rtt_min_us: 1000,
                rtt_avg_us: 1500,
                rtt_max_us: 2000,
                ka_n: 10,
                ka_off_min_us: -40,
                ka_off_max_us: 300,
                motion_gap_us: 5000,
                tx_pkts: 100,
                rx_pkts: 90,
                udp_loss_pkts: 1,
                tx_drops: 2,
                udp_tx_late_us: 10_500,
                udp_pace_late_us: 2200,
                udp_keepalive_late_us: 10500,
                udp_qos_result: -1,
                udp_qos_class: 33,
                udp_latency_policy: 4,
                udp_pace_slice_us: 200,
                udp_rx_busy_us: 35,
                net_wake_late_us: 400,
                ctl_wake_late_us: 120,
                udp_q_max_us: 250,
                tcp_q_max_us: 60,
                tcp_write_max_us: 90,
                tx_input_bytes: 2000,
                tx_audio_bytes: 10_000,
                tx_ctrl_bytes: 300,
                // The first reading of the file counter is only a baseline.
                tx_bulk_bytes: 0,
                rx_udp_bytes: 700,
                rx_audio_bytes: 500,
                motion_held_pkts: 7,
                motion_hold_max_us: 31_000,
                awdl_tx_pkts: 12,
                awdl_rhythm: 118,
                awdl_period_us: 262_250,
                awdl_session: 2,
            }
        );

        // One second later: totals grew, no heartbeat answer arrived, bulk counter was busy.
        let second = PeerLinkTelemetrySnapshot {
            rtt_samples: 0,
            rtt_min_us: 0,
            rtt_sum_us: 0,
            rtt_max_us: 0,
            tx_packets_total: 125,
            rx_packets_total: 112,
            udp_lost_packets_total: 3,
            tx_audio_bytes_total: 26_000,
            rx_udp_bytes_total: 1700,
            rx_audio_bytes_total: 1400,
            ..first
        };
        let telemetry = LinkTelemetry {
            peers: vec![second],
            ..LinkTelemetry::default()
        };
        assert_eq!(sampler.lost_since_last(&second), 2);
        sampler.sample(&telemetry, 0, (0, 0), &awdl, |_| None, |s| out.push(s));
        assert_eq!((out[1].awdl_tx_pkts, out[1].awdl_rhythm, out[1].awdl_session), (0, 0, 0));
        assert_eq!(
            (out[1].rtt_n, out[1].rtt_avg_us, out[1].tx_pkts, out[1].rx_pkts),
            (0, 0, 25, 22)
        );
        assert_eq!(
            (out[1].udp_loss_pkts, out[1].tx_drops, out[1].tx_audio_bytes),
            (2, 0, 16_000)
        );
        assert_eq!((out[1].tx_bulk_bytes, out[1].rx_udp_bytes), (0, 1000));
        assert_eq!((out[1].rx_audio_bytes, out[1].motion_held_pkts), (900, 0));

        // The skipped bulk bytes show up once the counter can be read again.
        sampler.sample(&telemetry, 0, (0, 0), &awdl, |_| Some(180_000), |s| out.push(s));
        assert_eq!(out[2].tx_bulk_bytes, 130_000);

        // A late packet fills a gap and the total drops, then climbs back: nothing is counted twice.
        for (total, expected) in [(2, 0), (3, 0), (4, 1)] {
            let telemetry = LinkTelemetry {
                peers: vec![PeerLinkTelemetrySnapshot {
                    udp_lost_packets_total: total,
                    ..second
                }],
                ..LinkTelemetry::default()
            };
            sampler.sample(&telemetry, 0, (0, 0), &awdl, |_| None, |s| out.push(s));
            assert_eq!(out.pop().unwrap().udp_loss_pkts, expected);
        }

        // A new connection to the same peer starts from its own totals.
        let reconnected = PeerLinkTelemetrySnapshot {
            host_id: peer_id,
            conn_id: 2,
            transport: 2,
            tx_packets_total: 10,
            tx_ctrl_bytes_total: 640,
            ..PeerLinkTelemetrySnapshot::default()
        };
        let telemetry = LinkTelemetry {
            peers: vec![reconnected],
            ..LinkTelemetry::default()
        };
        // The file link may still show the old connection's total for a moment.
        sampler.sample(&telemetry, 0, (0, 0), &awdl, |_| Some(180_000), |s| out.push(s));
        assert_eq!(
            (out[3].conn, out[3].transport, out[3].tx_pkts, out[3].tx_ctrl_bytes),
            (2, 2, 10, 640)
        );
        assert_eq!(out[3].tx_bulk_bytes, 0);
        assert_eq!(sampler.prev.len(), 1);

        // Its counter then restarts from zero for the new connection.
        sampler.sample(&telemetry, 0, (0, 0), &awdl, |_| Some(500), |s| out.push(s));
        assert_eq!(out[4].tx_bulk_bytes, 500);
        assert_eq!(out[0].gauges.reconnects, 0);
        assert_eq!(out[3].gauges.reconnects, 1);
        assert_eq!(out[4].gauges.reconnects, 1);
    }

    #[test]
    fn the_hint_names_the_side_whose_links_burst_together() {
        let [a, b, c] = [1u128, 2, 3].map(Uuid::from_u128);
        let (just_a, just_b) = ([a], [b]);
        let second = |bursting: &[HostId], all: &[HostId]| LinkTelemetry {
            peers: all
                .iter()
                .map(|host| PeerLinkTelemetrySnapshot {
                    host_id: *host,
                    rtt_samples: 4,
                    rtt_max_us: if bursting.contains(host) { 85_000 } else { 4_000 },
                    ..PeerLinkTelemetrySnapshot::default()
                })
                .collect(),
            ..LinkTelemetry::default()
        };
        // A minute of calm, then the measured shape on one link: bursts in 3 seconds of 5.
        let mut seen = LinkStability::default();
        for _ in 0..60 {
            assert!(seen.update(&second(&[], &[a, b])).is_empty());
        }
        let mut hints = HashMap::new();
        for i in 0..20 {
            let bursting: &[HostId] = if i % 5 < 3 { &just_a } else { &[] };
            hints = seen.update(&second(bursting, &[a, b]));
            assert_eq!(hints.is_empty(), i < 11, "second {i}");
        }
        assert_eq!(hints, HashMap::from([(a, LinkHint::PeerUnstable)]));
        // One slow heartbeat a minute is not a hint, and the hint goes when the bursts stop.
        for i in 0..STABILITY_WINDOW {
            let bursting: &[HostId] = if i % 60 == 0 { &just_b } else { &[] };
            hints = seen.update(&second(bursting, &[a, b]));
        }
        assert!(hints.is_empty());

        // Every link of this computer bursts in the same seconds: its own side.
        let mut seen = LinkStability::default();
        for _ in 0..12 {
            hints = seen.update(&second(&[a, b, c], &[a, b, c]));
        }
        assert_eq!(hints.len(), 3);
        assert!(hints.values().all(|hint| *hint == LinkHint::LocalUnstable));

        // A single link cannot tell the side, and a peer that left takes its history along.
        let mut seen = LinkStability::default();
        for _ in 0..12 {
            hints = seen.update(&second(&[a], &[a]));
        }
        assert_eq!(hints, HashMap::from([(a, LinkHint::Unstable)]));
        assert!(seen.update(&second(&[], &[b])).is_empty());
        assert_eq!(seen.links.len(), 1);
    }

    #[test]
    fn creates_no_file_before_the_first_row() {
        let dir = std::env::temp_dir().join(format!("seam-link-idle-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let log = LinkLog::new(dir.clone());
        log.shutdown();
        assert!(!dir.join(FILE_NAME).exists());

        let log = LinkLog::new(dir.clone());
        log.record(LinkSample::default());
        log.shutdown();
        assert_eq!(
            assert_numeric_rows(&fs::read_to_string(dir.join(FILE_NAME)).unwrap()),
            1
        );
        let _ = fs::remove_dir_all(&dir);
    }
}

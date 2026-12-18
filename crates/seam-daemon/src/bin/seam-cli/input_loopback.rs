//! One-way input timings on two real engine/network stacks with in-memory platform backends.

#[path = "cold.rs"]
mod cold;
#[path = "network.rs"]
mod network;

use super::{AudioFlow, NetworkProfile};

use std::fs;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{ensure, Context, Result};
use seam_core::feel::{Feel, Speed};
use seam_daemon::mock::{InjectedEvent, MockHandle, MockPlatform};
use seam_daemon::{
    current_os, ClipboardContent, DisplayInfo, Engine, EngineStartOptions, LatencySummary, Layout,
    Placement, TransferState,
};
use seam_net::input_trace::{self, Marks, Stage};
use seam_platform::CapturedEvent;
use seam_proto::{keymap::hid, Button};
use serde::Serialize;
use uuid::Uuid;

const STAGES: [&str; 11] = [
    "capture_to_engine",
    "engine_to_lock",
    "hot_lock_wait",
    "resolve_actions",
    "dispatch_to_enqueue",
    "queue_to_encode",
    "encode_to_send",
    "send_to_receive",
    "receive_to_decode",
    "decode_to_inject",
    "total",
];

// Long enough for the source interval estimate to settle after each 16 ms pause.
const MOTION_BURST_LEN: usize = 32;

#[derive(Serialize)]
struct Report {
    scenario: &'static str,
    captures: usize,
    injections: usize,
    reliable_writes: usize,
    max_high_queue_behind_input: usize,
    capture_rate_hz: f64,
    gaps_over_8ms: usize,
    gaps_over_16ms: usize,
    latency_over_4ms: usize,
    latency_over_8ms: usize,
    latency_over_16ms: usize,
    worst_event_us: Vec<(&'static str, u64)>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_in_burst_queue: Option<LatencySummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_move_in_burst: Option<LatencySummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot_hot_hold: Option<LatencySummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    cold_trials: Vec<cold::Trial>,
    stages: Vec<(&'static str, LatencySummary)>,
}

#[derive(Clone, Copy)]
enum Input {
    Motion,
    MotionBursts,
    Keys,
    Buttons,
    Scroll,
    Mixed,
}

impl Input {
    fn motion(self) -> bool {
        matches!(self, Self::Motion | Self::MotionBursts)
    }

    fn pause_before(self, i: usize) -> bool {
        matches!(self, Self::MotionBursts) && i > 0 && i.is_multiple_of(MOTION_BURST_LEN)
    }

    fn event(self, i: usize) -> CapturedEvent {
        match self {
            Self::Mixed => [Self::Keys, Self::Buttons, Self::Scroll][i % 3].event(i / 3),
            Self::Motion | Self::MotionBursts => CapturedEvent::Move {
                x: 100.0,
                y: 100.0,
                // At 200 % every report still arrives as one unit, which is how they are counted.
                dx: if with_feel() { 0.5 } else { 1.0 },
                dy: 0.0,
            },
            Self::Keys => CapturedEvent::Key {
                usage: hid::KEY_A,
                down: i.is_multiple_of(2),
            },
            Self::Buttons => CapturedEvent::Button {
                button: Button::Left,
                down: i.is_multiple_of(2),
            },
            Self::Scroll => CapturedEvent::Wheel {
                dx: 0.0,
                dy: 1.0,
                precise: true,
            },
        }
    }

    fn delivered(self, events: &[InjectedEvent], count: usize) -> bool {
        if self.motion() {
            return events
                .iter()
                .map(|ev| match ev {
                    InjectedEvent::MoveRel { dx, dy: 0.0 } => *dx,
                    _ => 0.0,
                })
                .sum::<f64>()
                == count as f64;
        }
        events.len() == count && events.iter().enumerate().all(|(i, ev)| self.matches(i, ev))
    }

    fn matches(self, i: usize, ev: &InjectedEvent) -> bool {
        match (self, ev) {
            (Self::Mixed, ev) => {
                [Self::Keys, Self::Buttons, Self::Scroll][i % 3].matches(i / 3, ev)
            }
            (
                Self::Keys,
                InjectedEvent::Key {
                    usage: hid::KEY_A,
                    down,
                },
            )
            | (
                Self::Buttons,
                InjectedEvent::Button {
                    button: Button::Left,
                    down,
                },
            ) => *down == i.is_multiple_of(2),
            (Self::Scroll, InjectedEvent::Scroll(ev)) => {
                ev.dy == (if with_feel() { -2.0 } else { 1.0 }) && ev.precise
            }
            _ => false,
        }
    }
}

fn measure(
    name: &'static str,
    source: &MockHandle,
    target: &MockHandle,
    input: Input,
    count: usize,
    period: Duration,
    burst: usize,
) -> Result<Report> {
    target.clear_injected();
    input_trace::start(count);
    let mut next = Instant::now() + period;
    for i in 0..count {
        if input.pause_before(i) {
            next = Instant::now() + Duration::from_millis(16);
        }
        if period >= Duration::from_secs(1) {
            thread::sleep(period);
        } else if i.is_multiple_of(burst) {
            thread::sleep(next.saturating_duration_since(Instant::now()));
            // Skip missed ticks instead of emitting catch-up bursts.
            next = (next + period).max(Instant::now() + period / 2);
        }
        let event = input.event(i);
        input_trace::mark(Stage::Capture, 0);
        ensure!(
            source.emit(event),
            "{name}: capture did not forward event {i}"
        );
    }
    ensure!(
        target.wait_for_injected(Duration::from_secs(2), |events| input
            .delivered(events, count)),
        "{name}: incomplete or incorrect mock injection"
    );
    summarize(name, input_trace::finish(), input, count, period, burst)
}

fn summarize(
    name: &'static str,
    marks: Marks,
    input: Input,
    count: usize,
    period: Duration,
    burst: usize,
) -> Result<Report> {
    let [capture, engine, request, acquired, ready, enqueue, encode, send, recv, decode, inject] =
        &marks;
    let delivered = inject.len();
    ensure!(
        [capture, engine, request, acquired, ready, enqueue]
            .iter()
            .all(|v| v.len() == count)
            && [encode, send, recv, decode]
                .iter()
                .all(|v| v.len() == delivered),
        "{name}: unmatched trace stages"
    );
    let mut timings: [Vec<u64>; STAGES.len()] = std::array::from_fn(|_| Vec::with_capacity(count));
    let mut gaps = Vec::new();
    let mut first = 0;
    let mut latency_over_4ms = 0;
    let mut latency_over_8ms = 0;
    let mut latency_over_16ms = 0;
    for j in 0..delivered {
        // A cumulative Motion includes all intervening captures. Charge the older ones their
        // full wait for this packet, checking both its wire sequence and actual injected delta.
        let (seq, at) = inject[j];
        let end = first + if input.motion() { seq as usize } else { 1 };
        ensure!(
            end > first && end <= count,
            "{name}: invalid injected delta"
        );
        let packet = enqueue[end - 1].0;
        ensure!(
            [encode, send, recv, decode]
                .iter()
                .all(|v| v[j].0 == packet),
            "{name}: received packet does not match capture"
        );
        if j > 0 && period < Duration::from_millis(8) && !input.pause_before(first) {
            gaps.push(at.duration_since(inject[j - 1].1));
        }
        for i in first..end {
            let times = [
                capture[i].1,
                engine[i].1,
                request[i].1,
                acquired[i].1,
                ready[i].1,
                enqueue[i].1,
                encode[j].1,
                send[j].1,
                recv[j].1,
                decode[j].1,
                at,
            ];
            for (k, pair) in times.windows(2).enumerate() {
                let dt = pair[1]
                    .checked_duration_since(pair[0])
                    .context("stage timestamps out of order")?;
                timings[k].push(dt.as_micros() as u64);
            }
            let total = at - times[0];
            latency_over_4ms += usize::from(total > Duration::from_millis(4));
            latency_over_8ms += usize::from(total > Duration::from_millis(8));
            latency_over_16ms += usize::from(total > Duration::from_millis(16));
            timings[STAGES.len() - 1].push(total.as_micros() as u64);
        }
        first = end;
    }
    ensure!(first == count, "{name}: incomplete capture trace");
    let (reliable_writes, max_high_queue_behind_input) = input_trace::writer_counts();
    let holds = input_trace::take_snapshot_holds();
    let totals = &timings[STAGES.len() - 1];
    let worst = totals
        .iter()
        .enumerate()
        .max_by_key(|(_, us)| *us)
        .context("empty capture trace")?
        .0;
    let engine_to_enqueue: Vec<u64> = enqueue
        .iter()
        .zip(engine)
        .map(|(end, start)| (end.1 - start.1).as_micros() as u64)
        .collect();
    let mut stages: Vec<_> = STAGES
        .iter()
        .zip(&timings)
        .map(|(&name, us)| (name, LatencySummary::from_samples(us)))
        .collect();
    let sleeps = input_trace::take_pacer_sleeps();
    if !sleeps.is_empty() {
        let (requested, actual): (Vec<_>, Vec<_>) = sleeps.into_iter().unzip();
        let late = actual
            .iter()
            .zip(&requested)
            .map(|(a, r)| a.saturating_sub(*r))
            .collect::<Vec<_>>();
        stages.extend([
            (
                "tx_sleep_requested",
                LatencySummary::from_samples(&requested),
            ),
            ("tx_sleep_actual", LatencySummary::from_samples(&actual)),
            ("tx_wake_late", LatencySummary::from_samples(&late)),
        ]);
    }
    // Preserve the cycle 1 summary alongside its new sub-stages.
    stages.insert(
        1,
        (
            "engine_to_enqueue",
            LatencySummary::from_samples(&engine_to_enqueue),
        ),
    );
    Ok(Report {
        scenario: name,
        captures: count,
        injections: delivered,
        reliable_writes,
        max_high_queue_behind_input,
        snapshot_hot_hold: (!holds.is_empty()).then(|| LatencySummary::from_samples(&holds)),
        capture_rate_hz: (count - 1) as f64 / (capture[count - 1].1 - capture[0].1).as_secs_f64(),
        gaps_over_8ms: gaps
            .iter()
            .filter(|d| **d > Duration::from_millis(8))
            .count(),
        gaps_over_16ms: gaps
            .iter()
            .filter(|d| **d > Duration::from_millis(16))
            .count(),
        latency_over_4ms,
        latency_over_8ms,
        latency_over_16ms,
        worst_event_us: STAGES
            .iter()
            .zip(&timings)
            .map(|(&name, us)| (name, us[worst]))
            .collect(),
        first_in_burst_queue: (burst > 1).then(|| {
            let first: Vec<_> = timings[Stage::Enqueue as usize]
                .iter()
                .step_by(burst)
                .copied()
                .collect();
            LatencySummary::from_samples(&first)
        }),
        last_move_in_burst: matches!(input, Input::MotionBursts).then(|| {
            let last: Vec<_> = totals
                .iter()
                .skip(MOTION_BURST_LEN - 1)
                .step_by(MOTION_BURST_LEN)
                .copied()
                .collect();
            LatencySummary::from_samples(&last)
        }),
        cold_trials: Vec::new(),
        stages,
    })
}

fn start(
    root: &Path,
    name: &str,
    network: Option<NetworkProfile>,
    second_path: Option<std::net::SocketAddr>,
) -> Result<(Engine, MockHandle)> {
    let dir = root.join(name);
    fs::create_dir_all(&dir)?;
    let display = DisplayInfo {
        id: 1,
        name: name.into(),
        local_x: 0,
        local_y: 0,
        width: 8192,
        height: 1080,
        scale: 1.0,
        primary: true,
    };
    // With shortcut translation measured, the keyboard's computer is of the other kind.
    let os = match current_os() {
        seam_daemon::Os::Windows if translate_shortcuts() && name == "joiner" => seam_daemon::Os::MacOs,
        seam_daemon::Os::MacOs if translate_shortcuts() && name == "joiner" => seam_daemon::Os::Windows,
        os => os,
    };
    let (mock, backend) = MockPlatform::with_os_and_downloads(
        os,
        vec![display],
        Some(dir.join("downloads")),
    );
    let engine = Engine::start_with_backend(
        dir,
        backend,
        EngineStartOptions {
            // These add several computers in a row; joining that closes by itself has its own tests.
            auto_close_joins: false,
            bind_addr: Some("127.0.0.1:0".parse()?),
            udp_keepalive_interval: if network == Some(NetworkProfile::Keepalive) {
                Duration::from_millis(50)
            } else {
                seam_net::DEFAULT_UDP_KEEPALIVE_INTERVAL
            },
            enable_mdns: false,
            host_name: Some(name.into()),
            // The multipath prototype, with the relay's second socket as the only other path.
            udp_fault: seam_net::UdpFaultConfig {
                multipath: seam_net::MultipathConfig {
                    enabled: second_path.map(|_| true),
                    announce: second_path,
                },
                ..Default::default()
            },
            ..Default::default()
        },
    )?;
    Ok((engine, mock))
}

/// `SEAM_INPUT_SHORTCUTS=1`: the injecting host translates shortcuts and the keyboard belongs
/// to a computer of the other kind, so every key passes through the translator.
fn translate_shortcuts() -> bool {
    std::env::var("SEAM_INPUT_SHORTCUTS").is_ok_and(|v| v == "1")
}

/// `SEAM_INPUT_FEEL=1`: the injecting host has a pointer speed, a scroll speed and reversed
/// scrolling, so every motion and scroll event is changed on its way.
fn with_feel() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("SEAM_INPUT_FEEL").is_ok_and(|v| v == "1"))
}

fn wait_for(label: &str, mut ready: impl FnMut() -> bool) -> Result<()> {
    let start = Instant::now();
    while !ready() {
        ensure!(
            start.elapsed() < Duration::from_secs(8),
            "timed out waiting for {label}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

#[derive(Serialize)]
#[serde(untagged)]
enum Output {
    Stages(Vec<Report>),
    Network(Vec<network::Report>),
}

fn loopback(
    root: &Path,
    spikes: bool,
    idle_trials: Option<u32>,
    profile: Option<NetworkProfile>,
    audio: Option<AudioFlow>,
) -> Result<Output> {
    // SEAM_INPUT_PATH2 gives the two hosts a second network path through the relay and turns
    // the multipath prototype on in both. Its socket must exist before the engines start.
    let second_path = match (profile, network::SecondPath::from_env()?) {
        (Some(_), Some(kind)) => Some((std::net::UdpSocket::bind("127.0.0.1:0")?, kind)),
        (None, Some(_)) => anyhow::bail!("SEAM_INPUT_PATH2 needs --input-network"),
        _ => None,
    };
    let path_addr = second_path.as_ref().map(|(s, _)| s.local_addr()).transpose()?;
    let (a, mock_a) = start(root, "owner", profile, path_addr)?;
    let (b, mock_b) = start(root, "joiner", profile, path_addr)?;
    let code = a.create_space("Input bench", None)?;
    let owner = a.listen_addr().context("missing listener")?;
    let relay = profile
        .map(|p| {
            network::Relay::start(
                owner,
                a.udp_listen_addr().context("missing UDP listener")?,
                p,
                second_path,
            )
        })
        .transpose()?;
    b.join_space_at(&code, None, &[relay.as_ref().map_or(owner, |r| r.addr)])?;
    if let Some(relay) = &relay {
        relay.set_joiner(b.udp_listen_addr().context("missing joiner UDP listener")?);
    }
    wait_for("UDP and shared focus", || {
        mock_b.is_grabbed()
            && [a.snapshot(), b.snapshot()].iter().all(|s| {
                s.peers
                    .iter()
                    .any(|p| p.link.as_ref().is_some_and(|l| l.transport == "udp"))
            })
    })?;
    if path_addr.is_some() {
        wait_for("the second path", || a.live_paths() == 1 && b.live_paths() == 1)?;
    }
    if translate_shortcuts() {
        let mut options = a.snapshot().options;
        options.shortcut_translation = true;
        a.set_options(options);
    }
    // `SEAM_INPUT_CUE=1` measures with the focus cue on (drawn on the mock screen).
    if std::env::var("SEAM_INPUT_CUE").is_ok_and(|v| v == "1") {
        for engine in [&a, &b] {
            let mut options = engine.snapshot().options;
            options.focus_cue = true;
            engine.set_options(options);
        }
    }
    if with_feel() {
        let mut options = a.snapshot().options;
        options.feel = Feel {
            pointer_speed: Speed::new(200.0),
            scroll_speed: Speed::new(200.0),
            reverse_wheel: true,
            reverse_touchpad: true,
        };
        a.set_options(options);
    }
    let aid = a.snapshot().local.id;
    let bid = b.snapshot().local.id;
    let layout = Layout::new(
        1,
        aid,
        vec![
            Placement {
                host: aid,
                display_id: 1,
                gx: 0,
                gy: 0,
                w: 8192,
                h: 1080,
            },
            Placement {
                host: bid,
                display_id: 1,
                gx: 8192,
                gy: 0,
                w: 8192,
                h: 1080,
            },
        ],
    );
    a.set_layout_with_base(layout, None)?;
    if let Some(relay) = relay {
        // Motion runs from the joiner to the owner. Real Opus frames share the relay with it.
        let stream = audio
            .map(|flow| match flow {
                AudioFlow::With => network::AudioStream::start(&b, &mock_b, &a, &mock_a),
                AudioFlow::Against => network::AudioStream::start(&a, &mock_a, &b, &mock_b),
            })
            .transpose()?;
        let reports = relay.measure(&mock_b, &mock_a, stream.as_ref())?;
        return Ok(Output::Network(reports));
    }
    if let Some(count) = idle_trials {
        return Ok(Output::Stages(vec![cold::measure(
            &mock_b,
            &mock_a,
            count as usize,
        )?]));
    }
    let ms = Duration::from_millis;
    let mut reports = Vec::new();
    for (name, input, n, interval, burst) in [
        ("idle_motion", Input::Motion, 8, 1000, 1),
        ("motion_250hz", Input::Motion, 300, 4, 1),
        ("motion_1000hz", Input::Motion, 1200, 1, 1),
        ("key_bursts", Input::Keys, 800, 4, 8),
        ("buttons", Input::Buttons, 200, 4, 1),
        ("scroll", Input::Scroll, 200, 4, 1),
    ] {
        reports.push(measure(
            name,
            &mock_b,
            &mock_a,
            input,
            n,
            ms(interval),
            burst,
        )?);
    }

    if spikes {
        // Exercise the same snapshot and diagnostics calls as the UI on both engines.
        // A scoped polling thread stops on success, trace failure or unwind.
        let report = thread::scope(|scope| {
            let (_stop, done) = std::sync::mpsc::channel::<()>();
            let engines = [&a, &b];
            scope.spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    done.recv_timeout(ms(16))
                {
                    for engine in engines {
                        std::hint::black_box((engine.snapshot(), engine.diagnostics()));
                    }
                }
            });
            measure(
                "mixed_snapshot_60s",
                &mock_b,
                &mock_a,
                Input::Mixed,
                15_000,
                ms(4),
                1,
            )
        })?;
        reports.push(report);
    }

    // A real focus grant pushes a temporary file over the ordinary encrypted bulk connection.
    let path = root.join("bulk.bin");
    let file = fs::File::create(&path)?;
    file.set_len(16 * 1024 * 1024)?;
    drop(file);
    mock_a
        .clipboard()
        .set_external(ClipboardContent::Files { paths: vec![path] });
    ensure!(
        mock_a.emit(CapturedEvent::Move {
            x: 8191.0,
            y: 500.0,
            dx: 8.0,
            dy: 0.0
        }),
        "bulk focus grant failed"
    );
    let active_bytes = || {
        b.snapshot()
            .transfers
            .iter()
            .find(|t| t.state == TransferState::Active)
            .map_or(0, |t| t.bytes)
    };
    wait_for("active file transfer", || active_bytes() > 0)?;
    let bytes_before = active_bytes();
    reports.push(measure(
        "bulk_motion_1000hz",
        &mock_a,
        &mock_b,
        Input::Motion,
        800,
        ms(1),
        1,
    )?);
    ensure!(
        active_bytes() > bytes_before,
        "expected an active file transfer making progress throughout the input burst"
    );
    wait_for("verified bulk delivery", || {
        b.snapshot()
            .transfers
            .iter()
            .any(|t| t.state == TransferState::Done && t.bytes == t.total)
    })?;
    // No subsequent report wakes the sender for the last pending delta of each burst.
    reports.push(measure(
        "motion_stop_start",
        &mock_a,
        &mock_b,
        Input::MotionBursts,
        64 * MOTION_BURST_LEN,
        ms(1),
        1,
    )?);
    if spikes {
        reports.push(measure(
            "motion_500hz",
            &mock_a,
            &mock_b,
            Input::Motion,
            600,
            ms(2),
            1,
        )?);
    }
    Ok(Output::Stages(reports))
}

pub fn run(
    json: bool,
    spikes: bool,
    idle_trials: Option<u32>,
    profile: Option<NetworkProfile>,
    audio: Option<AudioFlow>,
) -> Result<()> {
    seam_platform::init_process();
    let _timer = seam_net::priority::ScopedTimerResolution::acquire_1ms();
    let root = std::env::temp_dir().join(format!("seam-input-bench-{}", Uuid::new_v4()));
    fs::create_dir(&root)?;
    let result = loopback(&root, spikes, idle_trials, profile, audio);
    fs::remove_dir_all(&root)?;
    let reports = result?;
    if json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    } else if let Output::Network(rows) = reports {
        for row in rows {
            println!("{row}");
        }
    } else if let Output::Stages(reports) = reports {
        for report in reports {
            println!(
                "{}: {} captures ({:.1} Hz) / {} injections; latency >4/8/16ms {}/{}/{}; injection gaps >8/16ms {}/{}",
                report.scenario,
                report.captures,
                report.capture_rate_hz,
                report.injections,
                report.latency_over_4ms,
                report.latency_over_8ms,
                report.latency_over_16ms,
                report.gaps_over_8ms,
                report.gaps_over_16ms,
            );
            if report.reliable_writes > 0 {
                println!(
                    "  reliable writes {}, max high-priority frames behind input {}",
                    report.reliable_writes, report.max_high_queue_behind_input
                );
            }
            let controls = [
                ("first_in_burst_queue", report.first_in_burst_queue),
                ("last_move_in_burst", report.last_move_in_burst),
                ("snapshot_hot_hold", report.snapshot_hot_hold),
            ];
            for (name, s) in report.stages.into_iter().chain(
                controls
                    .into_iter()
                    .filter_map(|(name, s)| s.map(|s| (name, s))),
            ) {
                println!(
                    "  {name:<20} p50={:.0} p99={:.0} max={:.0} us",
                    s.p50_us, s.p99_us, s.max_us
                );
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesced_captures_keep_their_own_start_times() {
        let start = Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let marks = [
            vec![(0, ms(0)), (0, ms(1))],
            vec![(0, ms(0)), (0, ms(1))],
            vec![(0, ms(0)), (0, ms(1))],
            vec![(0, ms(0)), (0, ms(1))],
            vec![(0, ms(0)), (0, ms(1))],
            vec![(9, ms(0)), (10, ms(1))],
            vec![(10, ms(2))],
            vec![(10, ms(2))],
            vec![(10, ms(3))],
            vec![(10, ms(3))],
            vec![(2, ms(9))],
        ];
        let report = summarize(
            "motion",
            marks,
            Input::Motion,
            2,
            Duration::from_millis(1),
            1,
        )
        .unwrap();
        assert_eq!(report.injections, 1);
        let stage = |name| report.stages.iter().find(|s| s.0 == name).unwrap().1;
        assert_eq!(stage("queue_to_encode").max_us, 2_000.0);
        assert_eq!(stage("total").max_us, 9_000.0);
        assert_eq!(report.latency_over_4ms, 2);
        assert_eq!(
            report.worst_event_us[Stage::Enqueue as usize],
            ("queue_to_encode", 2_000)
        );
        assert_eq!((report.latency_over_8ms, report.gaps_over_8ms), (1, 0));
    }
}

#[cfg(feature = "input-bench")]
#[path = "seam-cli/input_loopback.rs"]
mod input_loopback;

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use seam_core::{validate_layout, Layout};
use seam_daemon::{
    current_os, default_config_dir, snapshot_from_config, Config, Engine, EngineEvent, HostInfo,
    NodeIdentity,
};
use seam_net::{
    join_space_discover_and_dial, NetConfig, NetEvent, NetNode, SpaceSecret,
    DEFAULT_JOIN_DISCOVERY_TIMEOUT,
};
use tracing_subscriber::EnvFilter;
use uuid::Uuid;
use zeroize::Zeroize;

#[derive(Debug, Parser)]
#[command(name = "seam-cli", about = "Headless Seam daemon and Space management CLI")]
struct Cli {
    /// Override Seam configuration directory (defaults to OS config dir).
    #[arg(long, global = true)]
    config_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Create a new Space and print its join code.
    Create {
        /// Optional friendly name for the Space (defaults to local host name).
        name: Option<String>,
        /// Optional join password (prefer `SEAM_PASSWORD` env var to avoid process-list exposure).
        #[arg(long)]
        password: Option<String>,
    },
    /// Join an existing Space using its 10-character Crockford Base32 join code.
    Join {
        /// Join code (e.g. K7QF2-M9X01; case-insensitive, dashes/spaces ignored).
        code: String,
        /// Optional join password (prefer `SEAM_PASSWORD` env var to avoid process-list exposure).
        #[arg(long)]
        password: Option<String>,
        /// Optional manual owner/peer address(es) (`ip:port`) to dial directly.
        #[arg(long = "connect")]
        connect: Vec<SocketAddr>,
    },
    /// Leave the current Space and clear persisted peers/layout.
    Leave,
    /// Print the current Snapshot as JSON.
    Status,
    /// Run the headless Seam engine until Ctrl-C (ungrabs and releases keys cleanly on exit).
    Run {
        /// Optional manual peer address(es) (`ip:port`) to dial in addition to mDNS discovery.
        #[arg(long = "connect")]
        connect: Vec<SocketAddr>,
    },
    /// Measure encrypted UDP RTT and jitter against a peer, or trace mock input over loopback.
    Bench {
        /// Peer name (case-insensitive exact or substring match) or HostId UUID.
        #[arg(long, required_unless_present = "input_loopback", conflicts_with = "input_loopback")]
        peer: Option<String>,
        /// Trace the mock capture-to-inject path on loopback (build with --features input-bench).
        #[arg(long, conflicts_with_all = ["duration", "rate_hz", "connect"])]
        input_loopback: bool,
        /// Include 60 seconds of mixed input during snapshot polling and a 500 Hz motion control.
        #[arg(long, requires = "input_loopback")]
        input_spikes: bool,
        /// Measure this many first moves after 0.5-3 seconds of idle, on mock hosts.
        #[arg(long, requires = "input_loopback", conflicts_with = "input_spikes", value_parser = clap::value_parser!(u32).range(2..=10000))]
        input_idle_trials: Option<u32>,
        /// Run mock input through the clean or impaired loopback relay. W1 through W3 on Windows
        /// use SEAM_INPUT_WINDIVERT_DLL for kernel segment loss. SEAM_INPUT_TCP=model
        /// selects the cycle 1 stream model instead.
        #[arg(long, requires = "input_loopback", conflicts_with_all = ["input_spikes", "input_idle_trials"])]
        input_network: Option<NetworkProfile>,
        /// Stream mock audio through the same relay while input is measured: `with` sends it
        /// from the computer whose mouse is moving, `against` sends it towards that computer.
        #[arg(long, requires = "input_network")]
        input_audio: Option<AudioFlow>,
        /// Benchmark duration in seconds (default 10).
        #[arg(long, default_value_t = 10)]
        duration: u64,
        /// Probe cadence in Hz (default 250 Hz = 4 ms spacing).
        #[arg(long, default_value_t = 250)]
        rate_hz: u64,
        /// Optional manual peer address(es) (`ip:port`) to dial in addition to mDNS discovery.
        #[arg(long = "connect")]
        connect: Vec<SocketAddr>,
        /// Output benchmark results as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Inspect or update the replicated monitor layout.
    Layout {
        #[command(subcommand)]
        action: LayoutAction,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum NetworkProfile {
    Clean,
    /// Mild Wi-Fi: 0-10 ms jitter and 0.5% loss.
    W1,
    /// Bad Wi-Fi: jitter bursts, 2% loss and 100 ms radio stalls.
    W2,
    /// Clustered off-channel dwells and short power-save wakes, with W2 jitter and loss.
    Scan,
    /// Congested: 40 ms RTT, reordering and 5% loss in bursts of 3-5.
    W3,
    /// The link measured on hardware: episodes in which a radio holds packets for 60-95 ms
    /// (rarely 250 ms) and then delivers them together. 4 ms round trip, no loss.
    Bursts,
    /// The link measured on hardware on 2026-12-13: a peer-to-peer Wi-Fi session in which the
    /// radio leaves twice per 0.52 s for 60-100 ms. Here the session runs from 0.3 s to 2.4 s
    /// of every scenario (a real one lasts 11-99 s). 4 ms round trip, no loss.
    Awdl,
    /// The same session with its rare long absences: the cycles that start at 1.34 s and
    /// 1.86 s each begin with one absence of 420 ms and 300 ms instead of the usual two.
    #[value(name = "awdl-long")]
    #[serde(rename = "awdl-long")]
    AwdlLong,
    Wifi,
    /// Duplicate every eighth motion datagram one millisecond later.
    Duplicate,
    /// Halve the idle UDP keepalive interval on the same impaired link.
    Keepalive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum AudioFlow {
    With,
    Against,
}

#[derive(Debug, Subcommand)]
enum LayoutAction {
    /// Print the current layout JSON.
    Show,
    /// Validate and apply a layout from a JSON file.
    Set {
        /// Path to a JSON file encoding a `seam_proto::Layout`.
        json_file: PathBuf,
    },
}

fn main() -> Result<()> {
    // Before the arguments are read: a helper process of this same program exits here.
    seam_platform::run_helper_process_if_asked();
    let cli = Cli::parse();
    let config_dir = cli.config_dir.unwrap_or_else(default_config_dir);

    match cli.command {
        Commands::Create { name, password } => cmd_create(&config_dir, name, password),
        Commands::Join {
            code,
            password,
            connect,
        } => cmd_join(&config_dir, &code, password, connect),
        Commands::Leave => cmd_leave(&config_dir),
        Commands::Status => cmd_status(&config_dir),
        Commands::Run { connect } => cmd_run(config_dir, connect),
        Commands::Bench {
            peer,
            input_loopback,
            input_spikes,
            input_idle_trials,
            input_network,
            input_audio,
            duration,
            rate_hz,
            connect,
            json,
        } => {
            if input_loopback {
                #[cfg(feature = "input-bench")]
                return input_loopback::run(
                    json,
                    input_spikes,
                    input_idle_trials,
                    input_network,
                    input_audio,
                );
                #[cfg(not(feature = "input-bench"))]
                {
                    let _ = (input_spikes, input_idle_trials, input_network, input_audio);
                    anyhow::bail!("rebuild seam-cli with --features input-bench to trace mock input");
                }
            }
            cmd_bench(
                &config_dir,
                &peer.context("missing --peer")?,
                duration,
                rate_hz,
                connect,
                json,
            )
        }
        Commands::Layout { action } => match action {
            LayoutAction::Show => cmd_layout_show(&config_dir),
            LayoutAction::Set { json_file } => cmd_layout_set(&config_dir, &json_file),
        },
    }
}

fn resolve_password(cli_password: Option<String>) -> Option<String> {
    cli_password.or_else(|| std::env::var("SEAM_PASSWORD").ok())
}

fn cmd_create(config_dir: &Path, name: Option<String>, password: Option<String>) -> Result<()> {
    let mut cfg = Config::load_or_create(config_dir, None, None)?;
    let identity = NodeIdentity::load_or_create(config_dir).map_err(|e| anyhow!("{e}"))?;
    let space_name = name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cfg.host_name.clone());

    let local_host = HostInfo {
        id: cfg.host_id,
        name: cfg.host_name.clone(),
        os: current_os(),
        displays: Vec::new(),
    };
    let mut password = resolve_password(password);
    let (code, space_cfg, _membership) = seam_daemon::space::create_owner_space(
        &local_host,
        space_name.clone(),
        password.as_deref(),
        &identity,
    );
    if let Some(ref mut pw) = password {
        pw.zeroize();
    }

    cfg.space = Some(space_cfg);
    cfg.pending_notice = None;
    cfg.known_peers.clear();
    cfg.layout = None;
    cfg.space_options = None;
    cfg.save(config_dir)?;

    println!("{code}");
    eprintln!(
        "Created Space \"{space_name}\" (config: {})",
        config_dir.display()
    );
    Ok(())
}

fn cmd_join(
    config_dir: &Path,
    code: &str,
    password: Option<String>,
    connect: Vec<SocketAddr>,
) -> Result<()> {
    let mut cfg = Config::load_or_create(config_dir, None, None)?;
    let identity = NodeIdentity::load_or_create(config_dir).map_err(|e| anyhow!("{e}"))?;
    let mut password = resolve_password(password);
    let secret_res = {
        let pw = seam_daemon::space::normalize_password(password.as_deref());
        SpaceSecret::from_code_and_password(code, pw).map_err(|e| anyhow!("{e}"))
    };
    if let Some(ref mut pw) = password {
        pw.zeroize();
    }
    let secret = secret_res?;
    let local_host = HostInfo {
        id: cfg.host_id,
        name: cfg.host_name.clone(),
        os: current_os(),
        displays: Vec::new(),
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let accepted = rt
        .block_on(join_space_discover_and_dial(
            local_host,
            &identity,
            &secret,
            &connect,
            true,
            DEFAULT_JOIN_DISCOVERY_TIMEOUT,
        ))
        .map_err(|e| anyhow!("{}", e.user_message()))?;

    let (space_cfg, _membership) =
        seam_daemon::space::build_joined_space(&secret, &accepted, &identity);
    cfg.space = Some(space_cfg);
    cfg.pending_notice = None;
    cfg.known_peers.clear();
    cfg.layout = None;
    cfg.space_options = None;
    cfg.save(config_dir)?;

    println!("Joined Space {}", secret.code());
    Ok(())
}

fn cmd_leave(config_dir: &Path) -> Result<()> {
    let mut cfg = Config::load_or_create(config_dir, None, None)?;
    cfg.space = None;
    cfg.known_peers.clear();
    cfg.layout = None;
    cfg.space_options = None;
    cfg.save(config_dir)?;
    println!("Left Space");
    Ok(())
}

fn cmd_status(config_dir: &Path) -> Result<()> {
    let snap = snapshot_from_config(config_dir)?;
    println!("{}", serde_json::to_string_pretty(&snap)?);
    Ok(())
}

fn cmd_layout_show(config_dir: &Path) -> Result<()> {
    let cfg = Config::load_or_create(config_dir, None, None)?;
    let layout = cfg
        .layout
        .unwrap_or_else(|| Layout::new(0, cfg.host_id, Vec::new()));
    println!("{}", serde_json::to_string_pretty(&layout)?);
    Ok(())
}

fn cmd_layout_set(config_dir: &Path, json_file: &Path) -> Result<()> {
    let raw = fs::read_to_string(json_file)
        .with_context(|| format!("failed to read layout file {}", json_file.display()))?;
    let raw = raw.trim_start_matches('\u{feff}');
    let mut layout: Layout = serde_json::from_str(raw)
        .with_context(|| format!("failed to parse layout JSON from {}", json_file.display()))?;

    let report = validate_layout(&layout);
    if !report.is_valid() {
        let errs: Vec<String> = report.errors.iter().map(ToString::to_string).collect();
        return Err(anyhow!("layout validation failed: {}", errs.join("; ")));
    }
    for w in &report.warnings {
        eprintln!("warning: {w}");
    }

    let mut cfg = Config::load_or_create(config_dir, None, None)?;
    let prev_version = cfg.layout.as_ref().map(|l| l.version).unwrap_or(0);
    layout.version = prev_version.max(layout.version) + 1;
    layout.updated_by = cfg.host_id;
    cfg.layout = Some(layout.clone());
    cfg.save(config_dir)?;

    println!("{}", serde_json::to_string_pretty(&layout)?);
    Ok(())
}

fn cmd_bench(
    config_dir: &Path,
    peer_query: &str,
    duration_secs: u64,
    rate_hz: u64,
    connect: Vec<SocketAddr>,
    json: bool,
) -> Result<()> {
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(env_filter)
        .init();

    // Apply OS latency hygiene (App Nap / EcoQoS / timer resolution) without grabbing cursor.
    seam_platform::init_process();

    let cfg = Config::load_or_create(config_dir, None, None)?;
    let identity = NodeIdentity::load_or_create(config_dir).map_err(|e| anyhow!("{e}"))?;
    let space = cfg
        .space
        .ok_or_else(|| anyhow!("Not in a Space; run `seam-cli create` or `seam-cli join` first"))?;
    let membership = seam_daemon::space::membership_from_config(&space, &identity)?;

    let bench_host = HostInfo {
        id: cfg.host_id,
        name: cfg.host_name.clone(),
        os: current_os(),
        displays: Vec::new(),
    };
    let mut net_cfg = NetConfig::new(bench_host, identity, membership);
    net_cfg.port = 0;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;

    let duration = Duration::from_secs(duration_secs.max(1));
    let rate_hz = rate_hz.clamp(10, 1000);
    let interval = Duration::from_micros(1_000_000 / rate_hz);

    let report = rt.block_on(async move {
        let (node, mut net_rx) = NetNode::start(net_cfg)
            .await
            .map_err(|e| anyhow!("failed to start bench node: {e}"))?;

        for addr in connect {
            node.connect_manual(addr);
        }

        let query_lower = peer_query.trim().to_ascii_lowercase();
        let query_uuid = Uuid::parse_str(peer_query.trim()).ok();

        eprintln!("Waiting for peer \"{peer_query}\"...");

        let connect_deadline = Instant::now() + Duration::from_secs(10);
        let matched_peer = loop {
            if let Some(p) = node.connected_peers().into_iter().find(|h| {
                query_uuid.is_some_and(|u| h.id == u)
                    || h.name.eq_ignore_ascii_case(peer_query.trim())
                    || h.name.to_ascii_lowercase().contains(&query_lower)
            }) {
                break p;
            }
            let Some(rem) = connect_deadline.checked_duration_since(Instant::now()) else {
                node.shutdown();
                return Err(anyhow!(
                    "timed out waiting for peer matching \"{peer_query}\""
                ));
            };
            match tokio::time::timeout(rem, net_rx.recv()).await {
                Ok(Some(NetEvent::PeerConnected { host, .. })) => {
                    if query_uuid.is_some_and(|u| host.id == u)
                        || host.name.eq_ignore_ascii_case(peer_query.trim())
                        || host.name.to_ascii_lowercase().contains(&query_lower)
                    {
                        break host;
                    }
                }
                Ok(Some(NetEvent::DialError { addr, error, .. })) => {
                    eprintln!("dial error ({addr}): {error}");
                }
                Ok(Some(_)) => {}
                Ok(None) => {
                    node.shutdown();
                    return Err(anyhow!("network node stopped unexpectedly"));
                }
                Err(_) => {
                    node.shutdown();
                    return Err(anyhow!(
                        "timed out waiting for peer matching \"{peer_query}\""
                    ));
                }
            }
        };

        // Give initial UDP keepalive ~150 ms to confirm UDP before starting measurements.
        tokio::time::sleep(Duration::from_millis(150)).await;

        eprintln!(
            "Benchmarking peer \"{}\" ({}) for {}s at {} Hz...",
            matched_peer.name,
            matched_peer.id,
            duration.as_secs(),
            rate_hz
        );

        let report = node
            .bench_peer(matched_peer.id, duration, interval)
            .await
            .map_err(|e| anyhow!("benchmark failed: {e}"))?;
        node.shutdown();
        Ok(report)
    })?;

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("Seam benchmark: {} ({})", report.peer_name, report.peer_id);
        println!(
            "  Transport:            {} ({} ms, sent={}, recv={}, loss={:.2}%)",
            report.transport, report.duration_ms, report.sent, report.received, report.loss_pct
        );
        println!(
            "  RTT:                  p50={:.2} ms  p99={:.2} ms  max={:.2} ms",
            report.rtt.p50_us / 1000.0,
            report.rtt.p99_us / 1000.0,
            report.rtt.max_us / 1000.0
        );
        println!(
            "  Inter-arrival jitter: p50={:.2} ms  p99={:.2} ms  max={:.2} ms",
            report.inter_arrival_jitter.p50_us / 1000.0,
            report.inter_arrival_jitter.p99_us / 1000.0,
            report.inter_arrival_jitter.max_us / 1000.0
        );
        println!(
            "  Gaps:                 >8ms={}  >16ms={}",
            report.gaps_over_8ms, report.gaps_over_16ms
        );
        println!(
            "  UDP payload traffic:  tx={:.1} pkt/s ({:.0} B/s)  rx={:.1} pkt/s ({:.0} B/s)",
            report.tx_packets_per_sec,
            report.tx_bytes_per_sec,
            report.rx_packets_per_sec,
            report.rx_bytes_per_sec
        );
    }

    Ok(())
}

fn cmd_run(config_dir: PathBuf, connect: Vec<SocketAddr>) -> Result<()> {
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(env_filter).init();

    let engine = Engine::start(config_dir)?;
    for addr in connect {
        tracing::info!(%addr, "connecting to manual peer");
        if let Err(err) = engine.connect_manual(&addr.to_string()) {
            tracing::warn!(%addr, error = %err, "initial manual connect failed");
        }
    }

    let snap = engine.snapshot();
    tracing::info!(
        host_id = %snap.local.id,
        host_name = %snap.local.name,
        space = ?snap.space.as_ref().map(|s| &s.name),
        listen = ?engine.listen_addr(),
        udp_listen = ?engine.udp_listen_addr(),
        "Seam daemon running (press Ctrl-C to stop)"
    );

    let mut events = engine.subscribe();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    rt.block_on(async {
        let log_task = tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(EngineEvent::ActiveHostChanged) => {
                        tracing::info!("active host changed");
                    }
                    Ok(EngineEvent::PeerDisconnected { name }) => {
                        tracing::warn!(peer = %name, "peer disconnected; focus updated");
                    }
                    Ok(EngineEvent::VersionMismatch {
                        local,
                        remote,
                        message,
                        ..
                    }) => {
                        tracing::error!(local, remote, error = %message, "protocol version mismatch");
                    }
                    Ok(EngineEvent::Error(msg)) => {
                        tracing::error!(error = %msg, "engine error");
                    }
                    Ok(EngineEvent::LayoutApplyError { host, layout_version, message }) => {
                        tracing::error!(%host, layout_version, error = %message, "layout Apply failed");
                    }
                    Ok(EngineEvent::SnapshotChanged) => {
                        tracing::debug!("snapshot changed");
                    }
                    Ok(EngineEvent::Cue { code, .. }) => {
                        tracing::info!(%code, "hotkey refused");
                    }
                    // There is no window to show the clipboard history in.
                    Ok(EngineEvent::ClipboardHistoryChanged | EngineEvent::OpenClipboardHistory) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::debug!(skipped = n, "event subscriber lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        wait_for_shutdown_signal().await;
        log_task.abort();
    });

    tracing::info!("shutting down Seam daemon (ungrabbing cursor and releasing keys)");
    engine.shutdown();
    Ok(())
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = term {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

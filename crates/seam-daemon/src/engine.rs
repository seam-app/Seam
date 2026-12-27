use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

type SharedCapture = Arc<RwLock<Box<dyn Capture>>>;

use anyhow::{anyhow, Context, Result};
use seam_audio::AudioBackend;
use seam_clipboard::ClipboardBackend;
use seam_core::{
    auto_layout, find_display_at_host_point, host_display_set_matches,
    host_relative_arrangement_matches, host_relative_positions, layout_precedes, migrate_v2_layout,
    next_wire_counter, snap_disconnected_hosts, space_options_precedes, sync_host_displays,
    validate_layout, wire_counter_valid, Edge, FocusAction, FocusSession, PendingLocalEvent,
    ReceiverDirective, ReleaseEvent, MAX_CANVAS_COORD, MAX_DISPLAY_DIM,
    MAX_WIRE_EPOCH,
};
#[cfg(feature = "input-bench")]
use seam_net::input_trace::{self, Stage};
use seam_net::{
    join_space_discover_and_dial, join_space_with_candidates, sanitize_name,
    set_current_thread_high_priority, BenchReport,
    BulkNoiseAuth, IpBackoffConfig, JoinError, NetConfig, NetError, NetEvent, NetInputEvent,
    NetNode, NodeIdentity, PeerHandle, RingRecorder, SpaceMembership, SpaceSecret, UdpFaultConfig,
    DEFAULT_JOIN_DISCOVERY_TIMEOUT, DEFAULT_PEER_TIMEOUT, DEFAULT_PING_INTERVAL, DEFAULT_PORT,
    DEFAULT_UDP_FALLBACK_TIMEOUT, DEFAULT_UDP_KEEPALIVE_INTERVAL,
};
use seam_platform::{
    BlockedEdge, Capture, CapturedEvent, DisplayPosition, Displays, Inject, PermissionKind,
    PermissionStatus, SyntheticInput,
};
use seam_proto::{
    protocol_version_mismatch_message, DisplayInfo, FocusState, HostId, HostInfo, Layout, Message,
    MomentumPhase, Motion, Os, Platform, PointerDevice, ScrollEvent, ScrollPhase, SpaceOptions, SpaceState,
};
use tokio::runtime::{Builder as RuntimeBuilder, Handle as RuntimeHandle, Runtime};
use tokio::sync::{broadcast, mpsc, Notify};

use crate::audio::{AudioManager, AudioSnapshot};
use crate::crossing_diagnostics::{Recorder, Step};
use crate::clipboard::ClipboardManager;
use crate::password_vault::{PasswordVault, PasswordVaultKind};
use crate::config::{
    current_os, current_platform, decode_static_pub_hex, encode_static_pub_hex, Config, KnownPeer, Options,
    SpaceConfig, MAX_WIRE_VERSION,
};
use crate::space::{
    apply_change_password, apply_regenerate_code, apply_remove_member, apply_set_allow_joins,
    build_joined_space, build_space_snapshot, code_advice, create_owner_space,
    member_code_still_current, membership_from_config, migrate_legacy_space, normalize_password,
    resolve_manual_addrs,
};
use crate::types::{
    ArrangementNotice, EngineDiagnostics, EngineEvent, EngineNotice, JoinsAutoClosed,
    LocalHostSnapshot, PeerCompatibility, PeerSnapshot, PermissionsSnapshot, Snapshot,
};

mod profiles;
mod availability;
mod clipboard_history;
mod focus_cue;
mod feel;
mod file_drag;
mod jump_stay;
// MockHandle::emit invokes the sink on its caller's thread. Sample the actual
// choice under the hot lock, without taking a second snapshot in the race.
#[cfg(test)]
thread_local! {
    pub(crate) static JUMP_AT_KEY: std::cell::Cell<Option<(Option<usize>, &'static str)>> =
        const { std::cell::Cell::new(None) };
}
mod motion_replay;
mod motion_skip;
mod return_fix;
mod slow_channel;
mod shortcuts;
#[cfg(test)]
mod weak_link_bench;
#[cfg(test)] mod sender_cost_bench;
#[cfg(test)] mod recorded_link_bench;
#[cfg(test)]
pub(crate) mod test_link;
#[cfg(test)]
mod focus_sim;
#[cfg(test)]
mod handoff_disconnect;
use availability::InputStatus;
use seam_platform::InputBlock;
use seam_proto::InputAvailability;

/// Trailing debounce duration for background `config.json` persistence off the receive hot path.
const CONFIG_SAVE_DEBOUNCE: Duration = Duration::from_millis(200);

/// Period of the always-on link diagnostics rows (`link-quality.tsv`).
const LINK_LOG_INTERVAL: Duration = Duration::from_secs(1);

/// Threshold above which an OS `Inject` call logs a latency warning (8 ms).
const SLOW_INJECT_WARN_US: u64 = 8_000;

/// Hard capacity of the bounded `seam-inject` job queue (prevents memory exhaustion under floods).
const INJECT_QUEUE_CAP: usize = 4096;

/// Soft queue threshold above which droppable high-rate input events (`Motion`, key/button presses,
/// repeats, scroll) are dropped so headroom always remains for focus/lifecycle/release jobs.
const INJECT_QUEUE_DROPPABLE_CAP: usize = 3072;

/// Maximum displays accepted from a single remote peer in `Message::Displays`.
const MAX_DISPLAYS_PER_HOST: usize = 32;

/// Interval for polling OS permissions while input capture is inactive (auto-recovery).
const DEFAULT_PERMISSION_POLL_INTERVAL: Duration = Duration::from_millis(1500);

/// How long "Allow new computers" stays on before it turns itself off (SEAM-08-24). It also
/// turns off as soon as a computer joins. An open Space is the only state in which someone
/// who has the code and password can get in, so it should not last longer than adding a
/// computer takes.
const DEFAULT_JOINS_OPEN_FOR: Duration = Duration::from_secs(10 * 60);

/// How often the owner checks whether joining has been open for too long.
const JOINS_DEADLINE_CHECK: Duration = Duration::from_millis(500);

/// Number of inactive permission-poll ticks between direct `capture.start()` retries even when
/// OS preflight (`CGPreflightListenEventAccess`) has not yet flipped to `true`.
const DIRECT_CAPTURE_RETRY_TICKS: u32 = 3;

/// Rate-limit cooldown for warning/error notifications when remote input is dropped due to
/// missing Accessibility permission.
const INJECT_PERMISSION_WARN_COOLDOWN_MS: u64 = 5_000;

/// Returns `true` when `SEAM_TRACE_FOCUS=1` (or `true`/`yes`) is set in the process environment,
/// enabling `info`-level logging of every focus transition with its exact reason.
fn trace_focus_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("SEAM_TRACE_FOCUS")
            .ok()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
    })
}

#[allow(clippy::too_many_arguments)]
fn log_focus_transition(
    reason: &'static str,
    prev_focus: FocusState,
    next_focus: FocusState,
    prev_grabbed: bool,
    next_grabbed: bool,
    independent: bool,
    screen_locked: bool,
    detail: &str,
) {
    if trace_focus_enabled() {
        tracing::info!(
            target: "seam_focus",
            reason,
            from_host = %prev_focus.host,
            from_driver = %prev_focus.driver,
            from_epoch = prev_focus.epoch,
            to_host = %next_focus.host,
            to_driver = %next_focus.driver,
            to_epoch = next_focus.epoch,
            prev_grabbed,
            next_grabbed,
            independent,
            screen_locked,
            detail,
            "focus transition"
        );
    }
}

/// Enqueue a job onto `seam-inject` without letting high-rate input floods starve critical
/// focus/release/lifecycle jobs or exhaust memory.
fn enqueue_inject(tx: &flume::Sender<InjectJob>, mut job: InjectJob) {
    let droppable = matches!(
        &job,
        InjectJob::Motion { .. }
            | InjectJob::Message {
                message: Message::Motion(_)
                    | Message::Key { down: true, .. }
                    | Message::KeyRepeat { .. }
                    | Message::MouseButton { down: true, .. }
                    | Message::Scroll { .. },
                ..
            }
    );
    if droppable {
        let depth = tx.len();
        if depth < INJECT_QUEUE_DROPPABLE_CAP {
            if let Err(err) = tx.try_send(job) {
                let mut lost = err.into_inner();
                if let Some(stamp) = lost.receipt() {
                    stamp.dropped();
                }
            }
        } else if let Some(stamp) = job.receipt() {
            stamp.dropped();
        }
    } else {
        let _ = tx.send(job);
    }
}

fn sanitize_remote_displays(mut displays: Vec<DisplayInfo>) -> Vec<DisplayInfo> {
    displays.truncate(MAX_DISPLAYS_PER_HOST);
    let mut ids = HashSet::new();
    displays.retain(|d| d.width > 0 && d.height > 0 && ids.insert(d.id));
    for d in &mut displays {
        d.name = sanitize_name(&d.name, 128, "Display");
        d.width = d.width.min(MAX_DISPLAY_DIM);
        d.height = d.height.min(MAX_DISPLAY_DIM);
        d.local_x = d.local_x.clamp(-MAX_CANVAS_COORD, MAX_CANVAS_COORD);
        d.local_y = d.local_y.clamp(-MAX_CANVAS_COORD, MAX_CANVAS_COORD);
        if !d.scale.is_finite() || !(0.25..=16.0).contains(&d.scale) {
            d.scale = 1.0;
        }
    }
    displays
}

/// Platform backend bundle passed to [`Engine::start_with_backend`].
pub struct PlatformBackend {
    pub displays: Box<dyn Displays>,
    pub capture: Box<dyn Capture>,
    pub inject: Box<dyn Inject>,
    /// What this computer says it runs in protocol-8 messages (`platform.wire_os()`).
    pub os: Os,
    /// What it really runs.
    pub platform: Platform,
    pub permissions: Arc<dyn Fn() -> PermissionStatus + Send + Sync>,
    pub request_permissions: Arc<dyn Fn() + Send + Sync>,
    pub request_permission: Arc<dyn Fn(PermissionKind) + Send + Sync>,
    pub heal_cursor: Arc<dyn Fn() + Send + Sync>,
    pub clipboard: Arc<dyn ClipboardBackend>,
    pub clipboard_downloads_dir: Option<PathBuf>,
    pub audio: Arc<dyn AudioBackend>,
    /// What the hand is dragging on this computer. The native ones say "nothing" for now.
    pub drag: Arc<dyn seam_clipboard::DragBackend>,
}

impl PlatformBackend {
    /// Construct the native OS platform backend via `seam_platform::backend()`, performing
    /// one-time OS process initialization (`seam_platform::init_process()`) and healing any stale
    /// cursor state (`seam_platform::heal_cursor()`) first.
    pub fn native() -> Self {
        seam_platform::init_process();
        seam_platform::heal_cursor();
        let (displays, capture, inject) = seam_platform::backend();
        Self {
            displays,
            capture,
            inject,
            os: current_os(),
            platform: current_platform(),
            permissions: Arc::new(seam_platform::permissions),
            request_permissions: Arc::new(seam_platform::request_permissions),
            request_permission: Arc::new(seam_platform::request_permission),
            heal_cursor: Arc::new(seam_platform::heal_cursor),
            clipboard: Arc::from(seam_clipboard::native_backend()),
            clipboard_downloads_dir: None,
            audio: seam_audio::native_backend(),
            drag: Arc::from(seam_clipboard::native_drag_backend()),
        }
    }
}

/// What to tell the user when creating or joining a Space fails because the network could not
/// start: what is wrong, and what to do.
fn network_start_message(err: &anyhow::Error) -> String {
    let port_taken = err.chain().any(|cause| {
        let io = match cause.downcast_ref::<NetError>() {
            Some(NetError::Io(io)) => Some(io),
            _ => cause.downcast_ref::<std::io::Error>(),
        };
        // Windows reports a port that another program holds exclusively as "access denied".
        io.is_some_and(|io| {
            matches!(
                io.kind(),
                std::io::ErrorKind::AddrInUse | std::io::ErrorKind::PermissionDenied
            )
        })
    });
    if port_taken {
        "Another program is using Seam's network port. Close other copies of Seam or restart this computer, then try again."
            .to_string()
    } else {
        format!("Seam could not start its network. Restart Seam and try again. ({err:#})")
    }
}

/// Optional overrides for starting an [`Engine`] (defaults are production settings).
#[derive(Debug, Clone)]
pub struct EngineStartOptions {
    /// Explicit TCP/UDP bind address (e.g. `Some(127.0.0.1:0)` in tests). `None` binds dual-stack
    /// `[::]:options.port` with IPv4 fallback.
    pub bind_addr: Option<SocketAddr>,
    /// Enable mDNS discovery (`_seam._tcp.local.`). Default `true`.
    pub enable_mdns: bool,
    /// Heartbeat Ping interval. Default 250 ms.
    pub ping_interval: Duration,
    /// Peer inactivity timeout across TCP and UDP. Default 4000 ms.
    pub peer_timeout: Duration,
    /// UDP keepalive interval while a peer link is active. Default 100 ms.
    pub udp_keepalive_interval: Duration,
    /// Duration before falling back to TCP for Motion when UDP is blocked. Default 2 s.
    pub udp_fallback_timeout: Duration,
    /// Optional deterministic UDP fault injection for automated tests.
    pub udp_fault: UdpFaultConfig,
    /// Per-IP brute-force authentication backoff configuration.
    pub ip_backoff: IpBackoffConfig,
    /// Optional host ID override used only when creating a fresh `config.json`.
    pub host_id: Option<HostId>,
    /// Optional host name override used only when creating a fresh `config.json`.
    pub host_name: Option<String>,
    /// Interval for polling OS permissions while capture is inactive. Default 1.5 s.
    pub permission_poll_interval: Duration,
    /// Close joining by itself when a computer joins and after `joins_open_for`. Default `true`.
    /// Tools and tests that add several computers in a row turn it off.
    pub auto_close_joins: bool,
    /// How long joining stays open before it closes by itself. Default 10 minutes.
    pub joins_open_for: Duration,
    /// Where the owner's Space password is kept for looking it up later. Default: memory only,
    /// so that tests and tools never write to the OS store. [`Engine::start`] uses the OS store.
    pub password_vault: PasswordVaultKind,
    /// Test only: hold what arrives from the network the way a weak link would.
    #[cfg(test)]
    pub(crate) inbound_link: Option<test_link::LinkShape>,
    /// Test only: `false` makes this computer hand the cursor over as 0.8.5 did.
    #[cfg(test)]
    pub(crate) handoff_echo: bool,
    /// Test only: `false` makes this computer know nothing of jump keys and "Stay here", as
    /// 0.8.5 did.
    #[cfg(test)]
    pub(crate) jump_stay: bool,
    /// Test only: `true` makes this computer treat the cursor as 0.8.0 to 0.8.6-beta.1 did: it
    /// refuses it after an emergency release, forgets a claim it cannot take over, and says
    /// where the cursor is only once.
    #[cfg(test)]
    pub(crate) old_focus_rules: bool,
    /// Test only: no thread of its own runs this engine. The test takes the jobs of the inject
    /// queue itself and sets the time, in milliseconds (see `focus_sim`).
    #[cfg(test)]
    pub(crate) stepped: Option<Arc<AtomicU64>>,
}

impl EngineStartOptions {
    /// `true` only in a test that plays an older computer.
    fn has_old_focus_rules(&self) -> bool {
        #[cfg(test)]
        {
            self.old_focus_rules
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    /// `true` only in a test that runs the engine's queues by hand.
    fn is_stepped(&self) -> bool {
        #[cfg(test)]
        {
            self.stepped.is_some()
        }
        #[cfg(not(test))]
        {
            false
        }
    }
}

impl Default for EngineStartOptions {
    fn default() -> Self {
        Self {
            bind_addr: None,
            enable_mdns: true,
            ping_interval: DEFAULT_PING_INTERVAL,
            peer_timeout: DEFAULT_PEER_TIMEOUT,
            udp_keepalive_interval: DEFAULT_UDP_KEEPALIVE_INTERVAL,
            udp_fallback_timeout: DEFAULT_UDP_FALLBACK_TIMEOUT,
            udp_fault: UdpFaultConfig::default(),
            ip_backoff: IpBackoffConfig::default(),
            host_id: None,
            host_name: None,
            permission_poll_interval: DEFAULT_PERMISSION_POLL_INTERVAL,
            auto_close_joins: true,
            joins_open_for: DEFAULT_JOINS_OPEN_FOR,
            password_vault: PasswordVaultKind::Memory,
            #[cfg(test)]
            inbound_link: None,
            #[cfg(test)]
            handoff_echo: true,
            #[cfg(test)]
            jump_stay: true,
            #[cfg(test)]
            old_focus_rules: false,
            #[cfg(test)]
            stepped: None,
        }
    }
}

/// Dedicated high-priority OS thread running a Tokio `current_thread` runtime exclusively for
/// network I/O (`NetNode` TCP readers/writers/heartbeats), isolated from background workers.
struct NetIoRuntime {
    handle: RuntimeHandle,
    shutdown: Arc<Notify>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl NetIoRuntime {
    fn start() -> Result<Self> {
        let shutdown = Arc::new(Notify::new());
        let shutdown_c = Arc::clone(&shutdown);
        let (tx, rx) = flume::bounded::<Result<RuntimeHandle>>(1);

        let thread = std::thread::Builder::new()
            .name("seam-net-io".into())
            .spawn(move || {
                set_current_thread_high_priority();
                let rt = match RuntimeBuilder::new_current_thread().enable_all().build() {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ = tx.send(Err(anyhow!("failed to build seam-net-io runtime: {err}")));
                        return;
                    }
                };
                let _ = tx.send(Ok(rt.handle().clone()));
                rt.block_on(async move {
                    shutdown_c.notified().await;
                });
                rt.shutdown_timeout(Duration::from_millis(300));
            })
            .context("failed to spawn seam-net-io thread")?;

        let handle = rx
            .recv()
            .map_err(|_| anyhow!("seam-net-io thread exited during startup"))??;

        Ok(Self {
            handle,
            shutdown,
            thread: Mutex::new(Some(thread)),
        })
    }

    fn handle(&self) -> &RuntimeHandle {
        &self.handle
    }

    fn shutdown(&self) {
        // The runtime may have published its handle before registering the sole waiter.
        self.shutdown.notify_one();
        if let Some(t) = self
            .thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = t.join();
        }
    }
}

/// Fast-path state accessed synchronously by the OS capture hook thread and `seam-inject` thread.
///
/// Lock discipline:
/// - Never held across `.await`, TCP writes, disk I/O, or platform `set_grab`/`Inject` calls.
/// - Lock order: if both `EngineState` and `HotState` are locked, ALWAYS lock `EngineState` first.
struct HotState {
    return_fix: return_fix::ReturnFix,
    crossings: Recorder,
    session: FocusSession,
    local_displays: Vec<DisplayInfo>,
    /// Layout filtered to `local_host` + currently online peers so the cursor never crosses onto
    /// an offline host.
    effective_layout: Layout,
    full_layout: Layout,
    input: InputStatus,
    /// Direct non-blocking senders + OS metadata for every online peer.
    peer_routes: HashMap<HostId, (Os, PeerHandle)>,
    /// Focus announcement referencing a peer not yet connected directly (adopted if that peer
    /// connects before any newer epoch arrives).
    deferred_focus: Option<FocusState>,
    last_active_host: HostId,
    shutting_down: bool,
    /// The Space's other computers and their displays, for the place a jump names (see
    /// `jump_stay`).
    peer_displays: HashMap<HostId, Vec<DisplayInfo>>,
    /// The computers as the jump hotkeys number them.
    jump_order: Vec<HostId>,
    /// The pin state the peers were last told, and the one the UI was last shown.
    stay_told: seam_core::Stay,
    stay_shown: Option<crate::types::StaySnapshot>,
    /// Peers that can open their clipboard history when asked (see `clipboard_history`).
    history_peers: HashSet<HostId>,
}

struct PeerRecord {
    host: HostInfo,
    slow_channel: slow_channel::Episodes,
    sleep_disconnect: Option<InputAvailability>,
    online: bool,
    sender: Option<PeerHandle>,
    address: Option<IpAddr>,
    compat: Option<PeerCompatibility>,
}

struct EngineState {
    config: Config,
    config_gen: u64,
    local_host: HostInfo,
    peers: HashMap<HostId, PeerRecord>,
    layout: Layout,
    arrangement_notice: Option<ArrangementNotice>,
    /// Peer that remotely redirected `audio_output_host` causing this host to start sending audio.
    audio_redirected_by: Option<HostId>,
    /// Owner only: since when joining has been open, for closing it after `joins_open_for`.
    joins_opened_at: Option<Instant>,
    /// Owner only: why joining last closed by itself. Cleared when it is opened again.
    joins_auto_closed: Option<JoinsAutoClosed>,
    /// Why the saved Space could not start its network at launch. Kept for the snapshot,
    /// because the error event fires before anything can subscribe.
    network_error: Option<String>,
    /// Awaiting the updated display inventory of any host whose OS origins changed on Apply.
    pending_profile: Option<seam_proto::LayoutProfile>,
    space_options: SpaceOptions,
    net: Option<Arc<NetNode>>,
    net_task: Option<tokio::task::JoinHandle<()>>,
    manual_addrs: Vec<SocketAddr>,
}

impl EngineState {
    fn next_config_snapshot(&mut self) -> (u64, Config) {
        self.config_gen += 1;
        (self.config_gen, self.config.clone())
    }
}

/// Off-hot-path debounced `config.json` writer using `tokio::task::spawn_blocking`.
struct ConfigPersister {
    config_dir: PathBuf,
    pending: Mutex<Option<(u64, Config)>>,
    last_written_gen: Mutex<u64>,
    dirty_notify: Notify,
    shutdown_notify: Notify,
    /// Test only: runs before each write to disk. It may block (a slow disk) or fail.
    #[cfg(test)]
    save_hook: Mutex<Option<SaveHook>>,
}

#[cfg(test)]
type SaveHook = Box<dyn FnMut() -> Result<()> + Send>;

impl ConfigPersister {
    fn new(config_dir: PathBuf) -> Self {
        Self {
            config_dir,
            pending: Mutex::new(None),
            last_written_gen: Mutex::new(0),
            dirty_notify: Notify::new(),
            shutdown_notify: Notify::new(),
            #[cfg(test)]
            save_hook: Mutex::new(None),
        }
    }

    fn schedule(&self, generation: u64, config: Config) {
        {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            if guard.as_ref().is_none_or(|(g, _)| generation >= *g) {
                *guard = Some((generation, config));
            }
        }
        self.dirty_notify.notify_one();
    }

    fn flush_now(&self) -> Result<()> {
        let mut last_written = self
            .last_written_gen
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let item = self.pending.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some((generation, config)) = item {
            if generation > *last_written {
                #[cfg(test)]
                if let Some(hook) = self.save_hook.lock().unwrap().as_mut() {
                    hook()?;
                }
                config.save(&self.config_dir)?;
                *last_written = generation;
            }
        }
        Ok(())
    }

    fn save_now(&self, generation: u64, config: Config) -> Result<()> {
        self.schedule(generation, config);
        self.flush_now()
    }

    fn signal_shutdown(&self) {
        self.shutdown_notify.notify_one();
    }
}

async fn config_writer_loop(persister: Arc<ConfigPersister>) {
    loop {
        tokio::select! {
            _ = persister.shutdown_notify.notified() => break,
            _ = persister.dirty_notify.notified() => {}
        }

        loop {
            tokio::select! {
                _ = persister.shutdown_notify.notified() => return,
                _ = persister.dirty_notify.notified() => continue,
                _ = tokio::time::sleep(CONFIG_SAVE_DEBOUNCE) => break,
            }
        }

        let p = Arc::clone(&persister);
        match tokio::task::spawn_blocking(move || p.flush_now()).await {
            Ok(Ok(())) => {}
            Ok(Err(err)) => tracing::warn!(error = %err, "debounced config save failed"),
            Err(err) => tracing::warn!(error = %err, "debounced config save task failed"),
        }
    }
}

enum EngineCmd {
    DisplaysChanged,
    InputBlock(InputBlock, bool, Option<flume::Sender<()>>),
}

impl InjectJob {
    fn receipt(&mut self) -> Option<&mut seam_net::gauges::Receipt> {
        match self {
            Self::Motion { receipt, .. } | Self::Message { receipt, .. } => receipt.as_mut(),
            _ => None,
        }
    }
}

type Stamp = Option<seam_net::gauges::Receipt>;
type ReceiverTracker = seam_core::ReceiverTracker<Stamp>;

/// Work item processed serially on the dedicated high-priority `seam-inject` OS thread.
enum InjectJob {
    Heartbeat,
    ReleaseInputs,
    ReleaseHeld,
    RestoreInputs,
    PeerConnected {
        peer_id: HostId,
        os: Os,
        sender: PeerHandle,
    },
    PeerConnectionLost {
        peer_id: HostId,
    },
    /// We missed availability reports, but the transport can still carry releases.
    PeerLeaseExpired {
        peer_id: HostId,
    },
    /// The peer's control stream stands still: let go of the keys it holds here that repeat.
    PeerControlSilent {
        peer_id: HostId,
    },
    Motion {
        from: HostId,
        motion: Motion,
        receipt: Stamp,
        /// When the datagram reached this computer.
        at: Instant,
    },
    /// The timing of a keepalive from `from` (see `NetInputEvent::LinkDelay`), for the replay.
    LinkDelay {
        from: HostId,
        at: Instant,
        offset_us: i64,
    },
    Message {
        from: HostId,
        receipt: Stamp,
        message: Message,
    },
    LocalWarp {
        focus: FocusState,
        display_id: u32,
        x: f64,
        y: f64,
    },
    LocalReplays(Vec<PendingLocalEvent>),
    /// Move this computer's own cursor for a report of its own device that the system did not
    /// move it for (`CapturedEvent::CarryMove`), while focus is still at `epoch`.
    LocalCarry {
        dx: f64,
        dy: f64,
        drag: Option<seam_proto::Button>,
        from: Option<(f64, f64)>,
        epoch: u64,
    },
    ReleaseAllLocal {
        ack: flume::Sender<()>,
    },
    /// Answers once every job queued before it has run.
    Barrier {
        ack: flume::Sender<()>,
    },
    Shutdown,
}

/// How long a jump home waits for the cursor to be put back before the next input is read.
const JUMP_PLACE_WAIT: Duration = Duration::from_millis(50);

/// The presses among `actions` that stay down after them, each with the computer it goes to.
fn presses_sent(actions: &[FocusAction]) -> Vec<(HostId, Message)> {
    let mut presses: Vec<(HostId, Message)> = Vec::new();
    for action in actions {
        let FocusAction::SendTcp { to, message } = action else { continue };
        match *message {
            Message::Key { down: true, .. } | Message::MouseButton { down: true, .. } => {
                presses.push((*to, message.clone()));
            }
            Message::Key { usage, down: false, .. } => presses.retain(|(host, press)| {
                !(host == to && matches!(*press, Message::Key { usage: pressed, .. } if pressed == usage))
            }),
            Message::MouseButton { button, down: false, .. } => presses.retain(|(host, press)| {
                !(host == to && matches!(*press, Message::MouseButton { button: pressed, .. } if pressed == button))
            }),
            _ => {}
        }
    }
    presses
}

/// A press is sent after the lock it was decided under. If the cursor went elsewhere in between,
/// the release made for that was sent first and the computer that got both holds the key: send
/// the release again, behind the press.
fn release_overtaken_presses(shared: &SharedEngine, presses: &[(HostId, Message)]) {
    let releases: Vec<(PeerHandle, Message)> = {
        let hot = shared.hot.lock().expect("hot lock");
        presses
            .iter()
            .filter_map(|(to, press)| {
                let release = hot.session.release_overtaken(*to, press)?;
                Some((hot.peer_routes.get(to)?.1.clone(), release))
            })
            .collect()
    };
    for (sender, release) in releases {
        let _ = sender.send(release);
    }
}

/// Resolved actions collected while holding `HotState`, executed immediately AFTER dropping the lock.
struct ResolvedEffects {
    grab_before_send: Option<bool>,
    tcp_sends: Vec<(PeerHandle, Message)>,
    motion_sends: Vec<(PeerHandle, Motion)>,
    grab_after_send: Option<bool>,
    warp_local: Option<(FocusState, u32, f64, f64)>,
    replays: Vec<PendingLocalEvent>,
    active_host_changed: Option<HostId>,
}

impl ResolvedEffects {
    /// Execute resolved effects from any thread (capture hook, control task, or API caller).
    /// OS `Inject` work (`warp_local` / `replays`) is dispatched to the dedicated `seam-inject`
    /// thread via `shared.inject_tx`.
    fn execute(self, shared: &SharedEngine) {
        let focus_moved = self.changes_cursor_ownership();
        let put_at = self.warp_local.map(|(_, display_id, x, y)| (display_id, x, y));
        if let Some(grab) = self.grab_before_send {
            set_capture_grab(shared, grab);
        }
        if !self.tcp_sends.is_empty() || !self.motion_sends.is_empty() {
            shared.clipboard.notify_input_activity();
        }
        for (sender, msg) in self.tcp_sends {
            let _ = sender.send(msg);
        }
        for (sender, motion) in self.motion_sends {
            let _ = sender.send_motion(motion);
        }
        if let Some(grab) = self.grab_after_send {
            set_capture_grab(shared, grab);
        }
        if let Some((focus, display_id, x, y)) = self.warp_local {
            let _ = shared
                .inject_tx
                .send(InjectJob::LocalWarp { focus, display_id, x, y });
        }
        if !self.replays.is_empty() {
            let _ = shared.inject_tx.send(InjectJob::LocalReplays(self.replays));
        }
        if let Some(new_active) = self.active_host_changed {
            shared.clipboard.on_active_host_changed(new_active);
            let _ = shared.events_tx.send(EngineEvent::ActiveHostChanged);
            let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
        }
        if focus_moved {
            sync_pointer_overlay(shared);
            jump_stay::sync(shared);
            focus_cue::sync(shared, put_at);
        }
    }

    /// `true` only for effects of a focus transition, never for plain forwarded motion or keys,
    /// so the pointer overlay is re-evaluated off the motion path.
    #[inline]
    fn changes_cursor_ownership(&self) -> bool {
        self.grab_before_send.is_some()
            || self.grab_after_send.is_some()
            || self.warp_local.is_some()
            || self.active_host_changed.is_some()
    }

    /// Execute resolved effects directly inline on the dedicated `seam-inject` thread (zero extra
    /// queue hops for `warp_local` / `replays`).
    fn execute_on_inject_thread(self, shared: &SharedEngine) -> bool {
        let focus_moved = self.changes_cursor_ownership();
        let put_at = self.warp_local.map(|(_, display_id, x, y)| (display_id, x, y));
        if let Some(grab) = self.grab_before_send {
            set_capture_grab(shared, grab);
        }
        if !self.tcp_sends.is_empty() || !self.motion_sends.is_empty() {
            shared.clipboard.notify_input_activity();
        }
        for (sender, msg) in self.tcp_sends {
            let _ = sender.send(msg);
        }
        for (sender, motion) in self.motion_sends {
            let _ = sender.send_motion(motion);
        }
        if let Some(grab) = self.grab_after_send {
            set_capture_grab(shared, grab);
        }
        let placed = self.warp_local.is_none_or(|(_, display_id, x, y)| {
            can_inject_local(shared) && timed_inject(&shared.inject_latency, "move_abs", || {
                shared.inject.place_entry(display_id, x, y)
            })
        });
        replay_local(shared, self.replays, placed);
        if let Some(new_active) = self.active_host_changed {
            shared.clipboard.on_active_host_changed(new_active);
            let _ = shared.events_tx.send(EngineEvent::ActiveHostChanged);
            let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
        }
        if focus_moved {
            sync_pointer_overlay(shared);
            jump_stay::sync(shared);
            if placed {
                focus_cue::sync(shared, put_at);
            }
        }
        placed
    }
}

/// What decides whether the pointer overlay is armed, taken from `HotState` under its lock.
#[derive(Debug, Clone, Copy)]
struct OverlayFacts {
    shutting_down: bool,
    /// The `InputBlock` bits that are set; `0` when input is accepted.
    block_bits: u8,
    /// This computer is the focus host and its own cursor is not grabbed.
    holds_cursor: bool,
    peers: usize,
    /// At least one connected peer has reported its availability and its view of the focus.
    focus_settled: bool,
}

/// Why the pointer overlay is not wanted, as a fixed word and a number for the diagnostic trail,
/// or `None` while it is wanted.
///
/// It is wanted while this computer holds the Space cursor and a connected peer could drive it.
/// The platform then draws only if the OS itself shows no pointer because this computer has no
/// pointing device; with a local mouse nothing visible changes.
///
/// Arming needs more than staying armed. When a link comes up, each side still has the focus it
/// had alone, so both believe for a moment that they hold the cursor; arming then would flash a
/// pointer on the computer that is about to be grabbed. So the overlay is first armed only once a
/// peer's `Focus` has been heard. An overlay that is already armed stays armed while a link is
/// replaced, as long as this computer keeps the cursor and a peer.
fn overlay_obstacle(facts: OverlayFacts, armed: bool) -> Option<(&'static str, u32)> {
    if facts.shutting_down {
        Some(("shutdown", 0))
    } else if facts.block_bits != 0 {
        Some(("input_blocked", facts.block_bits.into()))
    } else if !facts.holds_cursor {
        Some(("cursor_elsewhere", 0))
    } else if facts.peers == 0 {
        Some(("no_peer", 0))
    } else if !armed && !facts.focus_settled {
        Some(("focus_unsettled", 0))
    } else {
        None
    }
}

fn overlay_facts(hot: &HotState) -> OverlayFacts {
    OverlayFacts {
        shutting_down: hot.shutting_down,
        block_bits: hot.input.block_bits(),
        holds_cursor: hot.session.is_focus() && !hot.session.is_grabbed(),
        peers: hot.peer_routes.len(),
        focus_settled: hot
            .peer_routes
            .keys()
            .any(|id| hot.input.focus_settled_with(*id)),
    }
}

/// Bring the platform's pointer overlay in line with the current focus state.
///
/// Called on focus transitions, when a peer's `Focus` confirms the state, from the periodic
/// safety loop (peers coming and going, input blocks) and on shutdown. Never called per motion
/// event. Callers must not hold `hot`.
fn sync_pointer_overlay(shared: &SharedEngine) {
    let mut armed = shared
        .pointer_overlay_armed
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (obstacle, logged) = {
        let hot = shared.hot.lock().unwrap_or_else(|e| e.into_inner());
        // Only Windows has an overlay; elsewhere the trail would be noise.
        (
            overlay_obstacle(overlay_facts(&hot), *armed),
            shared.local_platform == Platform::Windows,
        )
    };
    let wanted = obstacle.is_none();
    if *armed != wanted {
        *armed = wanted;
        shared.inject.set_pointer_overlay_armed(wanted);
        if logged {
            match obstacle {
                None => shared.overlay_log.note("armed", "cursor_here", 0),
                Some((reason, n)) => shared.overlay_log.note("disarmed", reason, n),
            }
        }
    }
}

/// Move the overlay's events, the engine's and the platform's, to `pointer-overlay.tsv`.
fn flush_overlay_log(shared: &SharedEngine) {
    shared
        .overlay_log
        .flush(shared.inject.take_pointer_overlay_events());
}

/// Move the rows the capture backend finished to `cursor-return.tsv`. Never waits for the
/// capture lock: the rows are still there at the next round.
fn flush_return_log(shared: &SharedEngine) {
    let rows = match shared.capture.try_read() {
        Ok(capture) => capture.take_cursor_return_rows(),
        Err(_) => return,
    };
    shared.return_log.flush(rows);
}

fn set_capture_grab(shared: &SharedEngine, grab: bool) {
    let _serial = shared.grab_effect.lock().expect("grab lock");
    let Ok(capture) = shared.capture.try_read() else { return; };
    let hot = shared.hot.lock().expect("hot lock");
    let desired = !hot.shutting_down && !hot.input.blocked() && hot.session.is_grabbed();
    drop(hot);
    if grab != desired { return; } // A newer focus transition already won.
    if !grab || (shared.capture_active.load(Ordering::Acquire) && capture.is_active()) {
        capture.set_grab(grab);
        #[cfg(test)]
        if !grab {
            shared.test_releases.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn resolve_focus_actions_traced(
    hot: &mut HotState,
    reason: &'static str,
    prev_focus: FocusState,
    prev_grabbed: bool,
    detail: &str,
    actions: Vec<FocusAction>,
) -> ResolvedEffects {
    let next_focus = hot.session.focus();
    let next_grabbed = hot.session.is_grabbed();
    let has_focus_take = actions.iter().any(|a| {
        matches!(
            a,
            FocusAction::SendTcp {
                message: Message::FocusTake { .. },
                ..
            }
        )
    });
    if prev_focus != next_focus || prev_grabbed != next_grabbed || has_focus_take {
        hot.return_fix.cancel();
        log_focus_transition(
            reason,
            prev_focus,
            next_focus,
            prev_grabbed,
            next_grabbed,
            hot.session.is_independent(),
            hot.session.is_screen_locked(),
            detail,
        );
    }
    resolve_focus_actions_as(hot, actions, reason)
}

fn resolve_focus_actions(hot: &mut HotState, actions: Vec<FocusAction>) -> ResolvedEffects {
    resolve_focus_actions_as(hot, actions, "recovery")
}

fn resolve_focus_actions_as(hot: &mut HotState, actions: Vec<FocusAction>, reason: &str) -> ResolvedEffects {
    let mut grab_before_send = None;
    let mut grab_after_send = None;
    let mut tcp_sends = Vec::new();
    let mut motion_sends = Vec::new();
    let mut warp_local = None;
    let mut replays = Vec::new();

    let capture_active = hot.session.is_capture_active();
    for action in actions {
        match action {
            FocusAction::SetGrab(true) => {
                if capture_active {
                    grab_before_send = Some(true);
                }
            }
            FocusAction::SetGrab(false) => grab_after_send = Some(false),
            FocusAction::WarpLocal { display_id, x, y } => {
                warp_local = Some((hot.session.focus(), display_id, x, y));
            }
            FocusAction::ReplayLocal(ev) => replays.push(ev),
            FocusAction::SendTcp { to, message } => {
                if let Some((_, sender)) = hot.peer_routes.get(&to) {
                    tcp_sends.push((sender.clone(), message));
                }
            }
            FocusAction::BroadcastTcp { except, message } => {
                for (&peer_id, (_, sender)) in &hot.peer_routes {
                    if Some(peer_id) != except {
                        tcp_sends.push((sender.clone(), message.clone()));
                    }
                }
            }
            FocusAction::SendMotion { to, motion } => {
                if let Some((_, sender)) = hot.peer_routes.get(&to) {
                    motion_sends.push((sender.clone(), motion));
                }
            }
        }
    }

    let now_active = hot.session.active_host();
    let local = hot.session.local_host();
    if !hot.shutting_down {
        if now_active == local && hot.last_active_host != local && !matches!(reason, "grant" | "focus_msg") {
            let conn = hot.peer_routes.get(&hot.last_active_host).map(|(_, peer)| peer.conn_id());
            hot.crossings.arrive(reason, conn, hot.session.focus().epoch);
        } else if now_active != local && hot.last_active_host == local {
            hot.crossings.depart(reason);
        }
    }
    let active_host_changed = if now_active != hot.last_active_host {
        hot.last_active_host = now_active;
        Some(now_active)
    } else {
        None
    };

    ResolvedEffects {
        grab_before_send,
        tcp_sends,
        motion_sends,
        grab_after_send,
        warp_local,
        replays,
        active_host_changed,
    }
}

struct SharedEngine {
    started_at: Instant,
    start_opts: EngineStartOptions,
    identity: NodeIdentity,
    /// Wakes a join that is waiting for the network, so the user can cancel it.
    join_cancel: tokio::sync::Notify,
    /// The owner's Space password, kept so the owner can look it up. Never in a snapshot.
    password_vault: PasswordVault,
    displays: Arc<dyn Displays>,
    inject: Arc<dyn Inject>,
    grab_effect: Mutex<()>,
    #[cfg(test)]
    test_releases: AtomicU64,
    /// Last value passed to `Inject::set_pointer_overlay_armed`. Lock order: before `hot`.
    pointer_overlay_armed: Mutex<bool>,
    capture: SharedCapture,
    permissions_fn: Arc<dyn Fn() -> PermissionStatus + Send + Sync>,
    request_permissions_fn: Arc<dyn Fn() + Send + Sync>,
    request_permission_fn: Arc<dyn Fn(PermissionKind) + Send + Sync>,
    heal_cursor_fn: Arc<dyn Fn() + Send + Sync>,
    clipboard: Arc<ClipboardManager>,
    audio: Arc<AudioManager>,
    link_log: crate::link_diagnostics::LinkLog,
    overlay_log: crate::overlay_diagnostics::OverlayLog,
    input_gauges: crate::input_gauges::InputGauges,
    return_log: crate::cursor_return_diagnostics::ReturnLog,
    state: Mutex<EngineState>,
    hot: Mutex<HotState>,
    /// One owner's change to who may join or stay at a time (joining on or off, a removal, a
    /// new code or password): the state, the network and the disk then change in one order.
    /// Lock order: before `state`, and never taken under `state` or `hot`. The disk and the
    /// network are called under it, never under `state`.
    access_change: Mutex<()>,
    inject_tx: flume::Sender<InjectJob>,
    pending_release: Mutex<Option<flume::r#async::SendFut<'static, InjectJob>>>,
    inject_latency: Arc<Mutex<RingRecorder>>,
    persister: Arc<ConfigPersister>,
    events_tx: broadcast::Sender<EngineEvent>,
    deferred_releases: Mutex<HashSet<ReleaseEvent>>,
    /// Shortcut translation for keys that arrive from other computers. Lock order: before `hot`.
    shortcuts: shortcuts::ShortcutLayer,
    focus_cue: focus_cue::FocusCue,
    /// Pointer speed, scroll speed and direction for input from other computers.
    feel: feel::FeelLayer,
    input_activity: AtomicBool,
    capture_active: AtomicBool,
    needs_restart: AtomicBool,
    accessibility_granted: AtomicBool,
    last_inject_denied_warn_ms: AtomicU64,
    shutdown_done: AtomicBool,
    /// Motion packets the inject thread held for replay and the longest hold in microseconds,
    /// drained once a second into the link log.
    motion_held: AtomicU64,
    motion_hold_max_us: AtomicU64,
    /// Links that keep having latency bursts, refreshed once a second for the snapshot.
    link_hints: Mutex<HashMap<HostId, crate::types::LinkHint>>,
    /// What this computer really runs; `local_host.os` is what it says on the wire.
    local_platform: Platform,
    /// Peers that announced a platform the wire cannot name (`seam_core::platform_beacon`), and
    /// those remembered from `config.json`. A leaf lock: nothing else is taken under it.
    peer_platforms: Mutex<HashMap<HostId, Platform>>,
    /// A beacon changed `peer_platforms` and `config.json` does not know yet.
    peer_platforms_dirty: AtomicBool,
    /// Links disturbed by an AWDL session now or within the last five minutes. Shown instead
    /// of the plain hint while `Options::connection_tips` is on.
    awdl_hints: Mutex<HashMap<HostId, crate::types::LinkHint>>,
}

impl SharedEngine {
    /// The capture hook must never wait for the injector, even when its queue is full.
    fn release_remote_holds(&self) {
        use std::future::Future;
        use std::pin::Pin;
        use std::task::{Context, Waker};

        // The first poll registers the send in flume's FIFO now, before a reconnect
        // or a fresh press can pass it. The receiver takes the item itself. Keep
        // the future alive until then, with at most one sender waiting for space.
        let mut slot = self.pending_release.lock().expect("pending release");
        let mut cx = Context::from_waker(Waker::noop());
        if slot.as_mut().is_some_and(|send| Pin::new(send).poll(&mut cx).is_pending()) {
            return;
        }
        let mut send = self.inject_tx.clone().into_send_async(InjectJob::ReleaseHeld);
        *slot = Pin::new(&mut send).poll(&mut cx).is_pending().then_some(send);
    }

    /// A peer announced what it really runs. Called on the inject thread: one small lock, and
    /// the saving is left to the link tick.
    fn note_peer_platform(&self, peer: HostId, platform: Platform) {
        let changed = self
            .peer_platforms
            .lock()
            .map(|mut known| known.insert(peer, platform) != Some(platform))
            .unwrap_or(false);
        if changed {
            self.peer_platforms_dirty.store(true, Ordering::Release);
            let _ = self.events_tx.send(EngineEvent::SnapshotChanged);
        }
    }

    #[inline]
    fn monotonic_ms(&self) -> u64 {
        #[cfg(test)]
        if let Some(clock) = &self.start_opts.stepped {
            return clock.load(Ordering::Relaxed);
        }
        self.started_at
            .elapsed()
            .as_millis()
            .max(1)
            .min(u128::from(u64::MAX)) as u64
    }
}

/// Core Seam daemon engine owning the control runtime, dedicated high-priority network I/O
/// runtime, dedicated high-priority inject thread, platform capture/inject, layout replication,
/// and v0.2 single-cursor focus state machine.
pub struct Engine {
    runtime: Option<Runtime>,
    net_io: NetIoRuntime,
    shared: Arc<SharedEngine>,
    inject_thread: Mutex<Option<JoinHandle<()>>>,
    cmd_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    config_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    perm_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    #[cfg(test)]
    stepped_jobs: Option<flume::Receiver<InjectJob>>,
}

impl Engine {
    /// Start the Seam engine using the OS platform backend (`seam_platform::backend()`) and
    /// config stored in `config_dir` (typically [`crate::default_config_dir`]).
    pub fn start(config_dir: PathBuf) -> Result<Self> {
        let start_opts = EngineStartOptions {
            password_vault: PasswordVaultKind::Os,
            ..EngineStartOptions::default()
        };
        let crossings = Recorder::start(config_dir.clone());
        let fix = if cfg!(target_os = "macos") {
            return_fix::ReturnFix::native()
        } else {
            return_fix::ReturnFix::default()
        };
        Self::start_inner(config_dir, PlatformBackend::native(), start_opts, crossings, fix)
    }

    /// Start the Seam engine with an injected [`PlatformBackend`] and [`EngineStartOptions`].
    pub fn start_with_backend(
        config_dir: PathBuf,
        backend: PlatformBackend,
        start_opts: EngineStartOptions,
    ) -> Result<Self> {
        Self::start_inner(config_dir, backend, start_opts, Recorder::default(), return_fix::ReturnFix::default())
    }

    fn start_inner(
        config_dir: PathBuf,
        backend: PlatformBackend,
        start_opts: EngineStartOptions,
        mut crossings: Recorder,
        return_fix: return_fix::ReturnFix,
    ) -> Result<Self> {
        let runtime = RuntimeBuilder::new_multi_thread()
            .worker_threads(2)
            .thread_name("seam-engine")
            .enable_all()
            .build()
            .context("failed to build Seam control tokio runtime")?;

        let net_io = NetIoRuntime::start()?;

        let mut config = Config::load_or_create(
            &config_dir,
            start_opts.host_id,
            start_opts.host_name.clone(),
        )?;
        let identity = NodeIdentity::load_or_create(&config_dir)
            .map_err(|e| anyhow!("failed to load or create install identity: {e}"))?;

        // Migrate legacy v0.1 / v0.2-alpha owner-less Spaces by clearing Space config and
        // recording a one-time `SpaceReset` notice for the UI.
        migrate_legacy_space(&mut config);

        let displays: Arc<dyn Displays> = Arc::from(backend.displays);
        let inject: Arc<dyn Inject> = Arc::from(backend.inject);
        let mut capture_box = backend.capture;

        let local_displays = displays.list();
        let local_host = HostInfo {
            id: config.host_id,
            name: config.host_name.clone(),
            os: backend.os,
            displays: local_displays.clone(),
        };

        let local_platform = backend.platform;
        let remembered_platforms: HashMap<HostId, Platform> = config
            .known_peers
            .iter()
            .filter_map(|kp| kp.platform.map(|platform| (kp.id, platform)))
            .collect();

        // Initialize persisted known peers (all start offline until they connect).
        let mut peers: HashMap<HostId, PeerRecord> = HashMap::new();
        for kp in &config.known_peers {
            if kp.id == local_host.id {
                continue;
            }
            peers.insert(
                kp.id,
                PeerRecord {
                    slow_channel: Default::default(),
                    sleep_disconnect: None,
                    host: HostInfo {
                        id: kp.id,
                        name: kp.name.clone(),
                        os: kp.os,
                        displays: kp.displays.clone(),
                    },
                    online: false,
                    sender: None,
                    address: None,
                    compat: None,
                },
            );
        }

        // Initialize layout from persisted config (auto-migrating v0.2 layouts to v0.3 per-display
        // placements + default-locked `host_locks`) or fresh local auto-layout (version 0 until
        // first peer sync or explicit `set_layout`).
        let mut known_hosts_for_migration = vec![local_host.clone()];
        known_hosts_for_migration.extend(peers.values().map(|p| p.host.clone()));
        profiles::load(&mut config, &known_hosts_for_migration);
        let mut layout = match config.layout.clone() {
            Some(saved) => {
                let mut migrated = migrate_v2_layout(&saved, &known_hosts_for_migration);
                if validate_layout(&migrated).is_valid() {
                    if !host_relative_arrangement_matches(&migrated, &local_host) {
                        sync_host_displays(&mut migrated, &local_host);
                    }
                    migrated
                } else {
                    let mut l = auto_layout(std::slice::from_ref(&local_host), local_host.id);
                    l.version = 0;
                    l
                }
            }
            None => {
                let mut l = auto_layout(std::slice::from_ref(&local_host), local_host.id);
                l.version = 0;
                l
            }
        };
        if layout.placements.is_empty() && !local_host.displays.is_empty() {
            sync_host_displays(&mut layout, &local_host);
        }
        if layout.is_host_locked(local_host.id) != config.local_lock_arrangement {
            layout.set_host_locked(local_host.id, config.local_lock_arrangement);
        }

        let space_options = config.space_options.unwrap_or_else(|| {
            SpaceOptions::new(
                0,
                local_host.id,
                config.options.combine_devices,
                config.options.modifier_layout,
            )
        });
        config.options.combine_devices = space_options.combine_devices;
        config.options.modifier_layout = space_options.modifier_layout;
        config.layout = Some(layout.clone());
        config.space_options = Some(space_options);
        let _ = config.save(&config_dir);

        let mut session = FocusSession::new(local_host.id, backend.os);
        session.set_options(
            config.options.combine_devices,
            config.options.modifier_layout,
            f64::from(config.options.corner_deadzone),
        );
        let (init_disp, init_x, init_y) = inject.cursor_pos();
        session.set_last_local_cursor(init_disp, init_x, init_y);
        jump_stay::configure(&mut session, &start_opts, &config.options);
        session.set_old_focus_rules(start_opts.has_old_focus_rules());
        let peer_displays: HashMap<HostId, Vec<DisplayInfo>> =
            peers.iter().map(|(id, peer)| (*id, peer.host.displays.clone())).collect();

        let full_layout = layout.clone();
        let full_layout_for_order = layout.clone();
        let mut effective_layout = layout.clone();
        effective_layout.placements.retain(|p| p.host == local_host.id);
        let (events_tx, _) = broadcast::channel(128);
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let (inject_tx, inject_rx) = flume::bounded::<InjectJob>(INJECT_QUEUE_CAP);
        let inject_latency = Arc::new(Mutex::new(RingRecorder::default()));

        let shared_slot: Arc<OnceLock<Arc<SharedEngine>>> = Arc::new(OnceLock::new());
        let initial_perms = (backend.permissions)();

        let environment_tx = cmd_tx.clone();
        let environment: seam_platform::EnvironmentSink = Arc::new(move |reason, blocked| {
            let (tx, rx) = flume::bounded(1);
            let wait = blocked && reason == InputBlock::System;
            if environment_tx.send(EngineCmd::InputBlock(reason, blocked, wait.then_some(tx))).is_ok() && wait {
                let _ = rx.recv_timeout(Duration::from_millis(120));
            }
        });
        capture_box.watch_environment(environment.clone());
        let mut capture_active = true;
        let mut needs_restart = false;
        if let Err(err) = capture_box.start(make_capture_sink(Arc::clone(&shared_slot))) {
            capture_active = false;
            capture_box.stop();
            (backend.heal_cursor)();
            let perms = (backend.permissions)();
            if perms.can_operate() {
                needs_restart = true;
                tracing::warn!(
                    error = %err,
                    accessibility = perms.accessibility,
                    input_monitoring = perms.input_monitoring,
                    "input capture failed to start despite OS permissions appearing granted; restart required"
                );
            } else {
                tracing::warn!(
                    error = %err,
                    accessibility = perms.accessibility,
                    input_monitoring = perms.input_monitoring,
                    "input capture disabled until required OS permissions are granted"
                );
            }
        }
        let _ = session.set_capture_active(capture_active, |_| false);
        if !initial_perms.accessibility || config.space.is_some() { session.detach_input(); }

        let capture = Arc::new(RwLock::new(capture_box));

        let initial_space = config.space.clone();
        let local_id = local_host.id;
        backend.audio.initialize(&config_dir);
        let persister = Arc::new(ConfigPersister::new(config_dir));
        let clipboard = ClipboardManager::new(
            local_id,
            backend.clipboard,
            backend.clipboard_downloads_dir,
            config.options.clipboard_sync,
            config.options.clipboard_max_file_mb,
            events_tx.clone(),
        );
        clipboard.set_history(config.options.clipboard_history);
        clipboard.file_drags().set_backend(backend.drag);
        clipboard.set_file_drag(config.options.file_drag);
        let audio = AudioManager::with_diagnostics(
            local_id,
            backend.audio,
            config.options.audio_send_enabled,
            events_tx.clone(),
            persister.config_dir.clone(),
        );
        let shortcut_translation = config.options.shortcut_translation;
        let focus_cue = config.options.focus_cue;
        let feel = feel::FeelLayer::new(config.options.feel, inject.as_ref());
        let link_log = crate::link_diagnostics::LinkLog::new(persister.config_dir.clone());
        let overlay_log =
            crate::overlay_diagnostics::OverlayLog::new(persister.config_dir.clone());
        let password_vault =
            PasswordVault::new(start_opts.password_vault, persister.config_dir.clone());

        let started_at = Instant::now();
        crossings.clock_origin = Some(started_at);
        let shared = Arc::new(SharedEngine {
            started_at,
            start_opts,
            identity,
            join_cancel: tokio::sync::Notify::new(),
            password_vault,
            displays: Arc::clone(&displays),
            inject,
            capture,
            grab_effect: Mutex::new(()),
            #[cfg(test)]
            test_releases: AtomicU64::new(0),
            pointer_overlay_armed: Mutex::new(false),
            permissions_fn: backend.permissions,
            request_permissions_fn: backend.request_permissions,
            request_permission_fn: backend.request_permission,
            heal_cursor_fn: backend.heal_cursor,
            clipboard,
            audio,
            link_log,
            overlay_log,
            input_gauges: crate::input_gauges::InputGauges::new(persister.config_dir.clone()),
            return_log: crate::cursor_return_diagnostics::ReturnLog::new(persister.config_dir.clone()),
            state: Mutex::new(EngineState {
                config,
                config_gen: 0,
                local_host,
                peers,
                layout,
                arrangement_notice: None,
                audio_redirected_by: None,
                joins_opened_at: None,
                joins_auto_closed: None,
                network_error: None,
                pending_profile: None,
                space_options,
                net: None,
                net_task: None,
                manual_addrs: Vec::new(),
            }),
            hot: Mutex::new(HotState {
                return_fix,
                crossings,
                session,
                local_displays,
                full_layout,
                input: InputStatus::new(local_id, initial_perms.accessibility),
                effective_layout,
                peer_routes: HashMap::new(),
                deferred_focus: None,
                last_active_host: local_id,
                shutting_down: false,
                jump_order: seam_core::hotkeys::jump_order(&full_layout_for_order),
                peer_displays,
                stay_told: seam_core::Stay::Off,
                stay_shown: None,
                history_peers: HashSet::new(),
            }),
            access_change: Mutex::new(()),
            inject_tx,
            pending_release: Mutex::new(None),
            inject_latency,
            persister: Arc::clone(&persister),
            events_tx,
            deferred_releases: Mutex::default(),
            shortcuts: shortcuts::ShortcutLayer::new(shortcut_translation),
            focus_cue: focus_cue::FocusCue::new(),
            feel,
            input_activity: AtomicBool::new(false),
            capture_active: AtomicBool::new(capture_active),
            needs_restart: AtomicBool::new(needs_restart),
            accessibility_granted: AtomicBool::new(initial_perms.accessibility),
            last_inject_denied_warn_ms: AtomicU64::new(0),
            shutdown_done: AtomicBool::new(false),
            motion_held: AtomicU64::new(0),
            motion_hold_max_us: AtomicU64::new(0),
            link_hints: Mutex::new(HashMap::new()),
            local_platform,
            peer_platforms: Mutex::new(remembered_platforms),
            peer_platforms_dirty: AtomicBool::new(false),
            awdl_hints: Mutex::new(HashMap::new()),
        });
        let _ = shared_slot.set(Arc::clone(&shared));
        profiles::initialize(&shared);
        focus_cue::set_enabled(&shared, focus_cue);
        shared.clipboard.start_watching();

        // Spawn dedicated high-priority OS thread for all OS input injection and receiver state.
        let stepped = shared.start_opts.is_stepped();
        #[cfg(test)]
        let stepped_jobs = stepped.then(|| inject_rx.clone());
        let inject_shared = Arc::clone(&shared);
        let inject_thread = (!stepped)
            .then(|| {
                std::thread::Builder::new().name("seam-inject".into()).spawn(move || {
                    set_current_thread_high_priority();
                    inject_thread_loop(inject_shared, inject_rx);
                })
            })
            .transpose()
            .context("failed to spawn seam-inject thread")?;

        // Register display-change watcher (non-blocking signal into control runtime).
        let watch_tx = cmd_tx;
        displays.watch_with_environment(Box::new(move || {
            let _ = watch_tx.send(EngineCmd::DisplaysChanged);
        }), environment);

        // Spawn coordinator task for display-change commands.
        let cmd_shared = Arc::clone(&shared);
        let cmd_task = (!shared.start_opts.is_stepped()).then(|| runtime.spawn(async move {
            while let Some(cmd) = cmd_rx.recv().await {
                match cmd {
                    EngineCmd::InputBlock(reason, blocked, ack) => {
                        availability::set_block(&cmd_shared, reason, blocked);
                        if let Some(tx) = ack { let _ = tx.send(()); }
                    }
                    EngineCmd::DisplaysChanged => {
                        handle_displays_changed(&cmd_shared);
                    }
                }
            }
        }));

        // Spawn background debounced config writer task (~200 ms trailing debounce via spawn_blocking).
        let config_task = runtime.spawn(config_writer_loop(persister));

        // Spawn background permission auto-recovery & cursor safety-net task.
        let perm_task = (!stepped).then(|| {
            runtime.spawn(permission_and_safety_loop(
                Arc::clone(&shared),
                Arc::clone(&shared_slot),
                (initial_perms.accessibility, initial_perms.input_monitoring),
            ))
        });

        let engine = Self {
            runtime: Some(runtime),
            net_io,
            shared,
            inject_thread: Mutex::new(inject_thread),
            cmd_task: Mutex::new(cmd_task),
            config_task: Mutex::new(Some(config_task)),
            perm_task: Mutex::new(perm_task),
            #[cfg(test)]
            stepped_jobs,
        };

        // If a v0.2 Space was previously configured in `config.json`, bring up networking.
        if let Some(space) = initial_space {
            match membership_from_config(&space, &engine.shared.identity) {
                Ok(membership) => {
                    if let Err(err) = engine.start_networking(membership) {
                        tracing::error!(error = %err, "failed to restore saved Space networking");
                        let message = format!("Failed to start network: {err:#}");
                        engine.shared.state.lock().expect("state lock").network_error =
                            Some(message.clone());
                        let _ = engine.shared.events_tx.send(EngineEvent::Error(message));
                    }
                }
                Err(err) => {
                    tracing::warn!(error = %err, "saved Space in config.json could not be restored");
                }
            }
        }

        Ok(engine)
    }

    /// Return this install's long-term X25519 + Ed25519 cryptographic identity.
    pub fn identity(&self) -> &NodeIdentity {
        &self.shared.identity
    }

    /// Create a new Space with an optional join password (`None` or empty string = no password),
    /// generate a 10-character Crockford Base32 join code (`XXXXX-XXXXX`), sign the initial
    /// `SpaceState` as owner, start networking as focus host (epoch 1), persist to config, and
    /// return the join code.
    pub fn create_space(&self, name: &str, password: Option<String>) -> Result<String> {
        let local_host = {
            let state = self.shared.state.lock().expect("state lock");
            state.local_host.clone()
        };
        let space_name = {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                local_host.name.clone()
            } else {
                trimmed.to_string()
            }
        };

        let (code, space_cfg, membership) = create_owner_space(
            &local_host,
            space_name,
            password.as_deref(),
            &self.shared.identity,
        );
        let space_id = membership.space_state.space_id;
        self.enter_space(space_cfg, membership, true, None)?;
        self.remember_space_password(space_id, password.as_deref());
        Ok(code)
    }

    /// Join an existing Space using its join code and optional password (`None` or empty = no
    /// password). Discovers peers over mDNS, completes Noise `XXpsk3` + owner admission, and
    /// returns typed [`JoinError`] codes (`"wrongCredentials"`, `"ownerOffline"`, `"joinsClosed"`)
    /// on failure.
    pub fn join_space(&self, code: &str, password: Option<String>) -> Result<(), JoinError> {
        self.join_space_at(code, password, &[])
    }

    /// Join an existing Space using explicit seed socket address(es) (for loopback tests, CLI
    /// `--connect`, or cross-subnet joins) plus optional mDNS discovery if enabled.
    pub fn join_space_at(
        &self,
        code: &str,
        password: Option<String>,
        seed_addrs: &[SocketAddr],
    ) -> Result<(), JoinError> {
        self.join_space_inner(code, password, seed_addrs, None)
    }

    /// Join with the mDNS browse replaced by `candidates`: each entry is one computer that
    /// advertises the typed join code, with its addresses. For loopback tests, which cannot use
    /// real mDNS. The browse stays open until the join returns, as a real one does.
    #[doc(hidden)]
    pub fn join_space_with_discovered(
        &self,
        code: &str,
        password: Option<String>,
        candidates: Vec<Vec<SocketAddr>>,
    ) -> Result<(), JoinError> {
        let (tx, rx) = tokio::sync::mpsc::channel(candidates.len().max(1));
        for addrs in candidates {
            let _ = tx.try_send(seam_net::DiscoveredPeer {
                host_id: uuid::Uuid::new_v4(),
                name: "Candidate".to_string(),
                os: None,
                version: seam_proto::PROTOCOL_VERSION,
                is_owner: true,
                addrs,
            });
        }
        let res = self.join_space_inner(code, password, &[], Some(rx));
        drop(tx);
        res
    }

    /// Stop a join that is still looking for the Space or waiting for its answer. That call then
    /// returns [`JoinError::Cancelled`]. Does nothing when no join is running.
    pub fn cancel_join(&self) {
        self.shared.join_cancel.notify_waiters();
    }

    fn join_space_inner(
        &self,
        code: &str,
        password: Option<String>,
        seed_addrs: &[SocketAddr],
        injected: Option<tokio::sync::mpsc::Receiver<seam_net::DiscoveredPeer>>,
    ) -> Result<(), JoinError> {
        // Registered before the key derivation, so a cancel during it is not lost.
        let cancelled = self.shared.join_cancel.notified();

        let pw = normalize_password(password.as_deref());
        // The code has the wrong shape, so no Space can have it.
        let secret = SpaceSecret::from_code_and_password(code, pw)
            .map_err(|_| {
                if seed_addrs.is_empty() {
                    JoinError::SpaceNotFound
                } else {
                    JoinError::WrongCredentials
                }
            })?;

        let local_host = {
            let state = self.shared.state.lock().expect("state lock");
            state.local_host.clone()
        };

        let identity = &self.shared.identity;
        let enable_mdns = self.shared.start_opts.enable_mdns;
        let accepted = self.net_io.handle().block_on(async {
            tokio::pin!(cancelled);
            let join = async {
                match injected {
                    Some(rx) => {
                        join_space_with_candidates(
                            local_host,
                            identity,
                            secret.psk(),
                            seed_addrs,
                            Some(rx),
                            DEFAULT_JOIN_DISCOVERY_TIMEOUT,
                        )
                        .await
                    }
                    None => {
                        join_space_discover_and_dial(
                            local_host,
                            identity,
                            &secret,
                            seed_addrs,
                            enable_mdns,
                            DEFAULT_JOIN_DISCOVERY_TIMEOUT,
                        )
                        .await
                    }
                }
            };
            tokio::select! {
                res = join => res,
                () = &mut cancelled => Err(JoinError::Cancelled),
            }
        })?;

        let (space_cfg, membership) =
            build_joined_space(&secret, &accepted, &self.shared.identity);
        let owner_addr = accepted.owner_addr;

        self.enter_space(space_cfg, membership, false, Some(owner_addr))
            .map_err(|e| JoinError::Other(e.to_string()))?;
        // This computer joined someone else's Space: it keeps no password to show.
        self.shared.password_vault.clear();
        Ok(())
    }

    /// Owner-only: enable or disable admitting new computers to this Space. Existing members
    /// keep connecting normally when `allow == false`.
    ///
    /// Joining that is turned on turns itself off again when a computer joins, or after
    /// [`EngineStartOptions::joins_open_for`]. Turning it on also clears the denylist of
    /// removed computers: a removal makes a new join code, so a removed computer can only come
    /// back if the owner gives it that code. While no new code could be made
    /// ([`crate::types::CodeAdvice::Required`]) joining cannot be turned on.
    pub fn set_allow_joins(&self, allow: bool) -> Result<()> {
        set_allow_joins(&self.shared, allow, None)
    }

    /// Owner-only: remove `host_id` from the Space. Closes joining, makes a new join code (the
    /// removed computer knows the old one), records the removed member's
    /// static key on the owner-side denylist, signs and broadcasts the updated `SpaceState`,
    /// evicts the removed member (sending it the signed removal notice before closing TCP), and
    /// rejects its static key everywhere.
    pub fn remove_member(&self, host_id: HostId) -> Result<()> {
        // The removed computer knows the join code and the password. A new code, made in the
        // same step, is what keeps it out (SEAM-08-25); it needs the password, which only the
        // OS store has. Read before the state lock: the store may be slow.
        let stored_password = self.space_password().ok().flatten();
        let _access = self.shared.access_change.lock().unwrap_or_else(|e| e.into_inner());
        let (cfg_gen, cfg_snap, net, new_state, new_join, removed_static_pub, updated_layout, updated_options, effects) = {
            let mut state = self.shared.state.lock().expect("state lock");
            let space = state
                .config
                .space
                .as_mut()
                .ok_or_else(|| anyhow!("Not in a Space"))?;
            let removed_static_pub = space
                .space_state
                .as_ref()
                .and_then(|st| st.members.iter().find(|m| m.host_id == host_id))
                .map(|m| m.static_pub);
            let mut next_state = apply_remove_member(space, host_id, &self.shared.identity)?;
            let mut new_join = None;
            if !space.has_password || stored_password.is_some() {
                let (_code, join_psk, code_tag_hex, state_with_new_code) = apply_regenerate_code(
                    space,
                    stored_password.as_ref().map(|p| p.as_str()),
                    &self.shared.identity,
                )?;
                next_state = state_with_new_code;
                new_join = Some((join_psk, code_tag_hex));
            }
            // Without the password no new code can be made here. Joining then stays closed
            // until the owner makes one: the old code must not open the Space again.
            state.config.new_code_required = new_join.is_none();
            state.joins_opened_at = None;
            state.joins_auto_closed = None;
            if let Some(key) = removed_static_pub {
                let hex = encode_static_pub_hex(&key);
                if !state.config.revoked_static_pubs.contains(&hex) {
                    state.config.revoked_static_pubs.push(hex);
                }
            }
            state.config.joins_closed_by_removal = true;

            let before = state.topology();
            state.peers.remove(&host_id);
            state.prune_profiles(&next_state.members.iter().map(|m| m.host_id).collect());
            state.config.known_peers.retain(|kp| kp.id != host_id);
            let removed_lock = state.layout.host_locks.remove(&host_id).is_some();
            let updated_layout = if removed_lock || before != state.topology() {
                profiles::reconcile(&self.shared, &mut state, Some(host_id));
                Some(state.layout.clone())
            } else {
                None
            };

            let updated_options = if state.space_options.audio_output_host == Some(host_id) {
                state.space_options.audio_output_host = None;
                state.space_options.version =
                    next_wire_counter(state.space_options.version, MAX_WIRE_VERSION);
                state.space_options.updated_by = state.local_host.id;
                state.config.space_options = Some(state.space_options);
                self.shared.audio.set_output_host(None);
                Some(state.space_options)
            } else {
                None
            };
            let effects = {
                let mut hot = self.shared.hot.lock().expect("hot lock");
                hot.peer_routes.remove(&host_id);
                if hot.deferred_focus.is_some_and(|f| f.host == host_id) {
                    hot.deferred_focus = None;
                }
                hot.set_space(&state);
                let prev_focus = hot.session.focus();
                let prev_grabbed = hot.session.is_grabbed();
                let actions = hot.lost_route(host_id, false);
                if actions.is_empty() {
                    None
                } else {
                    Some(resolve_focus_actions_traced(
                        &mut hot,
                        "member_removed",
                        prev_focus,
                        prev_grabbed,
                        "owner removed member",
                        actions,
                    ))
                }
            };

            let net = state.net.clone();
            let save_snap = state.next_config_snapshot();
            (
                save_snap.0,
                save_snap.1,
                net,
                next_state,
                new_join,
                removed_static_pub,
                updated_layout,
                updated_options,
                effects,
            )
        };
        if let Some(effects) = effects {
            effects.execute(&self.shared);
        }
        self.shared.audio.on_peer_disconnected(host_id);
        self.shared.clipboard.on_peer_disconnected(host_id);
        // A removal takes effect on the network at once, whatever happens to the disk.
        if let Some(net) = net {
            if let Some(key) = removed_static_pub {
                net.revoke_static_pub(key);
            }
            if let Some((join_psk, code_tag_hex)) = new_join {
                net.update_join_credentials(join_psk, code_tag_hex, new_state.clone());
            }
            net.update_space_state(new_state);
            if let Some(options) = updated_options {
                net.broadcast(&Message::SpaceOptions(options));
            }
            if let Some(layout) = updated_layout {
                net.broadcast(&Message::Layout(layout));
            }
        }
        let saved = self.shared.persister.save_now(cfg_gen, cfg_snap);
        let _ = self.shared.events_tx.send(EngineEvent::SnapshotChanged);
        saved
    }

    /// Owner-only: explicitly clear a previously removed computer's static public key from the
    /// owner-side join denylist so it may join again when joining is open.
    pub fn allow_removed_static_key(&self, static_pub_hex: &str) -> Result<()> {
        let key = decode_static_pub_hex(static_pub_hex)
            .ok_or_else(|| anyhow!("invalid static public key hex"))?;
        let canonical = encode_static_pub_hex(&key);
        let _access = self.shared.access_change.lock().unwrap_or_else(|e| e.into_inner());
        let (cfg_gen, cfg_snap, net) = {
            let mut state = self.shared.state.lock().expect("state lock");
            let is_owner = state
                .config
                .space
                .as_ref()
                .and_then(|s| s.space_state.as_ref())
                .is_some_and(|st| st.owner_signing_pub == *self.shared.identity.signing_public());
            if !is_owner {
                return Err(anyhow!("only the Space owner can re-admit removed computers"));
            }
            state
                .config
                .revoked_static_pubs
                .retain(|k| !k.eq_ignore_ascii_case(&canonical));
            let net = state.net.clone();
            let save_snap = state.next_config_snapshot();
            (save_snap.0, save_snap.1, net)
        };
        self.shared.persister.save_now(cfg_gen, cfg_snap)?;
        if let Some(net) = net {
            net.allow_revoked_static_pub(key);
        }
        let _ = self.shared.events_tx.send(EngineEvent::SnapshotChanged);
        Ok(())
    }

    /// Owner-only: set, change, or remove (`None` / empty) the Space join password.
    /// Existing members keep working via their static keys & `member_psk`; new joiners must use
    /// the new password.
    pub fn change_password(&self, password: Option<String>) -> Result<()> {
        let _access = self.shared.access_change.lock().unwrap_or_else(|e| e.into_inner());
        let (cfg_gen, cfg_snap, net, new_join_psk, code_tag_hex, new_state) = {
            let mut state = self.shared.state.lock().expect("state lock");
            let space = state
                .config
                .space
                .as_mut()
                .ok_or_else(|| anyhow!("Not in a Space"))?;
            let (join_psk, code_tag_hex, next_state) =
                apply_change_password(space, password.as_deref(), &self.shared.identity)?;
            let net = state.net.clone();
            let save_snap = state.next_config_snapshot();
            (
                save_snap.0,
                save_snap.1,
                net,
                join_psk,
                code_tag_hex,
                next_state,
            )
        };
        self.shared.persister.save_now(cfg_gen, cfg_snap)?;
        // Outside the state lock: the OS store may be slow.
        self.remember_space_password(new_state.space_id, password.as_deref());
        if let Some(net) = net {
            net.update_join_credentials(new_join_psk, code_tag_hex, new_state);
        }
        let _ = self.shared.events_tx.send(EngineEvent::SnapshotChanged);
        Ok(())
    }

    /// Owner-only: regenerate the 10-character join code (with optional password). Existing
    /// members keep membership by static key without needing the new code.
    pub fn regenerate_code(&self, password: Option<String>) -> Result<String> {
        let _access = self.shared.access_change.lock().unwrap_or_else(|e| e.into_inner());
        let (code, cfg_gen, cfg_snap, net, new_join_psk, code_tag_hex, new_state) = {
            let mut state = self.shared.state.lock().expect("state lock");
            let space = state
                .config
                .space
                .as_mut()
                .ok_or_else(|| anyhow!("Not in a Space"))?;
            let (code, join_psk, code_tag_hex, next_state) =
                apply_regenerate_code(space, password.as_deref(), &self.shared.identity)?;
            state.config.new_code_required = false;
            let net = state.net.clone();
            let save_snap = state.next_config_snapshot();
            (
                code,
                save_snap.0,
                save_snap.1,
                net,
                join_psk,
                code_tag_hex,
                next_state,
            )
        };
        self.shared.persister.save_now(cfg_gen, cfg_snap)?;
        // Outside the state lock: the OS store may be slow.
        self.remember_space_password(new_state.space_id, password.as_deref());
        if let Some(net) = net {
            net.update_join_credentials(new_join_psk, code_tag_hex, new_state);
        }
        let _ = self.shared.events_tx.send(EngineEvent::SnapshotChanged);
        Ok(code)
    }

    /// Owner-only: a new join code with the password the Space has now, in one step. Members
    /// stay connected: they are known by their keys, not by the code.
    ///
    /// Fails when the Space has a password that this computer does not store (set by 0.8.2 or
    /// older): the new join key cannot be derived without it. Setting the password again
    /// stores it.
    pub fn new_join_code(&self) -> Result<String> {
        let has_password = {
            let state = self.shared.state.lock().expect("state lock");
            state
                .config
                .space
                .as_ref()
                .ok_or_else(|| anyhow!("Not in a Space"))?
                .has_password
        };
        let password = self.space_password()?;
        if has_password && password.is_none() {
            return Err(anyhow!(
                "Set the space password again first (Password, Change). Then create a new code."
            ));
        }
        self.regenerate_code(password.map(|p| p.to_string()))
    }

    /// Owner-only: stop recommending a new join code for this Space.
    pub fn dismiss_code_advice(&self) {
        let save_snap = {
            let mut state = self.shared.state.lock().expect("state lock");
            if state.config.code_advice_dismissed {
                return;
            }
            state.config.code_advice_dismissed = true;
            state.next_config_snapshot()
        };
        self.shared.persister.schedule(save_snap.0, save_snap.1);
        let _ = self.shared.events_tx.send(EngineEvent::SnapshotChanged);
    }

    /// Keep the owner's new Space password for [`Engine::space_password`], or forget the old one
    /// when the Space has none now.
    fn remember_space_password(&self, space_id: uuid::Uuid, password: Option<&str>) {
        match normalize_password(password) {
            Some(password) => self.shared.password_vault.save(space_id, password),
            None => self.shared.password_vault.clear(),
        }
    }

    /// Owner-only: the current Space join password, for showing it to the owner.
    ///
    /// `Ok(None)` when the Space has no password, or when it was set before Seam kept it (0.8.2
    /// and older), on another computer, or the OS store no longer has it. A computer that is not
    /// the owner gets an error and never a password: only the owner's computer stores one.
    pub fn space_password(&self) -> Result<Option<zeroize::Zeroizing<String>>> {
        let (space_id, code, join_psk_hex) = {
            let state = self.shared.state.lock().expect("state lock");
            let space = state
                .config
                .space
                .as_ref()
                .ok_or_else(|| anyhow!("Not in a Space"))?;
            let space_state = space
                .space_state
                .as_ref()
                .ok_or_else(|| anyhow!("Not in a Space"))?;
            if space_state.owner_signing_pub != *self.shared.identity.signing_public() {
                return Err(anyhow!("Only the computer that created the space can see its password"));
            }
            if !space_state.has_password {
                return Ok(None);
            }
            (space_state.space_id, space.code.clone(), space.join_psk_hex.clone())
        };
        let Some(password) = self.shared.password_vault.load(space_id) else {
            return Ok(None);
        };
        // Show it only if it really is the password joiners need now. The derived key is cached
        // from when the password was set, so this is normally instant.
        let current = SpaceSecret::from_code_and_password(&code, Some(password.as_str()))
            .ok()
            .map(|secret| seam_net::encode_hex(secret.psk()));
        Ok((current.is_some() && current == join_psk_hex).then_some(password))
    }

    /// Dismiss any pending one-time Space notice (`"removed"` or `"spaceReset"`).
    pub fn dismiss_notice(&self) {
        let save_snap = {
            let mut state = self.shared.state.lock().expect("state lock");
            let had_notice = state.config.pending_notice.is_some();
            let had_audio_notice = state.audio_redirected_by.take().is_some();
            if !had_notice && !had_audio_notice {
                return;
            }
            state.config.pending_notice = None;
            had_notice.then(|| state.next_config_snapshot())
        };
        if let Some((cfg_gen, cfg_snap)) = save_snap {
            if let Err(err) = self.shared.persister.save_now(cfg_gen, cfg_snap) {
                tracing::warn!(error = %err, "failed to save config after dismiss_notice");
            }
        }
        let _ = self.shared.events_tx.send(EngineEvent::SnapshotChanged);
    }

    fn enter_space(
        &self,
        space_cfg: SpaceConfig,
        membership: SpaceMembership,
        is_creator: bool,
        initial_peer_addr: Option<SocketAddr>,
    ) -> Result<()> {
        self.stop_networking_and_release();

        let initial_options_version = u64::from(is_creator);
        let (cfg_gen, cfg_snap, effects) = {
            let mut state = self.shared.state.lock().expect("state lock");
            state.peers.clear();
            state.network_error = None;
            state.manual_addrs.clear();
            if let Some(addr) = initial_peer_addr {
                state.manual_addrs.push(addr);
            }
            let mut fresh_layout =
                auto_layout(std::slice::from_ref(&state.local_host), state.local_host.id);
            fresh_layout.version = 0;
            state.layout = fresh_layout.clone();
            let fresh_options = SpaceOptions::new(
                initial_options_version,
                state.local_host.id,
                state.config.options.combine_devices,
                state.config.options.modifier_layout,
            );
            state.space_options = fresh_options;
            state.config.space = Some(space_cfg);
            state.reset_profiles();
            state.arrangement_notice = Some(ArrangementNotice::Automatic);
            state.config.pending_notice = None;
            state.audio_redirected_by = None;
            state.config.revoked_static_pubs.clear();
            state.config.joins_closed_by_removal = false;
            state.config.new_code_required = false;
            state.config.code_advice_dismissed = false;
            state.joins_opened_at = None;
            state.joins_auto_closed = None;
            state.config.known_peers.clear();
            state.config.layout = Some(fresh_layout);
            state.config.space_options = Some(fresh_options);
            let save_snap = state.next_config_snapshot();

            let mut hot = self.shared.hot.lock().expect("hot lock");
            hot.peer_routes.clear();
            hot.input.reset_space();
            hot.deferred_focus = None;
            hot.set_space(&state);
            let prev_focus = hot.session.focus();
            let prev_grabbed = hot.session.is_grabbed();
            let mut actions = if is_creator {
                hot.session.enter_space_as_creator()
            } else {
                hot.session.enter_space_as_joiner()
            };
            if hot.input.blocked() { actions.extend(hot.session.detach_input()); }
            let effects = if actions.is_empty() {
                None
            } else {
                Some(resolve_focus_actions_traced(
                    &mut hot,
                    "space_enter",
                    prev_focus,
                    prev_grabbed,
                    if is_creator { "creator" } else { "joiner" },
                    actions,
                ))
            };
            (save_snap.0, save_snap.1, effects)
        };
        self.shared.persister.save_now(cfg_gen, cfg_snap)?;
        if let Some(effects) = effects {
            effects.execute(&self.shared);
        }

        if let Err(err) = self.start_networking(membership) {
            // Without a network the Space is useless. Do not keep it in the config, or the
            // app would show a Space whose computers are all offline.
            self.leave_space_with_notice(None);
            tracing::error!(error = %err, "could not start networking for a new Space");
            return Err(anyhow!(network_start_message(&err)));
        }
        let _ = self.shared.events_tx.send(EngineEvent::SnapshotChanged);
        Ok(())
    }

    /// Leave the active Space: return focus locally, release all held keys/buttons, stop
    /// networking, clear Space state from config, and notify subscribers.
    pub fn leave_space(&self) {
        self.leave_space_with_notice(None);
    }

    fn leave_space_with_notice(&self, notice: Option<EngineNotice>) {
        self.stop_networking_and_release();
        self.shared.password_vault.clear();

        let (cfg_gen, cfg_snap, effects) = {
            let mut state = self.shared.state.lock().expect("state lock");
            state.peers.clear();
            state.manual_addrs.clear();
            state.network_error = None;
            let mut fresh_layout =
                auto_layout(std::slice::from_ref(&state.local_host), state.local_host.id);
            fresh_layout.version = 0;
            state.layout = fresh_layout.clone();
            let fresh_options = SpaceOptions::new(
                0,
                state.local_host.id,
                state.config.options.combine_devices,
                state.config.options.modifier_layout,
            );
            state.space_options = fresh_options;
            state.config.space = None;
            state.reset_profiles();
            state.config.pending_notice = notice;
            state.audio_redirected_by = None;
            state.config.revoked_static_pubs.clear();
            state.config.joins_closed_by_removal = false;
            state.config.new_code_required = false;
            state.config.code_advice_dismissed = false;
            state.joins_opened_at = None;
            state.joins_auto_closed = None;
            state.config.known_peers.clear();
            state.config.layout = Some(fresh_layout);
            state.config.space_options = Some(fresh_options);
            let save_snap = state.next_config_snapshot();

            let mut hot = self.shared.hot.lock().expect("hot lock");
            hot.peer_routes.clear();
            hot.input.reset_space();
            hot.deferred_focus = None;
            hot.set_space(&state);
            let prev_focus = hot.session.focus();
            let prev_grabbed = hot.session.is_grabbed();
            let actions = hot.session.leave_space();
            let effects = if actions.is_empty() {
                None
            } else {
                Some(resolve_focus_actions_traced(
                    &mut hot,
                    "space_leave",
                    prev_focus,
                    prev_grabbed,
                    "leave_space",
                    actions,
                ))
            };
            (save_snap.0, save_snap.1, effects)
        };
        if let Some(effects) = effects {
            effects.execute(&self.shared);
        }
        if let Err(err) = self.shared.persister.save_now(cfg_gen, cfg_snap) {
            tracing::warn!(error = %err, "failed to save config after leave_space");
        }

        let _ = self.shared.events_tx.send(EngineEvent::SnapshotChanged);
    }

    /// Manually connect to a peer at `"host"` (defaults to port 24800) or `"host:port"`.
    /// Resolves `Ok(())` once connected and authenticated, or returns `Err` with a message.
    pub fn connect_manual(&self, addr: &str) -> Result<()> {
        let net = {
            let state = self.shared.state.lock().expect("state lock");
            state
                .net
                .as_ref()
                .cloned()
                .ok_or_else(|| anyhow!("Not in a Space; create or join a Space before connecting"))?
        };

        let resolved = self
            .net_io
            .handle()
            .block_on(resolve_manual_addrs(addr, DEFAULT_PORT))?;

        let mut last_err = None;
        for sock_addr in resolved {
            match self
                .net_io
                .handle()
                .block_on(net.connect_manual_wait(sock_addr))
            {
                Ok(_) => {
                    let mut state = self.shared.state.lock().expect("state lock");
                    if !state.manual_addrs.contains(&sock_addr) {
                        state.manual_addrs.push(sock_addr);
                    }
                    return Ok(());
                }
                Err(NetError::VersionMismatch { local, remote, host_id }) => {
                    let message = report_version_mismatch(&self.shared, local, remote, host_id);
                    return Err(anyhow!("versionMismatch: {message}"));
                }
                Err(err) => {
                    last_err = Some(err);
                }
            }
        }

        // Plain words for the window. The technical reason goes to the log only.
        if let Some(err) = &last_err {
            tracing::debug!(error = %err, "manual connect failed");
        }
        Err(anyhow!(match last_err {
            Some(NetError::WrongSpaceCode(_) | NetError::PeerRejected(_)) => {
                "That computer isn't in this space. Join this space from it first."
            }
            Some(NetError::RateLimited) => {
                "That computer is refusing connections for now. Wait a minute, then try again."
            }
            _ => "Can't reach address. Check it, and that Seam is running there.",
        }))
    }

    /// Return a consistent camelCase-serializable [`Snapshot`] of the engine state.
    ///
    /// `Snapshot::active_host` reflects the Space-wide focus host on every member.
    pub fn snapshot(&self) -> Snapshot {
        let (local, space, mut peers, layout, arrangement_notice, options, active_host, notice, joins_closed_by_removal, joins_auto_closed, code_advice, audio_redirected_by, network_error, (stay, jump_order)) = {
            let state = self.shared.state.lock().expect("state lock");
            // Only focus belongs to HotState. Release it before building the member list
            // and taking the per-peer telemetry locks so capture can keep forwarding.
            let hot = self.shared.hot.lock().expect("hot lock");
            #[cfg(feature = "input-bench")]
            let acquired = Instant::now();
            let active_host = hot.session.active_host();
            let input = Arc::clone(&hot.input.hosts);
            let jump_stay = jump_stay::snapshot(&hot);
            drop(hot);
            #[cfg(feature = "input-bench")]
            input_trace::snapshot_hold(acquired.elapsed());

            let online_ids = online_peer_ids(&state.peers);
            let link_hints = self
                .shared
                .link_hints
                .lock()
                .map(|hints| hints.clone())
                .unwrap_or_default();
            let awdl_hints = self.shared.awdl_hints.lock().map(|hints| hints.clone()).unwrap_or_default();
            let connection_tips = state.config.options.connection_tips;
            let platforms = self.shared.peer_platforms.lock().map(|p| p.clone()).unwrap_or_default();
            let platform_of = |id: HostId, os: Os| {
                if id == state.local_host.id {
                    self.shared.local_platform
                } else {
                    platforms.get(&id).copied().unwrap_or(Platform::from_wire(os))
                }
            };
            let mut local = LocalHostSnapshot::from(&state.local_host);
            local.os = self.shared.local_platform;
            local.lock_arrangement = state.config.local_lock_arrangement;
            let mut space = state
                .config
                .space
                .as_ref()
                .and_then(|sp| build_space_snapshot(sp, state.local_host.id, &online_ids));
            if let Some(space) = space.as_mut() {
                for member in &mut space.members {
                    // The signed list holds the wire value; a Linux member is `Windows` there.
                    member.os = platform_of(member.host_id, member.os.wire_os());
                }
            }
            let peers: Vec<PeerSnapshot> = state
                .peers
                .values()
                .map(|p| {
                    let link = p.sender.as_ref().map(PeerHandle::link_quality);
                    PeerSnapshot {
                        id: p.host.id,
                        name: p.host.name.clone(),
                        os: platform_of(p.host.id, p.host.os),
                        online: p.online,
                        input_status: p.sleep_disconnect.unwrap_or_else(|| input.status(p.host.id)),
                        latency_ms: p
                            .sender
                            .as_ref()
                            .and_then(PeerHandle::latency_ms)
                            .map(|ms| (ms * 10.0).round() / 10.0),
                        slow_channel: p.slow_channel.snapshot(link.as_ref()),
                        link,
                        link_hint: crate::awdl::shown_hint(
                            connection_tips,
                            awdl_hints.get(&p.host.id).copied(),
                            link_hints.get(&p.host.id).copied(),
                        )
                        .filter(|_| p.online),
                        address: p.address,
                        compat: p.compat,
                        displays: p.host.displays.clone(),
                        lock_arrangement: state.layout.is_host_locked(p.host.id),
                    }
                })
                .collect();
            let layout = state.layout.clone();
            let options = state.config.options.clone();
            let notice = state.config.pending_notice;
            let joins_closed_by_removal = state.config.joins_closed_by_removal
                && space.as_ref().is_some_and(|s| !s.allow_joins);
            let joins_auto_closed = state
                .joins_auto_closed
                .filter(|_| space.as_ref().is_some_and(|s| s.is_owner && !s.allow_joins));
            let code_advice = code_advice(&state.config);
            let audio_redirected_by = state.audio_redirected_by;
            let network_error = state.network_error.clone();
            (
                local,
                space,
                peers,
                layout,
                state.arrangement_notice,
                options,
                active_host,
                notice,
                joins_closed_by_removal,
                joins_auto_closed,
                code_advice,
                audio_redirected_by,
                network_error,
                jump_stay,
            )
        };

        peers.sort_by(|a, b| {
            b.online
                .cmp(&a.online)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.id.cmp(&b.id))
        });

        let live_perms = (self.shared.permissions_fn)();
        self.shared
            .accessibility_granted
            .store(live_perms.accessibility, Ordering::Release);
        let capture_active = self.shared.capture_active.load(Ordering::Acquire);
        let needs_restart = self.shared.needs_restart.load(Ordering::Acquire);
        let note = if self.shared.local_platform == Platform::Linux {
            // Linux has no permission prompts: the backend says what the session can do and how
            // to change it. Only a capture that should have started and did not is the engine's.
            if !capture_active && live_perms.input_monitoring {
                Some(
                    "Seam could not start reading this computer's mouse and keyboard. The other computers can still control this one. Restart Seam to try again."
                        .to_string(),
                )
            } else {
                live_perms.note
            }
        } else if needs_restart {
            Some(
                "Permissions appear granted, but Seam needs to restart before macOS activates input capture."
                    .to_string(),
            )
        } else if !capture_active && live_perms.accessibility && !live_perms.input_monitoring {
            Some(
                "Input Monitoring is required to share this computer's mouse and keyboard. Receiving input from other computers still works."
                    .to_string(),
            )
        } else if !capture_active && !live_perms.accessibility {
            Some(
                "Accessibility permission is required to receive input, and both Accessibility and Input Monitoring are required to share input."
                    .to_string(),
            )
        } else {
            live_perms.note
        };
        let permissions = PermissionsSnapshot {
            accessibility: live_perms.accessibility,
            input_monitoring: live_perms.input_monitoring,
            elevated: live_perms.elevated,
            note,
            capture_active,
            needs_restart,
        };

        Snapshot {
            local,
            space,
            peers,
            layout,
            arrangement_notice,
            active_host,
            permissions,
            options,
            transfers: self.shared.clipboard.transfers_snapshot(),
            notice,
            audio: self.shared.audio.snapshot(),
            hints: seam_net::detect_network_hints(),
            joins_closed_by_removal,
            joins_auto_closed,
            code_advice,
            audio_redirected_by,
            network_error,
            stay,
            jump_order,
        }
    }

    /// Return live latency, Motion inter-arrival jitter, gap counters (`>8ms` / `>16ms`), and OS
    /// injection timing diagnostics.
    pub fn diagnostics(&self) -> EngineDiagnostics {
        let inject_latency = self
            .shared
            .inject_latency
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .summary();
        let peers = {
            let state = self.shared.state.lock().expect("state lock");
            state
                .net
                .as_deref()
                .map(NetNode::all_peer_diagnostics)
                .unwrap_or_default()
        };
        EngineDiagnostics {
            inject_latency,
            peers,
        }
    }

    /// Run an active encrypted UDP latency & jitter benchmark against connected `peer_id`.
    pub fn bench_peer(
        &self,
        peer_id: HostId,
        duration: Duration,
        interval: Duration,
    ) -> Result<BenchReport> {
        let net = {
            let state = self.shared.state.lock().expect("state lock");
            state
                .net
                .as_ref()
                .cloned()
                .ok_or_else(|| anyhow!("not currently in a Space"))?
        };
        self.net_io
            .handle()
            .block_on(net.bench_peer(peer_id, duration, interval))
            .map_err(|e| anyhow!("benchmark failed: {e}"))
    }

    /// Toggle per-host `lockArrangement` ("Don't change this computer's display arrangement").
    ///
    /// When `locked == true`, `host_id`'s displays move together as one rigid block and Seam never
    /// modifies that host's OS display arrangement. Replicates immediately via `Message::Layout`.
    pub fn set_host_lock_arrangement(&self, host_id: HostId, locked: bool) -> Result<()> {
        let save_snap = {
            let mut state = self.shared.state.lock().expect("state lock");
            let is_local = host_id == state.local_host.id;
            if is_local
                && state.config.local_lock_arrangement == locked
                && state.layout.is_host_locked(host_id) == locked
                && state.layout.host_locks.contains_key(&host_id)
            {
                return Ok(());
            }
            if !is_local
                && state.layout.is_host_locked(host_id) == locked
                && state.layout.host_locks.contains_key(&host_id)
            {
                return Ok(());
            }
            if is_local {
                state.config.local_lock_arrangement = locked;
            }
            state.layout.set_host_locked(host_id, locked);
            state.layout = profiles::live_layout(&state, state.layout.clone(), Some(host_id));
            state.layout.version = state.next_layout_version(state.layout.version);
            state.layout.updated_by = state.local_host.id;
            state.config.layout = Some(state.layout.clone());
            let save_snap = state.next_config_snapshot();

            {
                let mut hot_guard = self.shared.hot.lock().expect("hot lock");
                hot_guard.set_space(&state);
            }
            if let Some(net) = state.net.as_ref() {
                net.broadcast(&Message::Layout(state.layout.clone()));
            }
            save_snap
        };

        self.shared.persister.save_now(save_snap.0, save_snap.1)?;
        let _ = self.shared.events_tx.send(EngineEvent::SnapshotChanged);
        Ok(())
    }

    /// Return the current committed [`Layout`], discarding any uncommitted draft edits.
    pub fn revert_layout(&self) -> Layout {
        let state = self.shared.state.lock().expect("state lock");
        state.layout.clone()
    }

    /// Validate `layout` via `seam_core::validate_layout`, snap any disconnected unlocked host
    /// displays, apply OS display arrangement locally if this host's relative layout changed,
    /// bump version, persist to `config.json`, and broadcast to all online peers.
    pub fn set_layout(&self, layout: Layout) -> Result<()> {
        let base_version = layout.version;
        self.set_layout_with_base(layout, Some(base_version))
    }

    /// Validate and apply `layout` with an explicit optional optimistic-concurrency `base_version`.
    pub fn set_layout_with_base(
        &self,
        layout: Layout,
        base_version: Option<u64>,
    ) -> Result<()> {
        self.commit_layout(layout, base_version).map(|_| ())
    }

    /// Return the committed revision so Arrange can match asynchronous OS readback errors.
    pub fn commit_layout(&self, mut layout: Layout, base_version: Option<u64>) -> Result<u64> {
        if layout.version >= MAX_WIRE_VERSION {
            return Err(anyhow!("invalid layout: version exceeds allowed range"));
        }

        layout = snap_disconnected_hosts(layout);
        let report = validate_layout(&layout);
        if !report.is_valid() {
            let msgs: Vec<String> = report.errors.iter().map(ToString::to_string).collect();
            return Err(anyhow!("invalid layout: {}", msgs.join("; ")));
        }
        for warn in &report.warnings {
            tracing::warn!(warning = %warn, "layout validation warning");
        }

        let (save_snap, apply_result) = {
            let mut state = self.shared.state.lock().expect("state lock");
            if base_version.is_some_and(|base| {
                base < state.layout.version
                    || (base == state.layout.version
                        && !layout.updated_by.is_nil()
                        && !state.layout.updated_by.is_nil()
                        && layout.updated_by != state.layout.updated_by)
            }) {
                let _ = self.shared.events_tx.send(EngineEvent::SnapshotChanged);
                return Err(anyhow!("Layout changed on another computer — review and Apply again"));
            }

            for peer in state.peers.values() {
                if layout.is_host_locked(peer.host.id)
                    && host_display_set_matches(&layout, &peer.host)
                    && !host_relative_arrangement_matches(&layout, &peer.host)
                {
                    return Err(anyhow!("Display arrangement is locked on {}", peer.host.name));
                }
            }
            let local_id = state.local_host.id;
            if let Some(&local_locked) = layout.host_locks.get(&local_id) {
                state.config.local_lock_arrangement = local_locked;
            } else if layout.is_host_locked(local_id) != state.config.local_lock_arrangement {
                layout.set_host_locked(local_id, state.config.local_lock_arrangement);
            }
            let apply_result = apply_local_arrangement(&self.shared, &mut state, &layout);
            if let Err(err) = &apply_result {
                let _ = self.shared.events_tx.send(EngineEvent::LayoutApplyError {
                    host: state.local_host.id,
                    layout_version: layout.version,
                    message: err.to_string(),
                });
                layout = state.layout.clone();
            }
            if !host_relative_arrangement_matches(&layout, &state.local_host) {
                sync_host_displays(&mut layout, &state.local_host);
            }
            if apply_result.is_err() && layout == state.layout {
                return apply_result.map(|()| state.layout.version);
            }

            layout = profiles::live_layout(&state, layout, None);
            layout.version = state.next_layout_version(layout.version);
            layout.updated_by = state.local_host.id;
            state.layout = layout.clone();
            state.config.layout = Some(layout.clone());
            self.shared.hot.lock().expect("hot lock").set_layout(layout.clone());
            if let Some(net) = state.net.as_ref() {
                net.broadcast(&Message::Layout(layout));
            }
            if apply_result.is_ok() {
                state.stage_profile();
            }
            let version = state.layout.version;
            (state.next_config_snapshot(), apply_result.map(|()| version))
        };
        self.shared.persister.save_now(save_snap.0, save_snap.1)?;
        let _ = self.shared.events_tx.send(EngineEvent::SnapshotChanged);
        apply_result
    }

    /// Cancel a visible clipboard transfer, or all current transfers when no ID is supplied.
    pub fn cancel_transfer(&self, id: Option<&str>) {
        self.shared.clipboard.cancel_transfer(id);
    }

    /// Update runtime options, apply them immediately, replicate Space-wide options
    /// (`combine_devices`, `modifier_layout`), and schedule debounced persistence to `config.json`.
    pub fn set_options(&self, opts: Options) {
        self.apply_options(opts, false);
    }

    /// The page cannot change the hidden drag setting, even through a stale snapshot.
    pub fn set_page_options(&self, opts: Options) {
        self.apply_options(opts, true);
    }

    fn apply_options(&self, opts: Options, preserve_file_drag: bool) {
        let shortcut_translation = opts.shortcut_translation;
        focus_cue::set_enabled(&self.shared, opts.focus_cue);
        self.shared.feel.set(opts.feel, self.shared.inject.as_ref());
        self.shared
            .clipboard
            .set_options(opts.clipboard_sync, opts.clipboard_max_file_mb);
        self.shared.clipboard.set_history(opts.clipboard_history);
        if !preserve_file_drag {
            self.shared.clipboard.set_file_drag(opts.file_drag);
        }

        let (restart_membership, save_snap) = {
            let mut state = self.shared.state.lock().expect("state lock");
            let prev = state.config.options.clone();
            // Hotkeys change only through `set_hotkey`, which checks them.
            let mut opts = opts;
            opts.hotkeys = prev.hotkeys.clone();
            if preserve_file_drag {
                opts.file_drag = prev.file_drag;
            }
            state.config.options = opts.clone();
            if prev.corner_deadzone != opts.corner_deadzone
                && !seam_core::layout::layout_is_reachable(&state.layout, opts.corner_deadzone)
            {
                let mut next = profiles::live_layout(&state, state.layout.clone(), None);
                next.version = state.next_layout_version(next.version);
                next.updated_by = state.local_host.id;
                self.shared.hot.lock().expect("hot lock").set_layout(next.clone());
                state.config.layout = Some(next.clone());
                if let Some(net) = &state.net {
                    net.broadcast(&Message::Layout(next.clone()));
                }
                state.layout = next;
            }
            self.shared.audio.set_send_enabled(opts.audio_send_enabled);
            let space_opts_changed = prev.combine_devices != opts.combine_devices
                || prev.modifier_layout != opts.modifier_layout;
            let broadcast_space_options = if space_opts_changed {
                state.space_options.version =
                    next_wire_counter(state.space_options.version, MAX_WIRE_VERSION);
                state.space_options.updated_by = state.local_host.id;
                state.space_options.combine_devices = opts.combine_devices;
                state.space_options.modifier_layout = opts.modifier_layout;
                state.config.space_options = Some(state.space_options);
                Some(state.space_options)
            } else {
                None
            };
            let save_snap = state.next_config_snapshot();

            {
                let mut hot = self.shared.hot.lock().expect("hot lock");
                hot.session.set_options(
                    opts.combine_devices,
                    opts.modifier_layout,
                    f64::from(opts.corner_deadzone),
                );
                hot.session.set_hotkeys(clipboard_history::live_hotkeys(&opts));
            }

            if let Some(space_opts) = broadcast_space_options {
                if let Some(net) = state.net.as_ref() {
                    net.broadcast(&Message::SpaceOptions(space_opts));
                }
            }

            let restart_membership = if prev.port != opts.port
                && self.shared.start_opts.bind_addr.is_none()
                && state.net.is_some()
            {
                state
                    .config
                    .space
                    .as_ref()
                    .and_then(|s| membership_from_config(s, &self.shared.identity).ok())
            } else {
                None
            };

            (restart_membership, save_snap)
        };

        self.shared.audio.reconcile();
        self.shared.persister.schedule(save_snap.0, save_snap.1);

        if self.shared.shortcuts.set_enabled(shortcut_translation) {
            // Keys that are down for another computer went down under the other rules. Let go
            // of them all, so that none is left to a release that no longer matches it.
            release_all_receiver_inputs(&self.shared);
        }

        if let Some(membership) = restart_membership {
            self.stop_networking_and_release();
            if let Err(err) = self.start_networking(membership) {
                tracing::error!(error = %err, "failed to rebind listener on new port");
                let _ = self
                    .shared
                    .events_tx
                    .send(EngineEvent::Error(format!("Failed to bind port: {err}")));
            }
        }

        let _ = self.shared.events_tx.send(EngineEvent::SnapshotChanged);
    }

    /// Trigger OS permission prompts / System Settings via `seam_platform::request_permissions()`.
    pub fn request_permissions(&self) {
        (self.shared.request_permissions_fn)();
    }

    /// Trigger a single OS permission prompt (at most once per process) and open its dedicated
    /// System Settings pane.
    pub fn request_permission(&self, kind: PermissionKind) {
        (self.shared.request_permission_fn)(kind);
    }

    /// Set or clear (`None` = Off) the Space-wide audio output host. Any Space member may call
    /// this; the choice is persisted in `SpaceOptions` and replicated to all peers.
    pub fn set_audio_output_host(&self, host: Option<HostId>) -> Result<()> {
        let save_snap = {
            let mut state = self.shared.state.lock().expect("state lock");
            let space = state
                .config
                .space
                .as_ref()
                .ok_or_else(|| anyhow!("Not in a Space"))?;
            if let Some(target) = host {
                let known = target == state.local_host.id
                    || space
                        .space_state
                        .as_ref()
                        .is_some_and(|st| st.members.iter().any(|m| m.host_id == target));
                if !known {
                    return Err(anyhow!("Unknown audio output host {target}"));
                }
            }
            state.space_options.version =
                next_wire_counter(state.space_options.version, MAX_WIRE_VERSION);
            state.space_options.updated_by = state.local_host.id;
            state.space_options.audio_output_host = host;
            state.audio_redirected_by = None;
            self.shared.audio.set_output_host(host);
            state.config.space_options = Some(state.space_options);
            let opts = state.space_options;
            if let Some(net) = state.net.as_ref() {
                net.broadcast(&Message::SpaceOptions(opts));
            }
            state.next_config_snapshot()
        };
        self.shared.audio.reconcile();
        self.shared.persister.schedule(save_snap.0, save_snap.1);
        let _ = self.shared.events_tx.send(EngineEvent::SnapshotChanged);
        Ok(())
    }

    /// Toggle whether this computer captures and streams its system audio when another host is
    /// selected as the Space audio output host (persisted locally; default `true`).
    pub fn set_audio_send(&self, enabled: bool) {
        let save_snap = {
            let mut state = self.shared.state.lock().expect("state lock");
            state.config.options.audio_send_enabled = enabled;
            self.shared.audio.set_send_enabled(enabled);
            state.next_config_snapshot()
        };
        self.shared.audio.reconcile();
        self.shared.persister.schedule(save_snap.0, save_snap.1);
        let _ = self.shared.events_tx.send(EngineEvent::SnapshotChanged);
    }

    /// Request OS system audio capture permission (macOS System Audio Recording Only) and retry.
    pub fn request_audio_permission(&self) {
        self.shared.audio.request_permission();
    }

    /// Retry capture or playback after the user fixes a device or permission error.
    pub fn restart_audio(&self) {
        self.shared.audio.reconcile();
    }

    /// Window focus notification hook retained for UI bridge compatibility.
    ///
    /// Note: Seam intentionally does NOT force-ungrab on window focus + idle time (doing so
    /// yanks focus back to the source host whenever the user stops moving the mouse for a few
    /// seconds on another computer while Seam's window remains foreground). Objective safety nets
    /// (platform capture stop/failure, peer timeout/disconnect, and emergency hotkey) remain active.
    pub fn set_app_window_focused(&self, _focused: bool) {}

    /// Immediately take focus locally, ungrabbing and releasing any held remote inputs.
    pub fn force_local(&self) {
        let effects = {
            let mut hot = self.shared.hot.lock().expect("hot lock");
            let prev_focus = hot.session.focus();
            let prev_grabbed = hot.session.is_grabbed();
            let actions = hot.session.force_local();
            // Even when already local, a peer can be holding a key or dragging here.
            self.shared.release_remote_holds();
            if actions.is_empty() {
                None
            } else {
                Some(resolve_focus_actions_traced(
                    &mut hot,
                    "force_local",
                    prev_focus,
                    prev_grabbed,
                    "explicit force_local",
                    actions,
                ))
            }
        };

        if let Some(effects) = effects {
            effects.execute(&self.shared);
        }
    }

    /// Whether this computer's mDNS record currently carries the tag of `code`, which is what a
    /// joiner's browse looks for. For loopback tests, which cannot run mDNS.
    #[doc(hidden)]
    pub fn advertises_join_code(&self, code: &str) -> bool {
        let state = self.shared.state.lock().expect("state lock");
        let advertised = state.net.as_deref().and_then(NetNode::advertised_join_tag_hex);
        advertised.is_some() && advertised == seam_net::compute_code_tag_hex(code).ok()
    }

    /// Empty the password store, as on a computer whose Space password was set before Seam
    /// kept it (0.8.2 and older).
    #[cfg(test)]
    pub(crate) fn forget_stored_password_for_test(&self) {
        self.shared.password_vault.clear();
    }

    /// Run `hook` before every write of `config.json`: it blocks for a slow disk and returns an
    /// error for a failed save. `None` takes it away.
    #[cfg(test)]
    pub(crate) fn test_set_save_hook(&self, hook: Option<SaveHook>) {
        *self.shared.persister.save_hook.lock().unwrap() = hook;
    }

    /// The code tag this computer's mDNS record carries now (TXT `jt`), if any. For tests.
    #[doc(hidden)]
    pub fn advertised_code_tag(&self) -> Option<String> {
        let state = self.shared.state.lock().expect("state lock");
        state.net.as_deref().and_then(NetNode::advertised_join_tag_hex)
    }

    /// Actual bound TCP address of the active [`NetNode`], if currently in a Space.
    pub fn listen_addr(&self) -> Option<SocketAddr> {
        let state = self.shared.state.lock().expect("state lock");
        state.net.as_deref().map(NetNode::local_addr)
    }

    /// Actual bound UDP address of the active [`NetNode`], if currently in a Space.
    pub fn udp_listen_addr(&self) -> Option<SocketAddr> {
        let state = self.shared.state.lock().expect("state lock");
        state.net.as_deref().map(NetNode::udp_local_addr)
    }

    /// Multipath prototype (`SEAM_MULTIPATH=1`): further network paths that work right now,
    /// counted over all connected peers. Zero while the switch is off.
    pub fn live_paths(&self) -> usize {
        let hot = self.shared.hot.lock().expect("hot lock");
        hot.peer_routes.values().map(|(_, sender)| sender.live_paths()).sum()
    }

    /// Actual bound TCP address of the separate clipboard bulk listener, if currently in a Space.
    pub fn bulk_listen_addr(&self) -> Option<SocketAddr> {
        self.shared.clipboard.bulk_local_addr()
    }

    /// Subscribe to [`EngineEvent`] notifications (`SnapshotChanged`, `ActiveHostChanged`,
    /// `PeerDisconnected`, `Error`).
    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.shared.events_tx.subscribe()
    }

    #[cfg(test)]
    pub(crate) fn test_set_reverse_lunge_guard(&self, on: bool) {
        self.shared.hot.lock().expect("hot lock").session.set_reverse_lunge_guard(on);
    }

    #[cfg(test)]
    pub(crate) fn test_focus_epoch(&self) -> u64 {
        self.shared.hot.lock().expect("hot lock").session.focus().epoch
    }

    /// Hand the inject thread a motion packet as if it had just arrived over UDP.
    #[cfg(test)]
    pub(crate) fn test_inject_udp_motion(&self, from: HostId, motion: Motion) {
        let _ = self.shared.inject_tx.send(InjectJob::Motion { from, motion, at: Instant::now(), receipt: None });
    }

    /// As if mDNS had announced `peer` at `addrs`.
    #[cfg(test)]
    pub(crate) fn test_discover_peer(&self, peer: HostId, addrs: Vec<SocketAddr>) {
        let node = self.shared.state.lock().expect("state lock").net.clone().unwrap();
        node.inject_discovered_peer(peer, addrs);
    }

    /// Live links, UDP sessions and running dial loops of this computer's network node.
    #[cfg(test)]
    pub(crate) fn test_net_counts(&self) -> (usize, usize, usize) {
        let node = self.shared.state.lock().expect("state lock").net.clone();
        node.map_or((0, 0, 0), |n| n.debug_counts())
    }

    #[cfg(test)]
    pub(crate) fn test_independent(&self) -> bool {
        self.shared.hot.lock().unwrap().session.is_independent()
    }

    /// What a computer that believed for a moment that the cursor was elsewhere has lost.
    #[cfg(test)]
    pub(crate) fn test_forget_stay(&self, peer: HostId) {
        self.shared.hot.lock().unwrap().session.forget_stay_peer(peer);
    }

    /// What this computer believes about the cursor, for the message of a failed test.
    #[cfg(test)]
    pub(crate) fn focus_report(&self) -> String {
        let hot = self.shared.hot.lock().expect("hot lock");
        let s = &hot.session;
        let f = s.focus();
        let short = |h: HostId| h.as_u128() & 0xffff;
        format!(
            "{}: focus host {} driver {} epoch {} anchor {}, grabbed {}, independent {}, emergency {}, blocks {}, deferred {:?}, routes {:?}, {:?}",
            short(s.local_host()), short(f.host), short(f.driver), f.epoch, s.epoch_anchor(),
            s.is_grabbed(), s.is_independent(), s.is_emergency_released(), hot.input.block_bits(),
            hot.deferred_focus.map(|f| (short(f.host), short(f.driver), f.epoch)),
            hot.peer_routes.keys().map(|h| short(*h)).collect::<Vec<_>>(), hot.input.hosts,
        )
    }

    #[cfg(test)]
    pub(crate) fn drop_test_link(&self, id: HostId) {
        let node = self.shared.state.lock().expect("state lock").net.clone().unwrap();
        node.evict_peer(id, None);
    }

    /// The step of `shutdown` that takes the focus cue down, on its own.
    #[cfg(test)]
    pub(crate) fn stop_focus_cue(&self) {
        focus_cue::stop(&self.shared);
    }

    /// Cleanly shut down the engine: ungrab cursor, release all held remote & local keys/buttons,
    /// stop OS capture hooks, join the inject thread, and shut down networking. Safe to call
    /// multiple times.
    pub fn shutdown(&self) {
        if self.shared.shutdown_done.swap(true, Ordering::AcqRel) {
            return;
        }

        // 1. Mark shutting down and release all forwarded inputs (sends KeyUp/ButtonUp + ReleaseAll).
        let effects = {
            let mut hot = self
                .shared
                .hot
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            hot.shutting_down = true;
            hot.return_fix.cancel();
            hot.crossings = Recorder::default();
            let prev_focus = hot.session.focus();
            let prev_grabbed = hot.session.is_grabbed();
            let actions = hot.session.leave_space();
            if actions.is_empty() {
                None
            } else {
                Some(resolve_focus_actions_traced(
                    &mut hot,
                    "shutdown",
                    prev_focus,
                    prev_grabbed,
                    "engine shutdown",
                    actions,
                ))
            }
        };
        if let Some(effects) = effects {
            effects.execute(&self.shared);
        }

        // 2. Stop OS capture hooks (guarantees cursor ungrabbed) and heal cursor.
        self.shared.capture_active.store(false, Ordering::Release);
        if let Ok(mut cap) = self.shared.capture.write() {
            cap.stop();
        }
        (self.shared.heal_cursor_fn)();
        focus_cue::stop(&self.shared);
        // `shutting_down` is set, so this always disarms the pointer overlay.
        sync_pointer_overlay(&self.shared);
        flush_overlay_log(&self.shared);
        flush_return_log(&self.shared);

        // 3. Shut down primary networking FIRST so remote peers immediately observe TCP FIN and
        //    converge focus without waiting on clipboard/bulk cleanup or disk flushes.
        if let Some(task) = self
            .perm_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            task.abort();
        }
        if let Some(task) = self
            .cmd_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            task.abort();
        }
        self.shared.persister.signal_shutdown();
        let _ = self
            .config_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(task) = state.net_task.take() {
                task.abort();
            }
            if let Some(net) = state.net.take() {
                net.shutdown();
            }
        }
        self.net_io.shutdown();

        // 4. Stop OS clipboard watcher/bulk listener, audio threads, and link diagnostics writer.
        self.shared.audio.shutdown();
        self.shared.clipboard.shutdown();
        self.shared.link_log.shutdown();
        self.shared.overlay_log.shutdown();
        self.shared.input_gauges.shutdown();
        self.shared.return_log.shutdown();

        // 4. Signal `seam-inject` to release all locally-held remote inputs and exit synchronously.
        seam_platform::set_high_timer_resolution(false);
        let _ = self.shared.inject_tx.send(InjectJob::Shutdown);
        if let Some(handle) = self
            .inject_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }

        // 5. Flush any pending debounced config write before returning.
        if let Err(err) = self.shared.persister.flush_now() {
            tracing::warn!(error = %err, "failed to flush pending config on shutdown");
        }
    }

    fn start_networking(&self, membership: SpaceMembership) -> Result<()> {
        let control_rt = self
            .runtime
            .as_ref()
            .ok_or_else(|| anyhow!("engine runtime already shut down"))?;

        let (local_host, port, manual_addrs, audio_output_host, revoked_keys) = {
            let state = self.shared.state.lock().expect("state lock");
            let revoked: Vec<[u8; 32]> = if membership.is_owner {
                state
                    .config
                    .revoked_static_pubs
                    .iter()
                    .filter_map(|hex| decode_static_pub_hex(hex))
                    .collect()
            } else {
                Vec::new()
            };
            (
                state.local_host.clone(),
                state.config.options.port,
                state.manual_addrs.clone(),
                state.space_options.audio_output_host,
                revoked,
            )
        };

        let member_psk = membership.member_psk;
        let net_cfg = NetConfig {
            host: local_host,
            identity: self.shared.identity.clone(),
            membership,
            port,
            bind_addr: self.shared.start_opts.bind_addr,
            enable_mdns: self.shared.start_opts.enable_mdns,
            ping_interval: self.shared.start_opts.ping_interval,
            peer_timeout: self.shared.start_opts.peer_timeout,
            udp_keepalive_interval: self.shared.start_opts.udp_keepalive_interval,
            udp_fallback_timeout: self.shared.start_opts.udp_fallback_timeout,
            udp_fault: self.shared.start_opts.udp_fault,
            ip_backoff: self.shared.start_opts.ip_backoff,
        };

        // Start NetNode inside the dedicated high-priority `seam-net-io` `current_thread` runtime
        // and route ALL latency-sensitive input/focus events directly onto the lock-free
        // `seam-inject` queue!
        let clipboard = Arc::clone(&self.shared.clipboard);
        let inject_tx = self.shared.inject_tx.clone();
        #[cfg(test)]
        let inbound_link = self
            .shared
            .start_opts
            .inbound_link
            .map(|shape| test_link::InboundLink::spawn(shape, inject_tx.clone()));
        let (node, mut net_rx) = self
            .net_io
            .handle()
            .block_on(NetNode::start_with_timed_input_handler(
                net_cfg,
                move |from, ev, receipt| match ev {
                    NetInputEvent::Connected { os, sender } => {
                        let job = InjectJob::PeerConnected {
                            peer_id: from,
                            os,
                            sender,
                        };
                        #[cfg(test)]
                        if let Some(link) = &inbound_link {
                            // In line with the messages, as without the test link.
                            link.deliver(false, job);
                            return;
                        }
                        enqueue_inject(&inject_tx, job);
                    }
                    NetInputEvent::Motion(motion) => {
                        clipboard.notify_input_activity();
                        let job = InjectJob::Motion { from, motion, receipt, at: Instant::now() };
                        #[cfg(test)]
                        if let Some(link) = &inbound_link {
                            link.deliver(true, job);
                            return;
                        }
                        enqueue_inject(&inject_tx, job);
                    }
                    NetInputEvent::Message(message) => {
                        if !matches!(message, Message::Availability { .. }) { clipboard.notify_input_activity(); }
                        let job = InjectJob::Message { from, message, receipt };
                        #[cfg(test)]
                        if let Some(link) = &inbound_link {
                            link.deliver(false, job);
                            return;
                        }
                        enqueue_inject(&inject_tx, job);
                    }
                    NetInputEvent::LinkDelay { offset_us } => {
                        // Never ahead of input: dropped when the queue is busy.
                        if inject_tx.len() < INJECT_QUEUE_DROPPABLE_CAP {
                            let _ = inject_tx.try_send(InjectJob::LinkDelay { from, at: Instant::now(), offset_us });
                        }
                    }
                    NetInputEvent::ConnectionLost => {
                        let job = InjectJob::PeerConnectionLost { peer_id: from };
                        #[cfg(test)]
                        if let Some(link) = &inbound_link {
                            // Not ahead of a press that is still on its way.
                            link.deliver(false, job);
                            return;
                        }
                        enqueue_inject(&inject_tx, job);
                    }
                    NetInputEvent::ControlSilent => {
                        enqueue_inject(&inject_tx, InjectJob::PeerControlSilent { peer_id: from });
                    }
                },
            ))
            .map_err(|e| anyhow::Error::new(e).context("failed to start network node"))?;

        let node = Arc::new(node);
        if !revoked_keys.is_empty() {
            node.set_revoked_static_pubs(revoked_keys);
        }
        self.shared.audio.on_space_started(&node, audio_output_host);
        let bulk_auth = BulkNoiseAuth::StaticPsk {
            local_private: *self.shared.identity.noise_private(),
            psk: member_psk,
        };
        let preferred_bulk_port = if self
            .shared
            .start_opts
            .bind_addr
            .is_some_and(|a| a.port() == 0)
            || port == 0
        {
            0
        } else {
            port.saturating_add(1)
        };
        let send_node = Arc::downgrade(&node);
        let bcast_node = Arc::downgrade(&node);
        if let Err(err) = self.shared.clipboard.on_space_started(
            bulk_auth,
            self.shared.start_opts.bind_addr,
            preferred_bulk_port,
            Arc::new(move |to, msg| send_node.upgrade().is_some_and(|n| n.send(to, msg))),
            Arc::new(move |msg| {
                if let Some(n) = bcast_node.upgrade() {
                    n.broadcast(msg);
                }
            }),
        ) {
            tracing::warn!(error = %err, "failed to start clipboard bulk TCP listener");
        }

        for addr in manual_addrs {
            node.connect_manual(addr);
        }

        // Control events (Layout, Displays, SpaceOptions, PeerConnected, PeerDisconnected) run on
        // the normal-priority control runtime so disk/layout work never competes with input I/O.
        let net_shared = Arc::clone(&self.shared);
        let link_node = Arc::clone(&node);
        let net_task = control_rt.spawn(async move {
            let mut audio_tick = tokio::time::interval(Duration::from_millis(250));
            audio_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut joins_tick = tokio::time::interval(JOINS_DEADLINE_CHECK);
            joins_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut link_tick = tokio::time::interval_at(
                tokio::time::Instant::now() + LINK_LOG_INTERVAL,
                LINK_LOG_INTERVAL,
            );
            link_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut link_sampler = crate::link_diagnostics::LinkSampler::default();
            let mut link_stability = crate::link_diagnostics::LinkStability::default();
            let mut awdl_watch = crate::awdl::AwdlWatch::default();
            let mut mac_peers: std::collections::HashSet<HostId> = std::collections::HashSet::new();
            let mut last_link_tick: Option<Instant> = None;
            loop {
                tokio::select! {
                    event = net_rx.recv() => match event {
                        Some(event) => handle_net_event(&net_shared, event),
                        None => break,
                    },
                    _ = audio_tick.tick() => net_shared.audio.check_transport(),
                    _ = joins_tick.tick() => close_joins_after_deadline(&net_shared),
                    _ = link_tick.tick() => {
                        // Link diagnostics: drain counters, never wait on a lock or the disk.
                        let now = Instant::now();
                        let late_us = last_link_tick.map_or(0, |prev| {
                            now.saturating_duration_since(prev)
                                .saturating_sub(LINK_LOG_INTERVAL)
                                .as_micros() as u64
                        });
                        last_link_tick = Some(now);
                        let telemetry = link_node.take_link_telemetry();
                        let now_ms = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default().as_millis() as u64;
                        slow_channel::update(&net_shared, &telemetry.peers, now_ms);
                        let hints = link_stability.update(&telemetry);
                        if let Ok(mut current) = net_shared.link_hints.try_lock() {
                            if *current != hints {
                                *current = hints;
                            }
                        }
                        let motion_held = (
                            net_shared.motion_held.swap(0, Ordering::Relaxed),
                            net_shared.motion_hold_max_us.swap(0, Ordering::Relaxed),
                        );
                        // AWDL sessions: which peers are Macs is refreshed when the state lock
                        // is free, and this Mac's `awdl0` counter is read only while a peer
                        // is connected (one `getifaddrs` call a second, nothing on other systems).
                        if let Ok(state) = net_shared.state.try_lock() {
                            mac_peers = state
                                .peers
                                .values()
                                .filter(|p| p.host.os == seam_proto::Os::MacOs)
                                .map(|p| p.host.id)
                                .collect();
                        }
                        // A peer's platform beacon arrived: remember it in `config.json`.
                        if net_shared.peer_platforms_dirty.load(Ordering::Acquire) {
                            if let Ok(mut state) = net_shared.state.try_lock() {
                                let snap = snapshot_peers_and_layout(&net_shared, &mut state);
                                net_shared.persister.schedule(snap.0, snap.1);
                            }
                        }
                        let awdl_tx = if telemetry.peers.is_empty() { None } else { seam_net::awdl_tx_packets() };
                        let awdl_links: Vec<crate::awdl::LinkInput<'_>> = telemetry
                            .peers
                            .iter()
                            .map(|p| crate::awdl::LinkInput {
                                host: p.host_id,
                                conn: p.conn_id,
                                peer_is_mac: mac_peers.contains(&p.host_id),
                                samples: p.delay_samples.as_slice(),
                                lost: link_sampler.lost_since_last(p),
                            })
                            .collect();
                        let awdl = awdl_watch.update(
                            seam_net::delay_clock_us(now),
                            awdl_tx,
                            motion_held.0 > 0,
                            &awdl_links,
                        );
                        if let Ok(mut current) = net_shared.awdl_hints.try_lock() {
                            if *current != awdl.hints {
                                current.clone_from(&awdl.hints);
                            }
                        }
                        link_sampler.sample(
                            &telemetry,
                            late_us,
                            motion_held,
                            &awdl,
                            |peer_id| net_shared.clipboard.try_peer_bulk_tx_bytes(peer_id),
                            |sample| net_shared.link_log.record(sample),
                        );
                    }
                }
            }
        });

        let mut state = self.shared.state.lock().expect("state lock");
        if let Some(old_task) = state.net_task.replace(net_task) {
            old_task.abort();
        }
        if let Some(old_net) = state.net.replace(node) {
            old_net.shutdown();
        }
        Ok(())
    }

    fn stop_networking_and_release(&self) {
        let effects = {
            let mut hot = self.shared.hot.lock().expect("hot lock");
            let actions = hot.session.leave_space();
            resolve_focus_actions(&mut hot, actions)
        };
        effects.execute(&self.shared);
        release_all_receiver_inputs(&self.shared);
        self.shared.audio.on_space_stopped();
        self.shared.clipboard.on_space_stopped();

        let mut state = self.shared.state.lock().expect("state lock");
        if let Some(task) = state.net_task.take() {
            task.abort();
        }
        // A port change can recreate the node without removing known peer records.
        for peer in state.peers.values_mut() {
            peer.slow_channel = Default::default();
        }
        if let Some(net) = state.net.take() {
            net.shutdown();
        }
        seam_platform::set_high_timer_resolution(false);
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(rt) = self.runtime.take() {
            if tokio::runtime::Handle::try_current().is_ok() {
                rt.shutdown_background();
            } else {
                rt.shutdown_timeout(Duration::from_millis(500));
            }
        }
    }
}

fn make_capture_sink(
    shared_slot: Arc<OnceLock<Arc<SharedEngine>>>,
) -> Box<dyn FnMut(CapturedEvent) -> bool + Send> {
    Box::new(move |event: CapturedEvent| -> bool {
        #[cfg(feature = "input-bench")]
        input_trace::mark(Stage::Engine, 0);
        let Some(shared) = shared_slot.get() else {
            return false;
        };
        if !shared.capture_active.load(Ordering::Acquire) {
            return false;
        }
        let now_ms = shared.monotonic_ms();

        let (suppress, effects, cue, hotkey_fired, presses) = {
            #[cfg(feature = "input-bench")]
            input_trace::mark(Stage::LockRequest, 0);
            let mut hot_guard = shared.hot.lock().expect("hot state lock");
            #[cfg(feature = "input-bench")]
            input_trace::mark(Stage::LockAcquired, 0);
            if hot_guard.shutting_down || hot_guard.input.blocked() {
                return false;
            }

            let resumed = hot_guard.resume_after_gap(seam_platform::uptime_ms());
            if !resumed.is_empty() {
                let effects = resolve_focus_actions(&mut hot_guard, resumed);
                drop(hot_guard);
                effects.execute(shared);
                // A grabbed motion sample describes the hidden park. Let this
                // move through locally. Account for keys/buttons normally.
                if matches!(event, CapturedEvent::Move { .. } | CapturedEvent::Synthetic(SyntheticInput::Move { .. })) {
                    return false;
                }
                hot_guard = shared.hot.lock().expect("hot lock");
                if hot_guard.shutting_down || hot_guard.input.blocked() {
                    return false;
                }
            }
            let hot = &mut *hot_guard;
            let prev_focus = hot.session.focus();
            let prev_grabbed = hot.session.is_grabbed();
            let is_emergency = matches!(event, CapturedEvent::EmergencyRelease);
            let is_press = matches!(
                event,
                CapturedEvent::Key { down: true, .. }
                    | CapturedEvent::Button { down: true, .. }
                    | CapturedEvent::Synthetic(SyntheticInput::Key { down: true, .. } | SyntheticInput::Button { down: true, .. })
            );
            let mut cue = None;
            let mut hotkey_fired = false;
            let (reason, suppress, actions) = match event {
                CapturedEvent::ReturnJump => {
                    hot.crossings.report(now_ms);
                    return false;
                }
                CapturedEvent::Move { x, y, dx, dy } => {
                    let local_pos = if hot.session.local_pointer() {
                        find_display_at_host_point(&hot.local_displays, x, y)
                    } else {
                        None
                    };
                    let (did, lx, ly) = match local_pos {
                        Some((d, lx, ly)) => (Some(d), lx, ly),
                        None => (None, 0.0, 0.0),
                    };
                    let before = hot.session.last_local_cursor();
                    let guarded = hot.session.entry_guard_armed();
                    let (sup, acts) = hot.session.on_local_move_at(
                        &hot.effective_layout,
                        did,
                        lx,
                        ly,
                        dx,
                        dy,
                        now_ms,
                        |p| hot.peer_routes.contains_key(&p),
                    );
                    if local_pos.is_some() {
                        let exit = if hot.session.is_focus() { None } else { hot.session.last_exit() };
                        let doubt = guarded.then(|| exit.map_or_else(|| hot.session.entry_report_doubted(), |e| e.doubted));
                        hot.crossings.step(Step::Hand(now_ms, doubt), &hot.local_displays, before,
                            hot.session.last_local_cursor(), (dx, dy), exit);
                    } else {
                        hot.crossings.report(now_ms);
                    }
                    if local_pos.is_some() && hot.session.entry_report_doubted() {
                        shared.input_gauges.note_doubted();
                    }
                    let r = if prev_focus.host == hot.session.local_host() {
                        "crossing_local"
                    } else {
                        "take_request"
                    };
                    if trace_focus_enabled() && hot.session.focus() != prev_focus {
                        // The report that took the cursor over a border, as the system gave it.
                        tracing::info!(
                            target: "seam_focus",
                            x,
                            y,
                            dx,
                            dy,
                            to_host = %hot.session.focus().host,
                            epoch = hot.session.focus().epoch,
                            "local move crossed a border"
                        );
                    }
                    (r, sup, acts)
                }
                CapturedEvent::Button { button, down } => {
                    hot.return_fix.cancel();
                    let (sup, acts) = hot.session.on_local_button_at(
                        button,
                        down,
                        now_ms,
                        |p| hot.peer_routes.contains_key(&p),
                    );
                    ("take_request", sup, acts)
                }
                CapturedEvent::Wheel { dx, dy, precise } => {
                    let ev = ScrollEvent {
                        dx: dx as f32,
                        dy: dy as f32,
                        precise,
                        device: PointerDevice::Unknown,
                        phase: ScrollPhase::None,
                        momentum: MomentumPhase::None,
                    };
                    let (sup, acts) = hot.session.on_local_scroll_at(
                        ev,
                        now_ms,
                        |p| hot.peer_routes.contains_key(&p),
                    );
                    ("take_request", sup, acts)
                }
                CapturedEvent::Scroll(ev) => {
                    let (sup, acts) = hot.session.on_local_scroll_at(
                        ev,
                        now_ms,
                        |p| hot.peer_routes.contains_key(&p),
                    );
                    ("take_request", sup, acts)
                }
                CapturedEvent::Key { usage, down } => {
                    let (sup, mut acts) = hot.session.on_local_key_at(
                        usage,
                        down,
                        now_ms,
                        |p| hot.peer_routes.get(&p).map(|(os, _)| *os),
                    );
                    // The chord also works while already local. A held Esc repeat does
                    // not take focus again and must not release newly pressed inputs.
                    if down && usage == seam_proto::keymap::hid::KEY_ESCAPE
                        && hot.session.is_emergency_released()
                        && acts.iter().any(|a| matches!(a, FocusAction::SetGrab(false)))
                    {
                        shared.release_remote_holds();
                    }
                    if let Some(hotkey) = hot.session.take_fired_hotkey() {
                        let stayed = hot.session.staying_host().is_some_and(|(_, auto)| !auto);
                        let (more, refused) = hot.run_hotkey(hotkey);
                        if hotkey == seam_core::hotkeys::HotkeyAction::Stay && refused.is_none() {
                            shared.focus_cue.stay_key(!stayed, now_ms);
                        }
                        acts.extend(more);
                        cue = refused;
                        hotkey_fired = true;
                    }
                    let r = if hotkey_fired {
                        "hotkey"
                    } else if !prev_focus.host.is_nil()
                        && hot.session.is_focus()
                        && prev_focus.host != hot.session.local_host()
                    {
                        "emergency"
                    } else {
                        "take_request"
                    };
                    (r, sup, acts)
                }
                CapturedEvent::Synthetic(syn) => {
                    let (sup, acts) = match syn {
                        SyntheticInput::Move { dx, dy } => {
                            hot.session.on_local_synthetic_move(dx, dy)
                        }
                        SyntheticInput::Button { button, down } => {
                            hot.session.on_local_synthetic_button(button, down)
                        }
                        SyntheticInput::Scroll(ev) => hot.session.on_local_synthetic_scroll(ev),
                        SyntheticInput::Key { usage, down } => hot.session.on_local_synthetic_key(
                            usage,
                            down,
                            |p| hot.peer_routes.get(&p).map(|(os, _)| *os),
                        ),
                    };
                    ("synthetic_forward", sup, acts)
                }
                CapturedEvent::EmergencyRelease => {
                    hot.return_fix.cancel();
                    shared.release_remote_holds();
                    ("emergency", false, hot.session.on_emergency_release())
                }
                CapturedEvent::CarryMove { dx, dy, drag, from } => {
                    // Taken only when the injector will get it: otherwise the report stays the
                    // system's. The move itself and the border check run on the inject thread.
                    let taken = hot.session.local_pointer()
                        && shared.accessibility_granted.load(Ordering::Acquire)
                        && shared
                            .inject_tx
                            .try_send(InjectJob::LocalCarry {
                                dx,
                                dy,
                                drag,
                                from,
                                epoch: hot.session.focus().epoch,
                            })
                            .is_ok();
                    if taken && from.is_none() {
                        hot.crossings.report(now_ms);
                    }
                    ("carry", taken, Vec::new())
                }
            };

            if prev_grabbed && suppress {
                shared.input_activity.store(true, Ordering::Relaxed);
            }
            let suppress = if is_emergency { false } else { suppress };
            let presses = if is_press { presses_sent(&actions) } else { Vec::new() };
            let effects = if actions.is_empty() {
                None
            } else {
                Some(resolve_focus_actions_traced(
                    hot,
                    reason,
                    prev_focus,
                    prev_grabbed,
                    "capture_sink",
                    actions,
                ))
            };
            (suppress, effects, cue, hotkey_fired, presses)
        };

        #[cfg(feature = "input-bench")]
        input_trace::mark(Stage::ActionsReady, 0);
        if let Some(effects) = effects {
            let placed = hotkey_fired && effects.warp_local.is_some();
            effects.execute(shared);
            if !presses.is_empty() {
                release_overtaken_presses(shared, &presses);
            }
            if placed && !shared.start_opts.is_stepped() {
                // A jump home lets the grab go here and puts the cursor back on the inject
                // thread. Wait for that, so the next report of the hand moves the cursor from
                // its place and not from where it was hidden. Bounded: a jump never hangs.
                let (ack_tx, ack_rx) = flume::bounded(1);
                if shared.inject_tx.send(InjectJob::Barrier { ack: ack_tx }).is_ok() {
                    let _ = ack_rx.recv_timeout(JUMP_PLACE_WAIT);
                }
            }
        }
        if hotkey_fired {
            jump_stay::sync(shared);
        }
        if let Some(cue) = cue {
            cue.send(shared);
        }

        suppress
    })
}

fn can_inject_local(shared: &SharedEngine) -> bool {
    if shared.accessibility_granted.load(Ordering::Acquire) {
        return true;
    }
    let live_ax = (shared.permissions_fn)().accessibility;
    if live_ax {
        shared.accessibility_granted.store(true, Ordering::Release);
        let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
        return true;
    }
    let now = shared.monotonic_ms();
    let prev = shared.last_inject_denied_warn_ms.load(Ordering::Relaxed);
    if (prev == 0 || now.saturating_sub(prev) >= INJECT_PERMISSION_WARN_COOLDOWN_MS)
        && shared
            .last_inject_denied_warn_ms
            .compare_exchange(prev, now, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    {
        tracing::warn!("Cannot inject remote input: Accessibility permission is not granted");
        let _ = shared.events_tx.send(EngineEvent::Error(
            "Accessibility permission is required to receive input on this computer".to_string(),
        ));
    }
    false
}

/// Background task combining:
/// 1. OS permission polling (~1.5 s) + automatic `capture.start()` recovery while capture is
///    inactive (including periodic direct tap retries in case `CGPreflightListenEventAccess` lags,
///    and setting `needs_restart` when preflight says granted yet tap creation still fails).
/// 2. Objective cursor safety net: forces ungrab + `heal_cursor()` ONLY when platform capture
///    objectively reports inactive/degraded (`!capture.is_active()`).
async fn permission_and_safety_loop(
    shared: Arc<SharedEngine>,
    shared_slot: Arc<OnceLock<Arc<SharedEngine>>>,
    initial_perm_pair: (bool, bool),
) {
    let poll_interval = shared
        .start_opts
        .permission_poll_interval
        .max(Duration::from_millis(20));
    let mut last_perm_pair = initial_perm_pair;
    let mut was_operable = initial_perm_pair.0 && initial_perm_pair.1;
    let mut inactive_ticks: u32 = 0;
    let mut last_perm_poll = Instant::now();

    loop {
        if shared.shutdown_done.load(Ordering::Acquire) {
            break;
        }

        tokio::time::sleep(poll_interval).await;

        if shared.shutdown_done.load(Ordering::Acquire) {
            break;
        }

        let perms = (shared.permissions_fn)();
        shared.accessibility_granted.store(perms.accessibility, Ordering::Release);
        availability::set_block(&shared, InputBlock::Permission, !perms.accessibility);
        availability::set_block(&shared, InputBlock::Injection, !shared.inject.input_ready());
        availability::tick(&shared);
        sync_pointer_overlay(&shared);
        jump_stay::sync(&shared);
        flush_overlay_log(&shared);
        flush_return_log(&shared);
        if shared.capture_active.load(Ordering::Acquire) {
            let cap_healthy = shared
                .capture
                .try_read()
                .map(|guard| guard.is_active())
                .unwrap_or(true);
            if !cap_healthy {
                tracing::warn!(
                    "Platform input capture stopped or degraded unexpectedly; forcing ungrab and healing cursor"
                );
                shared.capture_active.store(false, Ordering::Release);
                let effects = {
                    let mut hot_guard = shared.hot.lock().expect("hot lock");
                    let hot = &mut *hot_guard;
                    let prev_focus = hot.session.focus();
                    let prev_grabbed = hot.session.is_grabbed();
                    let mut actions = Vec::new();
                    if prev_focus.driver == hot.session.local_host() && prev_focus.host != prev_focus.driver {
                        actions.extend(hot.session.detach_input());
                        actions.extend(hot.session.repair_focus(prev_focus.host));
                    }
                    actions.extend(hot.session.set_capture_active(false, |_| false));
                    if actions.is_empty() {
                        None
                    } else {
                        Some(resolve_focus_actions_traced(
                            hot,
                            "release_capture_inactive",
                            prev_focus,
                            prev_grabbed,
                            "capture.is_active() returned false",
                            actions,
                        ))
                    }
                };
                if let Some(effects) = effects {
                    effects.execute(&shared);
                }
                if let Ok(guard) = shared.capture.try_read() {
                    guard.set_grab(false);
                }
                (shared.heal_cursor_fn)();
                let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
                last_perm_poll = Instant::now();
                inactive_ticks = 0;
                continue;
            }
            continue;
        }

        // Capture is inactive: poll OS permissions and attempt capture recovery.
        if last_perm_poll.elapsed() < poll_interval {
            continue;
        }
        last_perm_poll = Instant::now();

        let perms = (shared.permissions_fn)();
        shared
            .accessibility_granted
            .store(perms.accessibility, Ordering::Release);
        let pair = (perms.accessibility, perms.input_monitoring);
        let operable = perms.can_operate();
        let flipped_operable = !was_operable && operable;
        was_operable = operable;

        if pair != last_perm_pair {
            last_perm_pair = pair;
            let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
        }

        inactive_ticks = inactive_ticks.saturating_add(1);
        let should_retry = flipped_operable
            || operable
            || inactive_ticks.is_multiple_of(DIRECT_CAPTURE_RETRY_TICKS);
        if !should_retry {
            continue;
        }

        let retry_shared = Arc::clone(&shared);
        let retry_slot = Arc::clone(&shared_slot);
        let start_res = tokio::task::spawn_blocking(move || {
            if retry_shared.shutdown_done.load(Ordering::Acquire) {
                return Err(anyhow!("engine shutting down"));
            }
            let sink = make_capture_sink(retry_slot);
            let mut cap = retry_shared
                .capture
                .write()
                .map_err(|_| anyhow!("capture lock poisoned"))?;
            cap.start(sink)
        })
        .await;

        if shared.shutdown_done.load(Ordering::Acquire) {
            break;
        }

        match start_res {
            Ok(Ok(())) => {
                tracing::info!("Input capture auto-recovered after OS permissions became ready");
                shared.capture_active.store(true, Ordering::Release);
                shared.needs_restart.store(false, Ordering::Release);
                inactive_ticks = 0;

                let effects = {
                    let mut hot_guard = shared.hot.lock().expect("hot lock");
                    let hot = &mut *hot_guard;
                    let prev_focus = hot.session.focus();
                    let prev_grabbed = hot.session.is_grabbed();
                    let actions = hot
                        .session
                        .set_capture_active(true, |p| hot.peer_routes.contains_key(&p));
                    if actions.is_empty() {
                        None
                    } else {
                        Some(resolve_focus_actions_traced(
                            hot,
                            "capture_recovered",
                            prev_focus,
                            prev_grabbed,
                            "capture auto-recovered",
                            actions,
                        ))
                    }
                };
                if let Some(effects) = effects {
                    effects.execute(&shared);
                }
                let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
            }
            Ok(Err(err)) => {
                shared.capture_active.store(false, Ordering::Release);
                (shared.heal_cursor_fn)();
                if operable {
                    let prev_restart = shared.needs_restart.swap(true, Ordering::AcqRel);
                    if !prev_restart {
                        tracing::warn!(
                            error = %err,
                            "OS preflight reports permissions granted, but capture tap creation failed; restart required"
                        );
                        let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
                    }
                } else {
                    tracing::debug!(
                        error = %err,
                        accessibility = perms.accessibility,
                        input_monitoring = perms.input_monitoring,
                        "Capture start retry failed while permissions are still pending"
                    );
                }
            }
            Err(join_err) => {
                tracing::warn!(error = %join_err, "Capture start retry task failed");
            }
        }
    }
}

/// Dedicated high-priority inject thread main loop: owns `ReceiverTracker` with zero lock
/// contention, executes all OS `Inject` calls, measures injection duration, and handles
/// injected-motion edge crossings, focus grants/takes, and in-flight input relays.
/// `SEAM_HANDOFF_ECHO=off` hands the cursor over as 0.8.5 did (see "Hand-off echo" in
/// ARCHITECTURE.md), for comparing on hardware.
fn handoff_echo_enabled(shared: &SharedEngine) -> bool {
    #[cfg(test)]
    if !shared.start_opts.handoff_echo {
        return false;
    }
    let _ = shared;
    !matches!(std::env::var("SEAM_HANDOFF_ECHO").ok().as_deref(), Some("off" | "0"))
}

fn skip_room(displays: &[DisplayInfo], (id, x, y): (u32, f64, f64)) -> Option<motion_skip::Room> {
    let display = displays.iter().find(|d| d.id == id)?;
    Some(motion_skip::Room {
        x, y, width: f64::from(display.width), height: f64::from(display.height),
    })
}

// A bounded look ahead on the existing consumer. Never wait for a packet.
// One ordered job can be at the tail, and is always delivered in its turn.
struct Backlog<'a> {
    replay: &'a mut motion_replay::MotionReplay,
    ready: &'a mut std::collections::VecDeque<InjectJob>,
    now: Instant,
}

impl Backlog<'_> {
    fn shorten(&mut self, base: Motion, room: motion_skip::Room, from: HostId, motion: &mut Motion, receipt: &mut Stamp) {
        let following = self.ready.iter()
            .filter(|job| !matches!(job, InjectJob::Heartbeat | InjectJob::LinkDelay { .. }))
            .map(|job| match job {
                InjectJob::Motion { from: peer, motion, at, .. } if *peer == from && *at <= self.now => Some((*motion, *at)),
                _ => None,
            });
        let (m, stamp, extra, _) = self.replay.skip_run(
            self.now, base, room, (from, *motion, receipt.take()), following,
        );
        *motion = m;
        *receipt = stamp;
        if extra == 0 {
            return;
        }
        // Keep heartbeat and timing jobs in their original order. Stop safely
        // on any unexpected barrier, even if the validated prefix disagrees.
        let mut remaining = extra;
        self.ready.retain_mut(|job| {
            if remaining == 0 || matches!(job, InjectJob::Heartbeat | InjectJob::LinkDelay { .. }) {
                return true;
            }
            if let InjectJob::Motion { from: peer, motion: next, receipt: stamp, at } = job {
                if *peer == from && *at <= self.now {
                    if let Some(old) = receipt.take() {
                        old.covered();
                    }
                    *motion = *next;
                    *receipt = stamp.take();
                    self.replay.skip_consumed(from, *next, *at);
                    remaining -= 1;
                    return false;
                }
            }
            remaining = 0;
            true
        });
    }
}

fn inject_thread_loop(shared: Arc<SharedEngine>, rx: flume::Receiver<InjectJob>) {
    let mut receiver = ReceiverTracker::default();
    let handoff_echo = handoff_echo_enabled(&shared);
    shared.hot.lock().expect("hot lock").session.set_handoff_echo(handoff_echo);
    let mut replay = motion_replay::MotionReplay::new(motion_replay::speed_from_env())
        .steady(motion_replay::steady_from_env())
        .tuned(motion_replay::tuning_from_env());
    let mut ready = std::collections::VecDeque::new();

    loop {
        // Motion passes straight through unless the network delivered it in a bunch after a
        // stall. Then it is released on time, between other jobs.
        loop {
            let now = Instant::now();
            let Some((from, motion, receipt)) = replay.pop_timed(now) else { break };
            if replay.calls().is_some() {
                if replay.skip_due(now) && ready.back().is_none_or(|job| match job {
                    InjectJob::Motion { from: peer, .. } => *peer == from,
                    InjectJob::Heartbeat | InjectJob::LinkDelay { .. } => true,
                    _ => false,
                }) {
                    let room = INJECT_QUEUE_DROPPABLE_CAP.saturating_sub(ready.len());
                    for _ in 0..rx.len().min(room) {
                        let Ok(job) = rx.try_recv() else { break };
                        let stop = match &job {
                            InjectJob::Heartbeat | InjectJob::LinkDelay { .. } => false,
                            InjectJob::Motion { from: peer, .. } => *peer != from,
                            _ => true,
                        };
                        ready.push_back(job);
                        if stop { break; }
                    }
                }
                let run = Backlog { replay: &mut replay, ready: &mut ready, now };
                handle_remote_run(&shared, &mut receiver, from, motion, receipt, Some(run));
            } else {
                handle_remote_motion(&shared, &mut receiver, from, motion, receipt);
            }
        }
        let job = if let Some(job) = ready.pop_front() {
            job
        } else {
            match replay.next_due() {
                None => match rx.recv() {
                    Ok(job) => job,
                    Err(_) => break,
                },
                Some(due) => match next_job_before(&rx, due) {
                    Ok(Some(job)) => job,
                    Ok(None) => continue,
                    Err(()) => break,
                },
            }
        };
        if !matches!(job, InjectJob::Motion { .. } | InjectJob::Heartbeat | InjectJob::LinkDelay { .. }) {
            if matches!(&job, InjectJob::Message {
                message: Message::MouseButton { .. } | Message::Key { .. }
                    | Message::KeyRepeat { .. } | Message::Scroll { .. }, ..
            }) {
                replay.skip_ordered();
            } else {
                replay.skip_barrier();
            }
            // Clicks, keys and focus changes must find the pointer where the motion left it.
            for (from, motion, receipt) in replay.flush_timed() {
                handle_remote_motion(&shared, &mut receiver, from, motion, receipt);
            }
        }
        if !run_inject_job(&shared, &mut receiver, &mut replay, handoff_echo, job) {
            break;
        }
    }
}

/// One job of the inject thread. `false` ends the thread.
fn run_inject_job(
    shared: &Arc<SharedEngine>,
    receiver: &mut ReceiverTracker,
    replay: &mut motion_replay::MotionReplay,
    handoff_echo: bool,
    job: InjectJob,
) -> bool {
    match job {
        InjectJob::RestoreInputs => restore_inputs(shared),
        InjectJob::Heartbeat => availability::heartbeat(shared),
        InjectJob::ReleaseInputs => release_receiver_inputs(shared, receiver),
        InjectJob::ReleaseHeld => {
            release_relayed_inputs(shared, receiver);
            inject_remote_releases(shared, None, &receiver.release_held_local(), true);
        }
        InjectJob::Shutdown => {
            let releases = receiver.release_all_local();
            inject_remote_releases(shared, None, &releases, true);
            return false;
        }
        InjectJob::Barrier { ack } => {
            let _ = ack.send(());
        }
        InjectJob::ReleaseAllLocal { ack } => {
            let releases = receiver.release_all_local();
            inject_remote_releases(shared, None, &releases, true);
            let _ = ack.send(());
        }
        InjectJob::PeerConnected {
            peer_id,
            os,
            sender,
        } => {
            receiver.set_relay_link(peer_id, Some(sender.conn_id()));
            if handoff_echo {
                // Older computers ignore it; see `seam_core::handoff_echo_beacon`.
                let _ = sender.send(Message::Motion(seam_core::handoff_echo_beacon()));
            }
            // A Linux computer is `Os::Windows` on the wire; this tells newer peers the rest.
            if let Some(beacon) = seam_core::platform_beacon(shared.local_platform) {
                let _ = sender.send(Message::Motion(beacon));
            }
            // A new connection stamps its keepalives with a new clock.
            replay.forget_link(peer_id);
            // Before `hot` is taken: the table of drags has a lock of its own.
            file_drag::greet(shared, peer_id, &sender);
            let mut hot = shared.hot.lock().expect("hot lock");
            hot.session.forget_echo_peer(peer_id);
            hot.session.forget_stay_peer(peer_id);
            jump_stay::greet(&hot, &sender);
            clipboard_history::greet(&mut hot, peer_id, &sender);
            hot.connect_route_in_order(peer_id, os, sender);
        }
        InjectJob::PeerConnectionLost { peer_id } => {
            receiver.set_relay_link(peer_id, None);
            replay.forget_link(peer_id);
            let mut hot = shared.hot.lock().expect("hot lock");
            hot.session.forget_echo_peer(peer_id);
            hot.session.forget_stay_peer(peer_id);
            hot.history_peers.remove(&peer_id);
            drop(hot);
            file_drag::forget(shared, peer_id);
            let releases = receiver.on_peer_release_or_disconnect(peer_id);
            release_for_peer(shared, peer_id, releases, true);
        }
        InjectJob::PeerLeaseExpired { peer_id } => {
            availability::release_expired(shared, receiver, peer_id);
        }
        InjectJob::PeerControlSilent { peer_id } => {
            let releases = receiver.on_peer_control_silent(peer_id);
            release_for_peer(shared, peer_id, releases, false);
        }
        InjectJob::Motion { from, motion, at, receipt } => {
            #[cfg(feature = "input-bench")]
            input_trace::motion_dequeued();
            replay.push_timed(from, motion, at, receipt);
            let (held, longest_us) = replay.take_stats();
            if held > 0 {
                shared.motion_held.fetch_add(held, Ordering::Relaxed);
                shared.motion_hold_max_us.fetch_max(longest_us, Ordering::Relaxed);
            }
        }
        InjectJob::LinkDelay { from, at, offset_us } => replay.link_sample(from, at, offset_us),
        InjectJob::Message { from, message, receipt } => {
            handle_inject_message(shared, receiver, from, message, receipt);
        }
        InjectJob::LocalWarp { focus, display_id, x, y } => {
            apply_local_warp(shared, focus, display_id, x, y);
        }
        InjectJob::LocalReplays(events) => replay_local(shared, events, true),
        InjectJob::LocalCarry { dx, dy, drag, from, epoch } => {
            carry_local(shared, dx, dy, drag, from, epoch);
        }
    }
    true
}

/// Move this computer's own cursor by a report of its own device, for a system that does not
/// (`seam_platform::standstill`). Where the injector puts the cursor is where the session has
/// it, and the border check runs there as for any local move: a carried cursor leaves as usual.
/// Never while this computer's devices are grabbed, and never for a focus that has moved on.
fn carry_local(
    shared: &Arc<SharedEngine>,
    dx: f64,
    dy: f64,
    drag: Option<seam_proto::Button>,
    from: Option<(f64, f64)>,
    epoch: u64,
) {
    let holds_own_cursor = |hot: &HotState| {
        !hot.shutting_down
            && !hot.input.blocked()
            && hot.session.local_pointer()
            && hot.session.focus().epoch == epoch
    };
    if !can_inject_local(shared) || !holds_own_cursor(&shared.hot.lock().expect("hot lock")) {
        return;
    }
    let at = timed_inject(&shared.inject_latency, "carry_move", || {
        shared.inject.carry_local_move(dx, dy, drag, from)
    });
    let effects = {
        let now_ms = shared.monotonic_ms();
        let mut hot_guard = shared.hot.lock().expect("hot lock");
        let hot = &mut *hot_guard;
        if !holds_own_cursor(hot) {
            return;
        }
        let prev_focus = hot.session.focus();
        let prev_grabbed = hot.session.is_grabbed();
        let (_, actions) = hot.session.on_local_move_at(
            &hot.effective_layout,
            Some(at.display_id),
            at.x,
            at.y,
            dx,
            dy,
            now_ms,
            |p| hot.peer_routes.contains_key(&p),
        );
        if actions.is_empty() {
            return;
        }
        if !hot.session.is_focus() {
            hot.crossings.step(Step::Repair, &hot.local_displays, hot.session.last_local_cursor(),
                (at.display_id, at.x, at.y), (dx, dy), hot.session.last_exit());
        }
        resolve_focus_actions_traced(hot, "crossing_local", prev_focus, prev_grabbed, "carried move", actions)
    };
    effects.execute_on_inject_thread(shared);
}

/// Wait for the next job, but not past `due`, when held motion has to be released.
fn next_job_before(
    rx: &flume::Receiver<InjectJob>,
    due: Instant,
) -> Result<Option<InjectJob>, ()> {
    match rx.try_recv() {
        Ok(job) => return Ok(Some(job)),
        Err(flume::TryRecvError::Disconnected) => return Err(()),
        Err(flume::TryRecvError::Empty) => {}
    }
    let wait = due.saturating_duration_since(Instant::now());
    if wait.is_zero() {
        return Ok(None);
    }
    // A timed wait on the channel can round up to a 15.6 ms timer tick on Windows. Thread sleep
    // uses a high-resolution timer, so sleep in short slices and look at the channel again.
    #[cfg(windows)]
    {
        std::thread::sleep(wait.min(Duration::from_millis(1)));
        Ok(None)
    }
    #[cfg(not(windows))]
    match rx.recv_timeout(wait) {
        Ok(job) => Ok(Some(job)),
        Err(flume::RecvTimeoutError::Timeout) => Ok(None),
        Err(flume::RecvTimeoutError::Disconnected) => Err(()),
    }
}

fn release_relayed_inputs(shared: &Arc<SharedEngine>, receiver: &mut ReceiverTracker) {
    for (to, rel) in receiver.release_all_relayed() {
        relay_tcp(shared, to, rel.into_message(1));
    }
}

fn release_receiver_inputs(shared: &Arc<SharedEngine>, receiver: &mut ReceiverTracker) {
    release_relayed_inputs(shared, receiver);
    inject_remote_releases(shared, None, &receiver.release_all_local(), true);
}

fn apply_local_warp(shared: &SharedEngine, focus: FocusState, display_id: u32, x: f64, y: f64) {
    let hot = shared.hot.lock().expect("hot lock");
    if hot.session.focus() != focus
        || !hot.session.local_pointer()
        || hot.session.last_local_cursor() != (display_id, x, y)
    {
        return;
    }
    drop(hot);
    if can_inject_local(shared) {
        timed_inject(&shared.inject_latency, "move_abs", || {
            shared.inject.move_abs(display_id, x, y)
        });
    }
}

/// Motion from a peer, over UDP or TCP. The focus host injects it. A host that has just handed the
/// cursor on because such motion crossed an edge forwards what still arrives for the old epoch to
/// the new focus host: the driver keeps sending it until it hears of the hand-off, and dropping
/// it would cost the user that much travel at every crossing made from another computer.
fn handle_remote_motion(
    shared: &Arc<SharedEngine>,
    receiver: &mut ReceiverTracker,
    from: HostId,
    motion: Motion,
    receipt: Stamp,
) {
    handle_remote_run(shared, receiver, from, motion, receipt, None);
}

fn handle_remote_run(
    shared: &Arc<SharedEngine>,
    receiver: &mut ReceiverTracker,
    from: HostId,
    mut motion: Motion,
    mut receipt: Stamp,
    mut backlog: Option<Backlog<'_>>,
) {
    if let Some(platform) = seam_core::platform_from_beacon(&motion) {
        shared.note_peer_platform(from, platform);
        return;
    }
    #[cfg(test)]
    shared.clipboard.file_drags().record(&Message::Motion(motion));
    if file_drag::receive_note(shared, from, &motion) {
        return;
    }
    let now_ms = shared.monotonic_ms();
    let (is_focus, focus_epoch, accepts_remote, echoed, at_grant, eligible) = {
        let mut hot = shared.hot.lock().expect("hot lock");
        if seam_core::is_handoff_echo_beacon(&motion) {
            hot.session.note_echo_peer(from);
            return;
        }
        if jump_stay::receive_note(shared, &mut hot, from, &motion)
            || clipboard_history::receive_note(shared, &mut hot, from, &motion)
        {
            return;
        }
        if hot.session.hold_early_echo(from, motion) {
            return;
        }
        let focus_epoch = hot.session.focus().epoch;
        let eligible = backlog.as_ref().filter(|b| b.replay.skip_due(b.now)).and_then(|_| {
            let room = skip_room(&hot.local_displays, hot.session.last_local_cursor())?;
            if motion.epoch != focus_epoch || hot.input.blocked()
                || !hot.session.accepts_remote_input(from)
                || hot.session.at_granted_entry() || hot.session.accepts_handoff_motion(from, now_ms)
                || !shared.feel.get().pointer_speed.is_normal()
                || hot.session.local_input_held_at(focus_epoch)?
            {
                return None;
            }
            let base = receiver.unheld_baseline(from, focus_epoch)?;
            Some((base, room))
        });
        // A hand-off echo: the host that has just sent the cursor home to this one says how
        // much of this host's motion it applied. The rest never went anywhere else. Taken
        // only shortly after the grant (SEAM-09-06).
        let echoed = (motion.epoch < focus_epoch)
            .then(|| hot.session.take_echoed_travel(from, motion, now_ms))
            .flatten();
        (
            hot.session.is_focus(),
            focus_epoch,
            !hot.input.blocked()
                && (hot.session.accepts_remote_input(from)
                    || hot.session.accepts_handoff_motion(from, now_ms)),
            echoed.map(|travel| (hot.session.local_host(), travel)),
            hot.session.accepts_handoff_motion(from, now_ms)
                && (hot.session.at_granted_entry() || hot.session.returns_own_travel(from, now_ms)),
            eligible,
        )
    };
    if let Some((local_host, (dx, dy))) = echoed {
        if is_focus {
            // This host's own travel, applied as if its device had made it here.
            apply_injected_motion_and_check_crossing(shared, receiver, local_host, dx, dy, true, (None, None));
        } else {
            // The cursor has already moved on: the travel follows it.
            let effects = {
                let mut hot = shared.hot.lock().expect("hot lock");
                let actions = hot.session.carry_handoff_motion(local_host, dx, dy);
                resolve_focus_actions(&mut hot, actions)
            };
            effects.execute_on_inject_thread(shared);
        }
        return;
    }
    if motion.epoch > focus_epoch {
        // UDP motion that outran the grant or focus message of its epoch, which travels over
        // TCP. Whether its sender may move the cursor is decided when that epoch begins.
        let mut receipt = receipt;
        if let Some(r) = &mut receipt {
            r.stage();
        }
        receiver.hold_early_with(from, motion, focus_epoch, now_ms, receipt);
        return;
    }
    if !accepts_remote {
        return;
    }
    if is_focus {
        if motion.epoch == focus_epoch {
            if let (Some(run), Some((base, room))) = (backlog.as_mut(), eligible) {
                run.shorten(base, room, from, &mut motion, &mut receipt);
            }
            let (step, noop) = receiver.apply_observed(from, motion, focus_epoch);
            if let Some((dx, dy)) = step {
                apply_injected_motion_and_check_crossing(shared, receiver, from, dx, dy, at_grant,
                    (receipt, backlog.and_then(|b| b.replay.calls())));
            } else if noop {
                receipt.into_iter().for_each(|r| r.noop());
            } else if let Some(receipt) = receipt {
                receipt.covered();
            }
        }
        return;
    }
    let Some((dx, dy)) = receiver.carry_handoff_motion(from, motion, focus_epoch, now_ms) else {
        return;
    };
    let effects = {
        let mut hot = shared.hot.lock().expect("hot lock");
        // Focus may have moved again since the check above.
        if hot.session.is_focus() || hot.session.focus().epoch != focus_epoch {
            return;
        }
        let actions = hot.session.carry_handoff_motion(from, dx, dy);
        resolve_focus_actions(&mut hot, actions)
    };
    effects.execute_on_inject_thread(shared);
}

/// Move this computer's cursor by `(dx, dy)`, travel as `from`'s device made it (hand units).
fn apply_injected_motion_and_check_crossing(
    shared: &Arc<SharedEngine>,
    receiver: &mut ReceiverTracker,
    from: HostId,
    dx: f64,
    dy: f64,
    at_grant: bool,
    (receipt, calls): (Stamp, Option<&mut motion_skip::Calls>),
) {
    if !can_inject_local(shared) {
        return;
    }
    shared.input_activity.store(true, Ordering::Relaxed);
    // From here on the move is in this computer's own units; what is handed on goes back.
    let speed = feel::pointer_speed(shared, from);
    let (dx, dy) = (speed.to_screen(dx), speed.to_screen(dy));
    let (outcome, timing) = timed_inject(&shared.inject_latency, "move_rel_checked", || {
        let start = (receipt.is_some() || calls.is_some()).then(Instant::now);
        let outcome = shared.inject.move_rel_checked(dx, dy);
        (outcome, start.map(|t| (t, Instant::now())))
    });
    if let (Some(window), Some((start, end))) = (calls, timing) {
        window.record(end, end.saturating_duration_since(start));
    }
    if let (Some(r), Some((start, end))) = (receipt, timing) {
        r.finish(start, end);
    }

    let effects = {
        let now_ms = shared.monotonic_ms();
        let mut hot_guard = shared.hot.lock().expect("hot lock");
        let hot = &mut *hot_guard;
        if let Some(blocked_edge) = outcome.blocked {
            let prev_focus = hot.session.focus();
            let prev_grabbed = hot.session.is_grabbed();
            let edge = blocked_to_edge(blocked_edge);
            let before = hot.session.last_local_cursor();
            let source = if from == hot.session.local_host() {
                Step::Echo
            } else if at_grant || hot.session.accepts_handoff_motion(from, now_ms) {
                Step::Grant
            } else {
                Step::Peer
            };
            let mut actions = hot.session.on_injected_move_blocked_at(
                from,
                &hot.effective_layout,
                outcome.display_id,
                outcome.x,
                outcome.y,
                edge,
                now_ms,
                |p| hot.peer_routes.contains_key(&p),
            );
            if actions.is_empty() {
                None
            } else {
                let now_focus = hot.session.focus();
                if now_focus.host != hot.session.local_host() {
                    // The cursor crossed onto another computer. Send on what the edge cut off
                    // this move, and what the driver still sends for the old epoch.
                    receiver.begin_handoff(prev_focus.epoch, now_focus.epoch, now_ms);
                    let after = (outcome.display_id, outcome.x, outcome.y);
                    let exit = hot.session.last_exit().map(|mut exit| {
                        exit.button |= receiver.pointer_down();
                        exit
                    });
                    hot.crossings.step(source, &hot.local_displays, before, after, (dx, dy), exit);
                    let (rest_dx, rest_dy) = seam_core::focus::injected_remainder(
                        &hot.local_displays, before, after, dx, dy, edge,
                    );
                    let (rest_dx, rest_dy) = (speed.to_hand(rest_dx), speed.to_hand(rest_dy));
                    if trace_focus_enabled() {
                        // The move from another computer that took the cursor over a border.
                        tracing::info!(
                            target: "seam_focus",
                            %from,
                            dx,
                            dy,
                            before_display = before.0,
                            before_x = before.1,
                            before_y = before.2,
                            display_id = outcome.display_id,
                            x = outcome.x,
                            y = outcome.y,
                            rest_dx,
                            rest_dy,
                            to_host = %now_focus.host,
                            epoch = now_focus.epoch,
                            "injected move crossed a border"
                        );
                    }
                    actions.extend(hot.session.carry_handoff_motion(from, rest_dx, rest_dy));
                    if now_focus.host == from && hot.session.echoes_handoff_to(from) {
                        // The cursor goes home to the computer whose motion pushed it. Tell it
                        // how much of that motion arrived: it applies the rest at once, instead
                        // of waiting for it to come back from here.
                        if let Some(echo) = receiver.echo_handoff(from) {
                            actions.push(FocusAction::SendTcp {
                                to: from,
                                message: Message::Motion(echo),
                            });
                        }
                    }
                }
                Some(resolve_focus_actions_traced(
                    hot,
                    "crossing_injected",
                    prev_focus,
                    prev_grabbed,
                    "injected cursor hit outer edge",
                    actions,
                ))
            }
        } else {
            hot.session
                .set_injected_cursor(from, outcome.display_id, outcome.x, outcome.y);
            None
        }
    };

    if at_grant {
        shared.input_gauges.note_travel_step(dx.hypot(dy), effects.is_some());
    }
    if let Some(effects) = effects {
        effects.execute_on_inject_thread(shared);
    }
}

fn handle_inject_message(
    shared: &Arc<SharedEngine>,
    receiver: &mut ReceiverTracker,
    from: HostId,
    message: Message,
    receipt: Stamp,
) {
    #[cfg(test)]
    if !matches!(message, Message::Motion(_)) {
        shared.clipboard.file_drags().record(&message);
    }
    match message {
        Message::Availability { serial, status, fence } => {
            availability::receive(shared, receiver, from, serial, status, fence);
        }
        Message::FileDragStart { drag_id, epoch, button, total_bytes, file_count } => {
            file_drag::receive_start(shared, from, drag_id, epoch, button, total_bytes, file_count);
        }
        Message::FocusGrant {
            driver,
            epoch,
            to,
            display_id,
            x,
            y,
        } => {
            let local_host = shared.hot.lock().expect("hot lock").session.local_host();
            if to == local_host && !can_inject_local(shared) {
                // This host lacks Accessibility permission and cannot receive injected input.
                // Return focus to the sender, update our own session, and broadcast to ALL online
                // peers so neither the sender nor any 3rd host remains stranded at the bounced epoch.
                let bounce_epoch = next_wire_counter(epoch, MAX_WIRE_EPOCH);
                if from != local_host && !driver.is_nil() && epoch > 0 && epoch < MAX_WIRE_EPOCH && bounce_epoch > epoch {
                    let effects = {
                        let mut hot_guard = shared.hot.lock().expect("hot lock");
                        let hot = &mut *hot_guard;
                        if !hot.session.is_valid_wire_epoch(epoch) {
                            return;
                        }
                        // A can be driving through B when C denies injection. Keep A's keyboard
                        // routed to B after the bounce, just as before the failed crossing.
                        let bounce_focus = FocusState {
                            host: from,
                            epoch: bounce_epoch,
                            driver: if hot.peer_routes.contains_key(&driver) { driver } else { from },
                        };
                        if !hot.input.hosts.accepts(bounce_focus) || !hot.session.supersedes(bounce_focus, hot.session.focus()) {
                            None
                        } else {
                            let prev_focus = hot.session.focus();
                            let prev_grabbed = hot.session.is_grabbed();
                            let mut actions = hot.session.on_focus_message(bounce_focus, |p| {
                                hot.peer_routes.contains_key(&p)
                            });
                            actions.push(FocusAction::BroadcastTcp {
                                except: None,
                                message: Message::Focus {
                                    driver: bounce_focus.driver,
                                    host: from,
                                    epoch: bounce_epoch,
                                },
                            });
                            hot.deferred_focus = None;
                            Some(resolve_focus_actions_traced(
                                hot,
                                "grant_bounced_no_accessibility",
                                prev_focus,
                                prev_grabbed,
                                "local host cannot inject; returning focus to sender",
                                actions,
                            ))
                        }
                    };
                    if let Some(effects) = effects {
                        effects.execute_on_inject_thread(shared);
                    }
                }
                return;
            }
            let now_ms = shared.monotonic_ms();
            let effects = {
                let mut hot = shared.hot.lock().expect("hot lock");
                hot.input.focus_heard(from);
                let granted = FocusState { host: to, driver, epoch };
                if !hot.input.hosts.accepts(granted) {
                    if !shared.start_opts.has_old_focus_rules() { hot.defer_focus(granted); }
                    return;
                }
                let prev_focus = hot.session.focus();
                let prev_grabbed = hot.session.is_grabbed();
                // A jump names the middle of the main display: land where the cursor last was.
                let asked_display = display_id;
                let (display_id, entry_x, entry_y) = hot.landing(display_id, f64::from(x), f64::from(y));
                let actions = hot.session.on_focus_grant_at(
                    FocusState {
                        host: to,
                        epoch,
                        driver,
                    },
                    display_id,
                    entry_x,
                    entry_y,
                    now_ms,
                );
                if actions.is_empty() {
                    None
                } else {
                    hot.session.note_grant_sender(from, now_ms);
                    let hot = &mut *hot;
                    let conn = hot.peer_routes.get(&from).map(|(_, peer)| peer.conn_id());
                    hot.crossings.grant(granted, (from, conn), prev_focus.host != to, &hot.local_displays, &hot.effective_layout,
                        (asked_display, f64::from(x), f64::from(y)));
                    shared.focus_cue.entering(
                        hot,
                        from,
                        (asked_display, f64::from(x), f64::from(y)),
                        (display_id, entry_x, entry_y),
                    );
                    hot.deferred_focus = None;
                    Some(resolve_focus_actions_traced(
                        hot,
                        "grant",
                        prev_focus,
                        prev_grabbed,
                        "received FocusGrant",
                        actions,
                    ))
                }
            };
            if let Some(effects) = effects {
                receiver.prune_old_motion(epoch);
                let placed = effects.execute_on_inject_thread(shared);
                if trace_focus_enabled() {
                    tracing::info!(
                        target: "seam_focus",
                        %from,
                        %to,
                        %driver,
                        epoch,
                        display_id,
                        x,
                        y,
                        placed,
                        "applied FocusGrant"
                    );
                }
                if !placed {
                    availability::entry_refused(shared, receiver, FocusState { host: to, driver, epoch });
                } else {
                    // Motion for this epoch that arrived before the grant did.
                    for (peer, motion, stamp) in receiver.take_early_with(epoch, now_ms) {
                        handle_remote_motion(shared, receiver, peer, motion, stamp);
                    }
                    // A hand-off echo that arrived before this grant.
                    let early_echo = shared.hot.lock().expect("hot lock").session.take_early_echo();
                    if let Some((peer, echo)) = early_echo {
                        handle_remote_motion(shared, receiver, peer, echo, None);
                    }
                }
            } else if trace_focus_enabled() {
                tracing::info!(
                    target: "seam_focus",
                    %from,
                    %to,
                    %driver,
                    epoch,
                    display_id,
                    x,
                    y,
                    "ignored FocusGrant"
                );
            }
        }
        Message::Focus {
            host,
            epoch,
            driver,
        } => {
            if epoch == 0 || epoch >= MAX_WIRE_EPOCH || host.is_nil() || driver.is_nil() {
                tracing::warn!(%from, %host, epoch, "ignoring out-of-range Focus message");
                shared.hot.lock().expect("hot lock").input.focus_heard(from);
                return;
            }
            let incoming = FocusState {
                host,
                epoch,
                driver,
            };
            let now_ms = shared.monotonic_ms();
            let effects = {
                let mut hot_guard = shared.hot.lock().expect("hot lock");
                let hot = &mut *hot_guard;
                // Heard in the same critical section that applies or defers it, so the pointer
                // overlay never sees "peer settled" together with the focus from before the link.
                hot.input.focus_heard(from);
                if shared.start_opts.has_old_focus_rules() && !hot.input.hosts.accepts(incoming) { return; }
                if !hot.can_take_over(incoming) {
                    // Not connected here, or not known to be awake: defer without grabbing, so
                    // that nobody is trapped.
                    hot.defer_focus(incoming);
                    None
                } else {
                    hot.session.expire_stale_take_pending(now_ms);
                    let prev_focus = hot.session.focus();
                    let prev_grabbed = hot.session.is_grabbed();
                    let actions = hot
                        .session
                        .on_focus_message(incoming, |p| hot.peer_routes.contains_key(&p));
                    let focus_changed = hot.session.active_host() != hot.last_active_host;
                    if focus_changed && hot.session.is_focus() && !hot.shutting_down {
                        let conn = hot.peer_routes.get(&from).map(|(_, peer)| peer.conn_id());
                        hot.crossings.arrive("focus_msg", conn, hot.session.focus().epoch);
                    }
                    if hot.session.focus() != incoming {
                        // The peer believes something older: tell it soon.
                        hot.input.focus_in_doubt();
                    }
                    if actions.is_empty() && !focus_changed {
                        None
                    } else {
                        hot.deferred_focus = None;
                        Some(resolve_focus_actions_traced(
                            hot,
                            "focus_msg",
                            prev_focus,
                            prev_grabbed,
                            "received Focus",
                            actions,
                        ))
                    }
                }
            };
            if let Some(effects) = effects {
                receiver.prune_old_motion(epoch);
                effects.execute_on_inject_thread(shared);
            } else {
                // The peer agreed with the focus this computer already had: nothing moved, but
                // the overlay may now be armed without waiting for the safety loop.
                sync_pointer_overlay(shared);
            }
        }
        Message::FocusTake {
            epoch,
            requester,
            display_id,
            x,
            y,
        } => {
            let effects = {
                let mut hot_guard = shared.hot.lock().expect("hot lock");
                let hot = &mut *hot_guard;
                let prev_focus = hot.session.focus();
                let prev_grabbed = hot.session.is_grabbed();
                // A sleeping or blocked computer keeps its devices: a device call must not
                // grab them (see `FocusSession::call_devices`).
                let device_call = hot.session.combine_devices();
                let actions = if device_call && hot.input.blocked() {
                    Vec::new()
                } else {
                    hot.session.on_focus_take(
                        from,
                        epoch,
                        requester,
                        display_id,
                        f64::from(x),
                        f64::from(y),
                        |p| hot.peer_routes.contains_key(&p) && hot.input.eligible(p),
                    )
                };
                if actions.is_empty() {
                    None
                } else {
                    Some(resolve_focus_actions_traced(
                        hot,
                        if device_call { "device_call" } else { "take_granted" },
                        prev_focus,
                        prev_grabbed,
                        if device_call { "devices called to the focus host" } else { "granted peer FocusTake" },
                        actions,
                    ))
                }
            };
            if let Some(effects) = effects {
                effects.execute_on_inject_thread(shared);
            }
        }
        Message::ReleaseAll => {
            let (local_releases, relayed_releases) = receiver.on_peer_release_all(from);
            inject_remote_releases(shared, Some(from), &local_releases, true);
            for (target, rel) in relayed_releases {
                relay_tcp(shared, target, rel.into_message(1));
            }
        }
        Message::Motion(motion) => handle_remote_motion(shared, receiver, from, motion, receipt),
        Message::MouseButton {
            epoch,
            motion_seq,
            cum_dx,
            cum_dy,
            button,
            down,
            hops,
        } => {
            let Some((is_focus, _, focus_epoch, accepts_remote)) =
                input_context(shared, from, down.then_some(epoch))
            else {
                receiver.rejected_press(from, ReleaseEvent::MouseButtonUp { button }, hops);
                return;
            };
            if down {
                if !accepts_remote {
                    return;
                }
                if is_focus {
                    if !input_epoch_authorized(hops, epoch, focus_epoch) {
                        return;
                    }
                } else if epoch >= MAX_WIRE_EPOCH {
                    return;
                }
                maybe_catch_up_motion(shared, receiver, from, Motion { epoch, seq: motion_seq, cum_dx, cum_dy }, receipt);
            } else if accepts_remote {
                maybe_catch_up_motion(shared, receiver, from, Motion { epoch, seq: motion_seq, cum_dx, cum_dy }, receipt);
            }
            let up = ReleaseEvent::MouseButtonUp { button };
            let Some((is_focus, focus, sender)) =
                prepare_input(shared, receiver, from, up, hops, down)
            else { return };
            match receiver.on_button(from, button, down, is_focus, focus.host, hops) {
                ReceiverDirective::InjectLocal => {
                    if can_inject_local(shared) {
                        shared.input_activity.store(true, Ordering::Relaxed);
                        if down {
                            shared.shortcuts.pointer_used(from);
                        }
                        timed_inject(&shared.inject_latency, "button", || {
                            shared.inject.button(button, down);
                        });
                    } else if !down {
                        inject_releases(shared, &[ReleaseEvent::MouseButtonUp { button }]);
                    }
                }
                ReceiverDirective::Relay { to, hops: next_hops } => {
                    relay_input(
                        shared,
                        to,
                        sender,
                        Message::MouseButton {
                            epoch: if down { focus.epoch } else { 0 },
                            motion_seq: 0,
                            cum_dx: 0.0,
                            cum_dy: 0.0,
                            button,
                            down,
                            hops: next_hops,
                        },
                    );
                }
                ReceiverDirective::Ignore => {}
            }
        }
        Message::Scroll {
            epoch,
            motion_seq,
            cum_dx,
            cum_dy,
            ev,
            hops,
        } => {
            if !ev.dx.is_finite() || !ev.dy.is_finite() {
                return;
            }
            let (is_focus, _focus_host, focus_epoch, accepts_remote) =
                current_focus_context(shared, from);
            if !accepts_remote {
                return;
            }
            if is_focus {
                if !input_epoch_authorized(hops, epoch, focus_epoch) {
                    return;
                }
            } else if epoch >= MAX_WIRE_EPOCH {
                return;
            }
            maybe_catch_up_motion(shared, receiver, from, Motion { epoch, seq: motion_seq, cum_dx, cum_dy }, receipt);
            let (is_focus, focus_host, focus_epoch, _) = current_focus_context(shared, from);
            match receiver.on_scroll(from, is_focus, focus_host, hops) {
                ReceiverDirective::InjectLocal => {
                    if can_inject_local(shared) {
                        shared.input_activity.store(true, Ordering::Relaxed);
                        shared.shortcuts.pointer_used(from);
                        let ev = shared.feel.get().scroll(ev);
                        timed_inject(&shared.inject_latency, "scroll", || {
                            shared.inject.scroll(ev);
                        });
                    }
                }
                ReceiverDirective::Relay { to, hops: next_hops } => {
                    relay_tcp(
                        shared,
                        to,
                        Message::Scroll {
                            epoch: focus_epoch,
                            motion_seq: 0,
                            cum_dx: 0.0,
                            cum_dy: 0.0,
                            ev,
                            hops: next_hops,
                        },
                    );
                }
                ReceiverDirective::Ignore => {}
            }
        }
        Message::Key {
            epoch,
            motion_seq,
            cum_dx,
            cum_dy,
            usage,
            down,
            hops,
        } => {
            let Some((is_focus, _, focus_epoch, accepts_remote)) =
                input_context(shared, from, down.then_some(epoch))
            else {
                receiver.rejected_press(from, ReleaseEvent::KeyUp { usage }, hops);
                return;
            };
            if down {
                if !accepts_remote {
                    return;
                }
                if is_focus {
                    if !input_epoch_authorized(hops, epoch, focus_epoch) {
                        return;
                    }
                } else if epoch >= MAX_WIRE_EPOCH {
                    return;
                }
                maybe_catch_up_motion(shared, receiver, from, Motion { epoch, seq: motion_seq, cum_dx, cum_dy }, receipt);
            } else if accepts_remote {
                maybe_catch_up_motion(shared, receiver, from, Motion { epoch, seq: motion_seq, cum_dx, cum_dy }, receipt);
            }
            let up = ReleaseEvent::KeyUp { usage };
            let Some((is_focus, focus, sender)) =
                prepare_input(shared, receiver, from, up, hops, down)
            else { return };
            match receiver.on_key(from, usage, down, is_focus, focus.host, hops) {
                ReceiverDirective::InjectLocal => {
                    if can_inject_local(shared) {
                        shared.input_activity.store(true, Ordering::Relaxed);
                        // The user let go of the key here and now, as opposed to a release
                        // Seam made up because the cursor left (those carry no epoch).
                        let by_hand = hops == 0 && epoch != 0 && epoch == focus.epoch && is_focus;
                        if !(shared.shortcuts.in_use()
                            && shortcuts::key(shared, from, usage, down, hops, by_hand))
                        {
                            timed_inject(&shared.inject_latency, "key", || {
                                shared.inject.key(usage, down);
                            });
                        }
                    } else if !down {
                        inject_remote_releases(shared, Some(from), &[ReleaseEvent::KeyUp { usage }], false);
                    }
                }
                ReceiverDirective::Relay { to, hops: next_hops } => {
                    relay_input(
                        shared,
                        to,
                        sender,
                        Message::Key {
                            epoch: if down { focus.epoch } else { 0 },
                            motion_seq: 0,
                            cum_dx: 0.0,
                            cum_dy: 0.0,
                            usage,
                            down,
                            hops: next_hops,
                        },
                    );
                }
                ReceiverDirective::Ignore => {}
            }
        }
        Message::KeyRepeat {
            epoch,
            motion_seq,
            cum_dx,
            cum_dy,
            usage,
            hops,
        } => {
            let Some((is_focus, _, focus_epoch, accepts_remote)) =
                input_context(shared, from, Some(epoch))
            else {
                return;
            };
            if !accepts_remote {
                return;
            }
            if is_focus {
                if !input_epoch_authorized(hops, epoch, focus_epoch) {
                    return;
                }
            } else if epoch >= MAX_WIRE_EPOCH {
                return;
            }
            maybe_catch_up_motion(shared, receiver, from, Motion { epoch, seq: motion_seq, cum_dx, cum_dy }, receipt);
            let (is_focus, focus_host, focus_epoch, _) = current_focus_context(shared, from);
            match receiver.on_key_repeat(from, usage, is_focus, focus_host, hops) {
                ReceiverDirective::InjectLocal => {
                    if can_inject_local(shared) {
                        shared.input_activity.store(true, Ordering::Relaxed);
                        if !(shared.shortcuts.in_use() && shortcuts::key_repeat(shared, from, usage)) {
                            timed_inject(&shared.inject_latency, "key_repeat", || {
                                shared.inject.key_repeat(usage);
                            });
                        }
                    }
                }
                ReceiverDirective::Relay { to, hops: next_hops } => {
                    relay_tcp(
                        shared,
                        to,
                        Message::KeyRepeat {
                            epoch: focus_epoch,
                            motion_seq: 0,
                            cum_dx: 0.0,
                            cum_dy: 0.0,
                            usage,
                            hops: next_hops,
                        },
                    );
                }
                ReceiverDirective::Ignore => {}
            }
        }
        _ => {}
    }
}

#[inline]
fn input_epoch_authorized(hops: u8, epoch: u64, focus_epoch: u64) -> bool {
    if epoch == 0 || epoch >= MAX_WIRE_EPOCH {
        return false;
    }
    if hops == 0 {
        epoch == focus_epoch
    } else {
        epoch == focus_epoch || (focus_epoch > 0 && epoch == focus_epoch - 1)
    }
}

#[allow(clippy::too_many_arguments)]
fn maybe_catch_up_motion(
    shared: &Arc<SharedEngine>,
    receiver: &mut ReceiverTracker,
    from: HostId,
    checkpoint: Motion,
    receipt: Stamp,
) {
    let Motion { epoch, seq: motion_seq, .. } = checkpoint;
    if motion_seq == 0 {
        return;
    }
    let (is_focus, focus_epoch, accepts_remote) = {
        let hot = shared.hot.lock().expect("hot lock");
        (
            hot.session.is_focus(),
            hot.session.focus().epoch,
            !hot.input.blocked() && hot.session.accepts_remote_input(from),
        )
    };
    if !accepts_remote || !is_focus || epoch != focus_epoch {
        return;
    }
    let (step, noop) = receiver.apply_observed(from, checkpoint, focus_epoch);
    if let Some((dx, dy)) = step {
        apply_injected_motion_and_check_crossing(shared, receiver, from, dx, dy, false, (receipt, None));
    } else if noop {
        receipt.into_iter().for_each(|r| r.noop());
    }
}

fn current_focus_context(shared: &Arc<SharedEngine>, from: HostId) -> (bool, HostId, u64, bool) {
    focus_context(&shared.hot.lock().expect("hot lock"), from)
}

/// Only a press from before an emergency has to leave a record of its pending release.
fn input_context(shared: &SharedEngine, from: HostId, press_epoch: Option<u64>) -> Option<(bool, HostId, u64, bool)> {
    let hot = shared.hot.lock().expect("hot lock");
    if press_epoch.is_some_and(|epoch| !hot.session.accepts_press_epoch(epoch)) {
        return None;
    }
    Some(focus_context(&hot, from))
}

fn focus_context(hot: &HotState, from: HostId) -> (bool, HostId, u64, bool) {
    (
        hot.session.is_focus(),
        hot.session.active_host(),
        hot.session.focus().epoch,
        !hot.input.blocked() && hot.session.accepts_remote_input(from),
    )
}

fn prepare_input(
    shared: &Arc<SharedEngine>,
    receiver: &mut ReceiverTracker,
    from: HostId,
    up: ReleaseEvent,
    hops: u8,
    down: bool,
) -> Option<(bool, FocusState, Option<PeerHandle>)> {
    // Keep the exact route used to register a down. The control thread can
    // replace it between this snapshot and the actual send.
    let (here, focus, sender) = {
        let hot = shared.hot.lock().expect("hot lock");
        let focus = hot.session.focus();
        let here = hot.session.local_host();
        let sender = if here != focus.host && down {
            hot.peer_routes.get(&focus.host).map(|(_, s)| s.clone())
        } else {
            None
        };
        (here, focus, sender)
    };
    if down {
        if here != focus.host && !sender.as_ref().is_some_and(|s| receiver.use_relay_link(focus.host, s.conn_id())) {
            receiver.rejected_press(from, up, hops);
            return None;
        }
        match receiver.prepare_press(from, up, hops, here == focus.host, focus.host)? {
            ReceiverDirective::InjectLocal => inject_remote_releases(shared, Some(from), &[up], false),
            ReceiverDirective::Relay { to, hops } => relay_tcp(shared, to, up.into_message(hops)),
            ReceiverDirective::Ignore => {}
        }
    }
    Some((here == focus.host, focus, sender))
}

fn relay_input(shared: &Arc<SharedEngine>, to: HostId, sender: Option<PeerHandle>, message: Message) {
    if let Some(sender) = sender {
        let _ = sender.send(message);
    } else {
        relay_tcp(shared, to, message);
    }
}

fn relay_tcp(shared: &Arc<SharedEngine>, to: HostId, msg: Message) {
    let sender = {
        let hot = shared.hot.lock().expect("hot lock");
        hot.peer_routes.get(&to).map(|(_, s)| s.clone())
    };
    if let Some(s) = sender {
        let _ = s.send(msg);
    }
}

fn blocked_to_edge(b: BlockedEdge) -> Edge {
    match b {
        BlockedEdge::Left => Edge::Left,
        BlockedEdge::Right => Edge::Right,
        BlockedEdge::Top => Edge::Top,
        BlockedEdge::Bottom => Edge::Bottom,
    }
}

#[inline]
fn timed_inject<R>(recorder: &Mutex<RingRecorder>, op: &'static str, f: impl FnOnce() -> R) -> R {
    let t0 = Instant::now();
    let res = f();
    let us = t0.elapsed().as_micros() as u64;
    recorder
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record_us(us);
    if us > SLOW_INJECT_WARN_US {
        tracing::warn!(
            op,
            inject_ms = format_args!("{:.2}", us as f64 / 1000.0),
            "slow OS input injection detected"
        );
    }
    res
}

/// Type and click here what was pressed while the cursor was being asked for.
///
/// The hand may let go before its press is replayed: the cursor is already here then, so the
/// system has taken that release, and the replayed press would stay down for good. A press that
/// nothing in `events` ends and no hand holds any more is therefore ended here. If the hand lets
/// go a moment later, its own release comes after the press, as it should.
fn replay_local(shared: &SharedEngine, events: Vec<PendingLocalEvent>, placed: bool) {
    for (i, event) in events.iter().copied().enumerate() {
        let end = match event {
            PendingLocalEvent::Key { usage, .. } => PendingLocalEvent::Key { usage, down: false },
            PendingLocalEvent::Button { button, .. } => PendingLocalEvent::Button { button, down: false },
            PendingLocalEvent::MoveRel { .. } | PendingLocalEvent::Scroll(_) => event,
        };
        if event == end && matches!(event, PendingLocalEvent::Key { .. } | PendingLocalEvent::Button { .. }) {
            replay_release(shared, event);
            continue;
        }
        if !placed || !can_inject_local(shared) {
            continue;
        }
        inject_pending_local(shared, event);
        if event != end
            && !events[i + 1..].contains(&end)
            && !shared.hot.lock().expect("hot lock").session.holds_local(event)
        {
            replay_release(shared, end);
        }
    }
}

fn replay_release(shared: &SharedEngine, event: PendingLocalEvent) {
    if can_inject_local(shared) {
        inject_pending_local(shared, event);
        return;
    }
    match event {
        PendingLocalEvent::Key { usage, down: false } => inject_releases(shared, &[ReleaseEvent::KeyUp { usage }]),
        PendingLocalEvent::Button { button, down: false } => inject_releases(shared, &[ReleaseEvent::MouseButtonUp { button }]),
        _ => {}
    }
}

fn inject_pending_local(shared: &SharedEngine, event: PendingLocalEvent) {
    let (inject, latency) = (shared.inject.as_ref(), &shared.inject_latency);
    match event {
        PendingLocalEvent::MoveRel { dx, dy } => {
            let at = timed_inject(latency, "replay_move_rel", || inject.move_rel_checked(dx, dy));
            // No captured event follows it, and "back" returns to where the cursor last was.
            shared.hot.lock().expect("hot lock").session.set_last_local_cursor(at.display_id, at.x, at.y);
        }
        PendingLocalEvent::Button { button, down } => {
            timed_inject(latency, "replay_button", || inject.button(button, down));
        }
        PendingLocalEvent::Scroll(ev) => timed_inject(latency, "replay_scroll", || inject.scroll(ev)),
        PendingLocalEvent::Key { usage, down } => {
            timed_inject(latency, "replay_key", || inject.key(usage, down));
        }
    }
}

fn handle_net_event(shared: &Arc<SharedEngine>, event: NetEvent) {
    match event {
        NetEvent::Message { from, message } => {
            #[cfg(test)]
            shared.clipboard.file_drags().record(&message);
            handle_remote_message(shared, from, message)
        }
        NetEvent::Datagram {
            from,
            lane,
            payload,
        } => shared.audio.on_datagram(from, lane, &payload),
        NetEvent::PeerConnected {
            host,
            addr,
            remote_static_pub,
            sender,
        } => handle_peer_connected(shared, host, addr, remote_static_pub, sender),
        NetEvent::PeerDisconnected {
            host_id,
            conn_id,
            reason,
            timed_out,
        } => handle_peer_disconnected(shared, host_id, conn_id, reason, timed_out),
        NetEvent::PeerLinkReplaced { host_id } => handle_peer_link_replaced(shared, host_id),
        NetEvent::SpaceStateUpdated(new_state) => handle_space_state_updated(shared, new_state),
        NetEvent::RemovedFromSpace(_) => handle_removed_from_space(shared),
        // A saved address that does not answer is retried quietly: the peer list already shows
        // that computer as offline. "Connect by IP" reports its own failure as the call's result.
        NetEvent::DialError { unreachable: true, .. } => {}
        NetEvent::DialError { host_id, error, .. } => {
            if let Some((local, remote)) = parse_version_mismatch(&error) {
                report_version_mismatch(shared, local, remote, host_id);
            } else {
                let _ = shared.events_tx.send(EngineEvent::Error(error));
            }
        }
    }
}

fn handle_space_state_updated(shared: &Arc<SharedEngine>, new_state: SpaceState) {
    let (save_snap, computer_joined) = {
        let mut state = shared.state.lock().expect("state lock");
        let local_id = state.local_host.id;
        let Some(sp) = state.config.space.as_mut() else {
            return;
        };
        if sp
            .space_state
            .as_ref()
            .is_some_and(|cur| new_state.version <= cur.version)
        {
            return;
        }
        let is_owner = new_state.owner_id == local_id;
        // On the owner this event is its own admission of a joiner. Joining was open for
        // that computer; it closes now (SEAM-08-24).
        let computer_joined = is_owner
            && shared.start_opts.auto_close_joins
            && new_state.allow_joins
            && sp.space_state.as_ref().is_some_and(|cur| {
                new_state
                    .members
                    .iter()
                    .any(|m| !cur.members.iter().any(|old| old.host_id == m.host_id))
            });
        // A member cannot see the join code change. Once it may have, its copy is not shown
        // any more: a dead code handed to the next computer only fails there.
        if !is_owner
            && sp
                .space_state
                .as_ref()
                .is_some_and(|cur| !member_code_still_current(cur, &new_state))
        {
            sp.code.clear();
        }
        sp.name = new_state.name.clone();
        sp.has_password = new_state.has_password;
        sp.space_state = Some(new_state.clone());

        let member_ids: HashSet<HostId> = new_state.members.iter().map(|m| m.host_id).collect();
        let before = state.topology();
        state.peers.retain(|id, _| member_ids.contains(id));
        state.prune_profiles(&member_ids);
        state.config.known_peers.retain(|kp| member_ids.contains(&kp.id));
        state
            .layout
            .placements
            .retain(|p| p.host == local_id || member_ids.contains(&p.host));
        state.layout.host_locks.retain(|id, _| *id == local_id || member_ids.contains(id));
        if before != state.topology() {
            profiles::reconcile(shared, &mut state, None);
        }
        state.config.layout = Some(state.layout.clone());

        {
            let mut hot = shared.hot.lock().expect("hot lock");
            hot.set_space(&state);
        }
        (state.next_config_snapshot(), computer_joined)
    };

    shared.persister.schedule(save_snap.0, save_snap.1);
    let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
    if computer_joined {
        if let Err(err) = set_allow_joins(shared, false, Some(JoinsAutoClosed::Joined)) {
            tracing::warn!(error = %err, "could not close joining after a computer joined");
        }
    }
}

/// Turn "Allow new computers" on or off on the owner. `auto` says that Seam is closing it by
/// itself and why; the owner is shown that, so a later failed join is not a surprise.
///
/// Closing reaches the network before the disk and whatever the save does; a failed save is
/// still reported. Opening reaches the network only once it is saved: if the save fails, the
/// state goes back to what it was, so the app shows what the network does.
fn set_allow_joins(
    shared: &Arc<SharedEngine>,
    allow: bool,
    auto: Option<JoinsAutoClosed>,
) -> Result<()> {
    let _access = shared.access_change.lock().unwrap_or_else(|e| e.into_inner());
    let (cfg_gen, cfg_snap, net, new_state, before) = {
        let mut state = shared.state.lock().expect("state lock");
        if allow && state.config.new_code_required {
            // The removed computer still knows the old code and password (SEAM-08-25).
            return Err(anyhow!(
                "A computer was removed, so the old join code must not be used again. Create a new join code first."
            ));
        }
        let space = state
            .config
            .space
            .as_mut()
            .ok_or_else(|| anyhow!("Not in a Space"))?;
        if auto.is_some() && !space.space_state.as_ref().is_some_and(|st| st.allow_joins) {
            return Ok(());
        }
        let prev_state = space.space_state.clone();
        let next_state = apply_set_allow_joins(space, allow, &shared.identity)?;
        let before = (
            prev_state,
            state.config.revoked_static_pubs.clone(),
            state.config.joins_closed_by_removal,
            state.joins_opened_at,
            state.joins_auto_closed,
        );
        state.config.joins_closed_by_removal = false;
        state.joins_opened_at = allow.then(Instant::now);
        state.joins_auto_closed = if allow { None } else { auto };
        if allow {
            // Reopening joins is the owner's decision to admit computers again, removed ones
            // included: they need the new code, which only the owner can give them. While
            // joins are closed the denylist stays as it is.
            state.config.revoked_static_pubs.clear();
        }
        let net = state.net.clone();
        let save_snap = state.next_config_snapshot();
        (save_snap.0, save_snap.1, net, next_state, before)
    };
    if !allow {
        if let Some(net) = net {
            net.update_space_state(new_state);
        }
        let saved = shared.persister.save_now(cfg_gen, cfg_snap);
        let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
        return saved;
    }
    if let Err(err) = shared.persister.save_now(cfg_gen, cfg_snap) {
        {
            let mut state = shared.state.lock().expect("state lock");
            // Only this function's own state is taken back; the network never saw it.
            let ours = state
                .config
                .space
                .as_ref()
                .is_some_and(|sp| sp.space_state.as_ref() == Some(&new_state));
            if ours {
                let (prev_state, revoked, closed_by_removal, opened_at, auto_closed) = before;
                if let Some(space) = state.config.space.as_mut() {
                    space.space_state = prev_state;
                }
                state.config.revoked_static_pubs = revoked;
                state.config.joins_closed_by_removal = closed_by_removal;
                state.joins_opened_at = opened_at;
                state.joins_auto_closed = auto_closed;
            }
        }
        let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
        return Err(err);
    }
    if let Some(net) = net {
        net.set_revoked_static_pubs(std::iter::empty());
        net.update_space_state(new_state);
    }
    let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
    Ok(())
}

/// Close joining on the owner once it has been open for `joins_open_for` (SEAM-08-24).
fn close_joins_after_deadline(shared: &Arc<SharedEngine>) {
    if !shared.start_opts.auto_close_joins {
        return;
    }
    let expired = {
        let mut state = shared.state.lock().expect("state lock");
        let local_id = state.local_host.id;
        let open = state
            .config
            .space
            .as_ref()
            .and_then(|sp| sp.space_state.as_ref())
            .is_some_and(|st| st.owner_id == local_id && st.allow_joins);
        if !open {
            state.joins_opened_at = None;
            return;
        }
        // Joining that was already open when Seam started counts from the start.
        let opened = *state.joins_opened_at.get_or_insert_with(Instant::now);
        opened.elapsed() >= shared.start_opts.joins_open_for
    };
    if expired {
        if let Err(err) = set_allow_joins(shared, false, Some(JoinsAutoClosed::Timeout)) {
            tracing::warn!(error = %err, "could not close joining after its time ran out");
        }
    }
}

fn handle_removed_from_space(shared: &Arc<SharedEngine>) {
    tracing::warn!("this computer was removed from the Space by the owner; leaving Space");
    release_all_receiver_inputs(shared);
    shared.audio.on_space_stopped();
    shared.clipboard.on_space_stopped();

    let (old_net, old_task, cfg_gen, cfg_snap, effects) = {
        let mut state = shared.state.lock().expect("state lock");
        let old_task = state.net_task.take();
        let old_net = state.net.take();
        state.peers.clear();
        state.manual_addrs.clear();
        let mut fresh_layout =
            auto_layout(std::slice::from_ref(&state.local_host), state.local_host.id);
        fresh_layout.version = 0;
        state.layout = fresh_layout.clone();
        let fresh_options = SpaceOptions::new(
            0,
            state.local_host.id,
            state.config.options.combine_devices,
            state.config.options.modifier_layout,
        );
        state.space_options = fresh_options;
        state.config.space = None;
        state.reset_profiles();
        state.config.pending_notice = Some(EngineNotice::Removed);
        state.config.known_peers.clear();
        state.config.layout = Some(fresh_layout);
        state.config.space_options = Some(fresh_options);
        let save_snap = state.next_config_snapshot();

        let mut hot = shared.hot.lock().expect("hot lock");
        hot.peer_routes.clear();
        hot.input.reset_space();
        hot.deferred_focus = None;
        hot.set_space(&state);
        let prev_focus = hot.session.focus();
        let prev_grabbed = hot.session.is_grabbed();
        let actions = hot.session.leave_space();
        let effects = if actions.is_empty() {
            None
        } else {
            Some(resolve_focus_actions_traced(
                &mut hot,
                "removed_from_space",
                prev_focus,
                prev_grabbed,
                "removed from space by peer",
                actions,
            ))
        };
        (old_net, old_task, save_snap.0, save_snap.1, effects)
    };

    if let Some(effects) = effects {
        effects.execute(shared);
    }
    if let Some(net) = old_net {
        // Shut down off-thread if needed? NetNode::shutdown joins UDP threads synchronously and is
        // safe from control_rt worker threads (not seam-net-io).
        net.shutdown();
    }
    seam_platform::set_high_timer_resolution(false);
    if let Err(err) = shared.persister.save_now(cfg_gen, cfg_snap) {
        tracing::warn!(error = %err, "failed to save config after removal from Space");
    }
    let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
    // Abort our own net_task handle last (after emitting SnapshotChanged and persisting config).
    if let Some(task) = old_task {
        task.abort();
    }
}

fn handle_remote_message(shared: &Arc<SharedEngine>, from: HostId, message: Message) {
    match message {
        // Focus/input messages normally arrive via the fast-path `seam-inject` queue; forward
        // there as a safety fallback if any arrive on the control channel.
        msg @ (Message::Availability { .. }
        | Message::Focus { .. }
        | Message::FocusGrant { .. }
        | Message::FocusTake { .. }
        | Message::ReleaseAll
        | Message::Motion(_)
        | Message::MouseButton { .. }
        | Message::Scroll { .. }
        | Message::Key { .. }
        | Message::KeyRepeat { .. }
        | Message::FileDragStart { .. }) => {
            enqueue_inject(&shared.inject_tx, InjectJob::Message { from, message: msg, receipt: None });
        }
        Message::Displays { displays } => {
            let displays = sanitize_remote_displays(displays);
            let save_snap = {
                let mut state = shared.state.lock().expect("state lock");
                let before = state.topology();
                let Some(peer) = state.peers.get_mut(&from).filter(|p| p.online) else {
                    return;
                };
                // The corresponding versioned Layout carries the canvas positions. A delayed
                // inventory alone must not undo a newer Apply.
                peer.host.displays = displays.clone();
                shared.hot.lock().expect("hot lock").peer_displays.insert(from, displays);
                if before != state.topology() {
                    profiles::reconcile(shared, &mut state, Some(from));
                } else {
                    state.confirm_profile();
                }
                snapshot_peers_and_layout(shared, &mut state)
            };

            shared.persister.schedule(save_snap.0, save_snap.1);
            let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
        }
        Message::TopologyLayout { profile, update } => profiles::receive(shared, profile, update),
        Message::Layout(incoming) => {
            if incoming.version == 0
                || incoming.version >= MAX_WIRE_VERSION
                || incoming.updated_by.is_nil()
            {
                tracing::warn!(
                    %from,
                    version = incoming.version,
                    "ignoring layout with out-of-range version or nil updated_by"
                );
                return;
            }
            let report = validate_layout(&incoming);
            if !report.is_valid() {
                tracing::warn!(%from, errors = ?report.errors, "ignoring invalid layout from peer");
                return;
            }

            let incoming_version = incoming.version;
            let save_snap = {
                let mut state = shared.state.lock().expect("state lock");
                if let Some(space_state) = state
                    .config
                    .space
                    .as_ref()
                    .and_then(|s| s.space_state.as_ref())
                {
                    let local_id = state.local_host.id;
                    let all_known = incoming.placements.iter().all(|p| {
                        p.host == local_id
                            || space_state.members.iter().any(|m| m.host_id == p.host)
                    });
                    let locks_known = incoming.host_locks.keys().all(|id| *id == local_id
                        || space_state.members.iter().any(|m| m.host_id == *id));
                    if !all_known || !locks_known {
                        tracing::warn!(
                            %from,
                            "ignoring layout containing placement for non-member host"
                        );
                        return;
                    }
                }
                if !wire_counter_valid(
                    incoming.version,
                    state.max_known_layout_version(),
                    MAX_WIRE_VERSION,
                ) {
                    tracing::warn!(
                        %from,
                        version = incoming.version,
                        local_version = state.max_known_layout_version(),
                        "ignoring layout with excessive version jump"
                    );
                    return;
                }
                if !layout_precedes(&incoming, &state.layout) {
                    return;
                }
                let local_id = state.local_host.id;
                // Ignore a delayed Apply from a previous inventory. Its saved
                // profile can still be received independently for a later restore.
                if state.topology().len() != incoming.placements.len()
                    || !state.online_hosts().iter().all(|h| host_display_set_matches(&incoming, h)) {
                    return;
                }
                let apply_result = apply_local_arrangement(shared, &mut state, &incoming);
                let mut next = incoming.clone();
                // Local lock_arrangement is authoritative; remote host_locks is UI-only info.
                if next.is_host_locked(local_id) != state.config.local_lock_arrangement {
                    next.set_host_locked(local_id, state.config.local_lock_arrangement);
                }
                if !host_relative_arrangement_matches(&next, &state.local_host) {
                    profiles::refresh_host(&mut next, &state.local_host);
                }
                next = profiles::live_layout(&state, next, None);
                let rebroadcast = next.placements != incoming.placements;
                if rebroadcast {
                    next.version = state.next_layout_version(next.version);
                    next.updated_by = local_id;
                }
                state.pending_profile = None;
                state.layout = next.clone();
                state.config.layout = Some(next.clone());
                let save_snap = state.next_config_snapshot();

                if let Some(net) = state.net.as_ref() {
                    if let Err(err) = &apply_result {
                        net.broadcast(&Message::LayoutApplyError {
                            layout_version: incoming_version,
                            host: local_id,
                            message: err.to_string(),
                        });
                    }
                    if rebroadcast {
                        net.broadcast(&Message::Layout(next));
                    }
                }

                let mut hot_guard = shared.hot.lock().expect("hot lock");
                hot_guard.set_space(&state);
                if let Err(err) = apply_result {
                    let _ = shared.events_tx.send(EngineEvent::LayoutApplyError {
                        layout_version: incoming_version,
                        host: local_id,
                        message: err.to_string(),
                    });
                }
                save_snap
            };
            shared.persister.schedule(save_snap.0, save_snap.1);
            let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
        }
        Message::SpaceOptions(incoming) => {
            if incoming.version == 0
                || incoming.version >= MAX_WIRE_VERSION
                || incoming.updated_by.is_nil()
            {
                tracing::warn!(
                    %from,
                    version = incoming.version,
                    "ignoring SpaceOptions with out-of-range version or nil updated_by"
                );
                return;
            }
            let (save_snap, audio_redirect_notice) = {
                let mut state = shared.state.lock().expect("state lock");
                if !wire_counter_valid(
                    incoming.version,
                    state.space_options.version,
                    MAX_WIRE_VERSION,
                ) {
                    tracing::warn!(
                        %from,
                        version = incoming.version,
                        local_version = state.space_options.version,
                        "ignoring SpaceOptions with excessive version jump"
                    );
                    return;
                }
                if let Some(sink) = incoming.audio_output_host {
                    if !state.config.space.as_ref().and_then(|s| s.space_state.as_ref())
                        .is_some_and(|s| s.members.iter().any(|m| m.host_id == sink))
                    {
                        return;
                    }
                }
                if !space_options_precedes(&incoming, &state.space_options) {
                    return;
                }

                let prev_output = state.space_options.audio_output_host;
                let local_id = state.local_host.id;
                let send_enabled = state.config.options.audio_send_enabled;
                let audio_redirect_notice = if incoming.audio_output_host != prev_output {
                    match incoming.audio_output_host {
                        Some(sink) if sink != local_id && send_enabled => {
                            tracing::info!(
                                %from,
                                %sink,
                                "remote peer redirected audio output; this host is now sending audio"
                            );
                            state.audio_redirected_by = Some(from);
                            Some(
                                "Audio output was switched by another computer; this computer is now sending system audio."
                                    .to_string(),
                            )
                        }
                        _ => {
                            state.audio_redirected_by = None;
                            None
                        }
                    }
                } else {
                    None
                };

                state.space_options = incoming;
                shared.audio.set_output_host(incoming.audio_output_host);
                state.config.space_options = Some(incoming);
                state.config.options.combine_devices = incoming.combine_devices;
                state.config.options.modifier_layout = incoming.modifier_layout;
                let corner_deadzone = f64::from(state.config.options.corner_deadzone);
                let save_snap = state.next_config_snapshot();

                {
                    let mut hot = shared.hot.lock().expect("hot lock");
                    hot.session.set_options(
                        incoming.combine_devices,
                        incoming.modifier_layout,
                        corner_deadzone,
                    );
                }
                (save_snap, audio_redirect_notice)
            };

            shared.audio.reconcile();
            shared.persister.schedule(save_snap.0, save_snap.1);
            // No error toast: the owner switching the output on another computer is the normal
            // case. `Snapshot::audio_redirected_by` lets the UI show it quietly.
            let _ = audio_redirect_notice;
            let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
        }
        msg @ (Message::ClipboardBulkEndpoint { .. }
        | Message::ClipboardOffer(_)
        | Message::ClipboardFileUnavailable { .. }
        | Message::ClipboardFileOffer { .. }
        | Message::ClipboardFileRequest { .. }
        | Message::ClipboardCancel { .. }
        | Message::FileDragOffer { .. }
        | Message::FileDragPicture { .. }
        | Message::FileDragNote { .. }) => {
            shared.clipboard.on_message(from, msg);
        }
        Message::LayoutApplyError {
            layout_version,
            host,
            message,
        } => {
            if host != from {
                return;
            }
            let peer_name = {
                let mut state = shared.state.lock().expect("state lock");
                if state.pending_profile.as_ref().is_some_and(|p| p.layout.version == layout_version) {
                    state.pending_profile = None;
                }
                state
                    .peers
                    .get(&host)
                    .map(|p| p.host.name.clone())
                    .unwrap_or_else(|| host.to_string())
            };
            let safe_message = sanitize_remote_error_message(&message);
            let _ = shared
                .events_tx
                .send(EngineEvent::LayoutApplyError {
                    host,
                    layout_version,
                    message: format!("{peer_name}: {safe_message}"),
                });
        }
        Message::Clipboard { text: _ } => {
            tracing::trace!(%from, "ignoring legacy Clipboard message");
        }
        _ => {}
    }
}

fn handle_peer_connected(
    shared: &Arc<SharedEngine>,
    mut host: HostInfo,
    addr: SocketAddr,
    remote_static_pub: [u8; 32],
    sender: PeerHandle,
) {
    host.displays = sanitize_remote_displays(host.displays);
    let (layout_to_send, space_options_to_send, focus_to_send, save_snap) = {
        let mut state = shared.state.lock().expect("state lock");
        let peer_id = host.id;
        let peer_os = host.os;

        let newer_in_state = state
            .peers
            .get(&peer_id)
            .and_then(|p| p.sender.as_ref())
            .is_some_and(|s| s.conn_id() > sender.conn_id());
        let newer_in_hot = {
            let hot = shared.hot.lock().expect("hot lock");
            hot.peer_routes
                .get(&peer_id)
                .is_some_and(|(_, s)| s.conn_id() > sender.conn_id())
        };
        if newer_in_state || newer_in_hot {
            tracing::debug!(
                %peer_id,
                stale_conn_id = sender.conn_id(),
                "ignoring stale PeerConnected superseded by newer connection"
            );
            return;
        }

        let before = state.topology();
        state.peers.insert(
            peer_id,
            PeerRecord {
                slow_channel: Default::default(),
                sleep_disconnect: None,
                host: host.clone(),
                online: true,
                sender: Some(sender.clone()),
                address: Some(addr.ip()),
                compat: None,
            },
        );

        let layout_bumped = before != state.topology()
            || (state.layout.is_host_locked(peer_id)
                && !host_relative_arrangement_matches(&state.layout, &host));
        if layout_bumped {
            profiles::reconcile(shared, &mut state, Some(peer_id));
        }
        state.send_profiles(&sender);
        let save_snap = snapshot_peers_and_layout(shared, &mut state);

        let current_focus = {
            let mut hot = shared.hot.lock().expect("hot lock");
            hot.connect_route(peer_id, peer_os, sender.clone());
            hot.peer_displays.insert(peer_id, host.displays.clone());
            hot.set_space(&state);
            let report = hot.input.message();
            let _ = sender.send(report);
            hot.session.focus()
        };
        // The handshake named the monitors of the moment it began. One that came or went since
        // then was told to the computers connected at that time, and not to this one, which would
        // refuse every layout with the new monitors. Under the lock: the next change is told
        // under it too, and must come after this.
        let _ = sender.send(Message::Displays { displays: state.local_host.displays.clone() });

        let space_opts = state.space_options;
        let layout_opt = if layout_bumped {
            state.publish_topology();
            None
        } else {
            Some(state.layout.clone())
        };
        (layout_opt, space_opts, current_focus, save_snap)
    };

    shared.persister.schedule(save_snap.0, save_snap.1);
    seam_platform::set_high_timer_resolution(true);
    // Sync Focus immediately on high-priority channel so newly joining peers enter forward mode
    // right away, alongside Layout and SpaceOptions.
    let _ = sender.send(Message::Focus {
        driver: focus_to_send.driver,
        host: focus_to_send.host,
        epoch: focus_to_send.epoch,
    });
    if let Some(layout) = layout_to_send {
        let _ = sender.send(Message::Layout(layout));
    }
    let _ = sender.send(Message::SpaceOptions(space_options_to_send));
    profiles::hand_off_headless_focus(shared);
    shared
        .clipboard
        .register_peer(host.id, addr, Some(remote_static_pub), Some(sender.clone()));
    shared
        .audio
        .on_peer_connected(host.id, host.name.clone(), sender);

    let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
}

/// Inject the releases of what a peer held here, and send on the releases of what was
/// relayed for it to another computer.
fn release_for_peer(
    shared: &Arc<SharedEngine>,
    peer: HostId,
    (local_releases, relayed_releases): (Vec<ReleaseEvent>, Vec<(HostId, ReleaseEvent)>),
    everything: bool,
) {
    inject_remote_releases(shared, Some(peer), &local_releases, everything);
    if relayed_releases.is_empty() {
        return;
    }
    let sends: Vec<(PeerHandle, Message)> = {
        let hot = shared.hot.lock().expect("hot lock");
        relayed_releases
            .into_iter()
            .filter_map(|(target, rel)| {
                hot.peer_routes.get(&target).map(|(_, s)| (s.clone(), rel.into_message(1)))
            })
            .collect()
    };
    for (sender, msg) in sends {
        let _ = sender.send(msg);
    }
}

fn handle_peer_disconnected(
    shared: &Arc<SharedEngine>,
    host_id: HostId,
    conn_id: u64,
    reason: String,
    timed_out: bool,
) {
    // Note: receiver-side held/relayed inputs for `host_id` were already queued for immediate
    // release on `seam-inject` via `NetInputEvent::ConnectionLost` inside `NetNode::teardown_peer`.
    // Guard against cross-runtime races where a peer reconnects on `seam-inject` before
    // `control_rt` drains the old connection's `PeerDisconnected` event.
    let disconnected = {
        let mut state = shared.state.lock().expect("state lock");
        let stale_in_state = state
            .peers
            .get(&host_id)
            .and_then(|p| p.sender.as_ref())
            .is_some_and(|s| s.conn_id() != conn_id);
        let stale_in_hot = {
            let hot = shared.hot.lock().expect("hot lock");
            hot.peer_routes
                .get(&host_id)
                .is_some_and(|(_, s)| s.conn_id() != conn_id)
        };
        if stale_in_state || stale_in_hot {
            tracing::debug!(
                %host_id,
                stale_conn_id = conn_id,
                %reason,
                "ignoring stale PeerDisconnected for already-replaced connection"
            );
            None
        } else {
            let before = state.topology();
            let sleep_disconnect = shared.hot.lock().expect("hot lock").input.sleep_disconnect(host_id, timed_out);
            let peer_name = if let Some(peer) = state.peers.get_mut(&host_id) {
                peer.online = false;
                peer.slow_channel = Default::default();
                peer.sleep_disconnect = sleep_disconnect;
                peer.sender = None;
                peer.address = None;
                peer.host.name.clone()
            } else {
                host_id.to_string()
            };

            if before != state.topology() {
                profiles::reconcile(shared, &mut state, Some(host_id));
                state.publish_topology();
                let snap = snapshot_peers_and_layout(shared, &mut state);
                shared.persister.schedule(snap.0, snap.1);
            }
            let online_ids = online_peer_ids(&state.peers);
            let any_online = !online_ids.is_empty();
            let effects = {
                let mut hot = shared.hot.lock().expect("hot lock");
                hot.peer_routes.remove(&host_id);
                if hot.deferred_focus.is_some_and(|f| f.host == host_id) {
                    hot.deferred_focus = None;
                }
                hot.set_space(&state);
                let prev_focus = hot.session.focus();
                let prev_grabbed = hot.session.is_grabbed();
                let actions = hot.lost_route(host_id, timed_out);
                if actions.is_empty() {
                    None
                } else {
                    Some(resolve_focus_actions_traced(
                        &mut hot,
                        "timeout_or_disconnect",
                        prev_focus,
                        prev_grabbed,
                        &reason,
                        actions,
                    ))
                }
            };

            Some((peer_name, any_online, effects))
        }
    };

    let Some((peer_name, any_online, effects)) = disconnected else {
        return;
    };

    tracing::info!(%host_id, conn_id, %reason, "peer disconnected");
    shared.audio.on_peer_disconnected(host_id);
    shared.clipboard.on_peer_disconnected(host_id);

    if !any_online {
        seam_platform::set_high_timer_resolution(false);
    }

    if let Some(effects) = effects {
        effects.execute(shared);
    }

    let _ = shared
        .events_tx
        .send(EngineEvent::PeerDisconnected { name: peer_name });
    profiles::hand_off_headless_focus(shared);
    let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
}

fn handle_peer_link_replaced(shared: &Arc<SharedEngine>, host_id: HostId) {
    tracing::debug!(%host_id, "peer connection replaced; old link torn down cleanly");
    // Receiver-side held inputs from the replaced link were already released via `ConnectionLost`,
    // and the replacement link immediately emits `Connected` + `PeerConnected` to re-sync Focus.
    let _ = shared;
}

fn handle_displays_changed(shared: &Arc<SharedEngine>) {
    let save_snap = {
        let mut state = shared.state.lock().expect("state lock");
        if shared.hot.lock().expect("hot lock").input.display_asleep() { return; }
        let new_displays = shared.displays.list();
        if state.local_host.displays == new_displays
            && host_relative_arrangement_matches(&state.layout, &state.local_host)
        {
            profiles::clamp_cursor(shared, &new_displays);
            return;
        }
        let before = state.topology();
        state.local_host.displays = new_displays.clone();
        let local_host = state.local_host.clone();

        if let Some(net) = state.net.as_ref() {
            net.update_local_host(local_host.clone());
            net.broadcast(&Message::Displays {
                displays: new_displays.clone(),
            });
        }
        if before != state.topology() {
            profiles::reconcile(shared, &mut state, Some(local_host.id));
            state.publish_topology();
        } else {
            let mut next = state.layout.clone();
            sync_host_displays(&mut next, &local_host);
            state.layout = profiles::live_layout(&state, next, Some(local_host.id));
            state.layout.version = state.next_layout_version(state.layout.version);
            state.layout.updated_by = local_host.id;
            if let Some(net) = state.net.as_ref() {
                net.broadcast(&Message::Layout(state.layout.clone()));
            }
        }
        let save_snap = snapshot_peers_and_layout(shared, &mut state);

        {
            let mut hot = shared.hot.lock().expect("hot lock");
            hot.local_displays = state.local_host.displays.clone();
            hot.set_space(&state);
        }
        shared.focus_cue.screens(&state.local_host.displays);
        profiles::clamp_cursor(shared, &state.local_host.displays);
        save_snap
    };

    profiles::hand_off_headless_focus(shared);
    shared.persister.schedule(save_snap.0, save_snap.1);
    let _ = shared.events_tx.send(EngineEvent::SnapshotChanged);
}

fn release_all_receiver_inputs(shared: &Arc<SharedEngine>) {
    let (ack_tx, ack_rx) = flume::bounded(1);
    if shared
        .inject_tx
        .send(InjectJob::ReleaseAllLocal { ack: ack_tx })
        .is_ok()
    {
        let _ = ack_rx.recv_timeout(Duration::from_secs(1));
    }
}

fn restore_inputs(shared: &SharedEngine) {
    if !shared.accessibility_granted.load(Ordering::Acquire) { return; }
    shared.inject.retry_pending_releases();
    let pending = std::mem::take(&mut *shared.deferred_releases.lock().expect("release lock"));
    for release in pending { inject_releases(shared, &[release]); }
}

/// Inject the releases of what another computer held here. With shortcut translation the keys
/// that are down for it are not the keys that arrived, so the releases are translated first.
/// `from`: whose keys, `None` for everyone's. `everything`: that is all they held.
fn inject_remote_releases(
    shared: &SharedEngine,
    from: Option<HostId>,
    releases: &[ReleaseEvent],
    everything: bool,
) {
    if shared.shortcuts.in_use() {
        let translated = shortcuts::translate_releases(shared, from, releases, everything);
        inject_releases(shared, &translated);
    } else {
        inject_releases(shared, releases);
    }
}

fn inject_releases(shared: &SharedEngine, releases: &[ReleaseEvent]) {
    if !shared.accessibility_granted.load(Ordering::Acquire) {
        shared.deferred_releases.lock().expect("release lock").extend(releases);
        return;
    }
    for rel in releases {
        match *rel {
            ReleaseEvent::MouseButtonUp { button } => {
                timed_inject(&shared.inject_latency, "release_button", || {
                    shared.inject.button(button, false);
                });
            }
            ReleaseEvent::KeyUp { usage } => {
                timed_inject(&shared.inject_latency, "release_key", || {
                    shared.inject.key(usage, false);
                });
            }
        }
    }
}

/// Maximum printable characters retained from a peer's `LayoutApplyError.message`.
const MAX_REMOTE_ERROR_CHARS: usize = 160;

fn sanitize_remote_error_message(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_space = true;
    let mut count = 0usize;
    for ch in raw.chars() {
        if ch.is_control() {
            if matches!(ch, '\n' | '\r' | '\t') && !prev_space && count < MAX_REMOTE_ERROR_CHARS {
                out.push(' ');
                prev_space = true;
                count += 1;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space && count < MAX_REMOTE_ERROR_CHARS {
                out.push(' ');
                prev_space = true;
                count += 1;
            }
            continue;
        }
        if count >= MAX_REMOTE_ERROR_CHARS {
            break;
        }
        out.push(ch);
        prev_space = false;
        count += 1;
    }
    let trimmed = out.trim_end();
    if trimmed.is_empty() {
        "Could not apply display arrangement".to_string()
    } else {
        trimmed.to_string()
    }
}

fn online_peer_ids(peers: &HashMap<HostId, PeerRecord>) -> HashSet<HostId> {
    peers
        .iter()
        .filter_map(|(&id, rec)| rec.online.then_some(id))
        .collect()
}

fn parse_version_mismatch(error: &str) -> Option<(u16, u16)> {
    let versions = error.strip_prefix("protocol version mismatch (local=")?.strip_suffix(')')?;
    let (local, remote) = versions.split_once(", remote=")?;
    Some((local.parse().ok()?, remote.parse().ok()?))
}

fn report_version_mismatch(
    shared: &Arc<SharedEngine>,
    local: u16,
    remote: u16,
    host_id: Option<HostId>,
) -> String {
    let host_id = host_id.and_then(|id| {
        let mut state = shared.state.lock().expect("state lock");
        let space = state.config.space.as_ref()?.space_state.as_ref()?;
        let member = space.members.iter().find(|m| m.host_id == id)?;
        let host = HostInfo {
            id,
            name: member.name.clone(),
            os: member.os,
            displays: Vec::new(),
        };
        let peer = state.peers.entry(id).or_insert(PeerRecord {
            slow_channel: Default::default(),
            sleep_disconnect: None,
            host,
            online: false,
            sender: None,
            address: None,
            compat: None,
        });
        if peer.online {
            return None;
        }
        peer.compat = Some(if remote < local {
            PeerCompatibility::Older
        } else {
            PeerCompatibility::Newer
        });
        Some(id)
    });
    let message = protocol_version_mismatch_message(local, remote);
    let _ = shared.events_tx.send(EngineEvent::VersionMismatch {
        local,
        remote,
        host_id,
        message: message.clone(),
    });
    message
}

/// Apply only this host's changed relative origins. Holding the control-state lock through
/// readback keeps a display notification or a competing layout from committing stale geometry.
fn apply_local_arrangement(
    shared: &SharedEngine,
    state: &mut EngineState,
    layout: &Layout,
) -> Result<()> {
    let host = &state.local_host;
    if host_relative_arrangement_matches(layout, host) {
        return Ok(());
    }
    let relative = host_relative_positions(layout, host)
        .ok_or_else(|| anyhow!("Displays changed on {} — review and Apply again", host.name))?;
    if state.config.local_lock_arrangement {
        return Err(anyhow!("Display arrangement is locked on {}", host.name));
    }
    let positions: Vec<_> = relative
        .into_iter()
        .map(|(display_id, local_x, local_y)| DisplayPosition {
            display_id,
            local_x,
            local_y,
        })
        .collect();
    let result = shared.displays.apply_arrangement(&positions);
    let actual = shared.displays.list();
    if state.local_host.displays != actual {
        state.local_host.displays = actual.clone();
        shared.hot.lock().expect("hot lock").local_displays = actual.clone();
        shared.focus_cue.screens(&actual);
        profiles::clamp_cursor(shared, &actual);
        if let Some(net) = state.net.as_ref() {
            net.update_local_host(state.local_host.clone());
            net.broadcast(&Message::Displays { displays: actual });
        }
    }
    result.map_err(|err| anyhow!("OS rejected display arrangement: {err}"))
}

fn snapshot_peers_and_layout(shared: &SharedEngine, state: &mut EngineState) -> (u64, Config) {
    shared.peer_platforms_dirty.store(false, Ordering::Release);
    let platforms = shared.peer_platforms.lock().map(|p| p.clone()).unwrap_or_default();
    state.config.known_peers = state
        .peers
        .values()
        .map(|p| KnownPeer {
            id: p.host.id,
            name: p.host.name.clone(),
            os: p.host.os,
            platform: platforms.get(&p.host.id).copied(),
            displays: p.host.displays.clone(),
        })
        .collect();
    state.config.layout = Some(state.layout.clone());
    state.next_config_snapshot()
}

/// Build an offline [`Snapshot`] directly from persisted `config.json` (used by `seam-cli status`
/// without installing global OS input hooks).
pub fn snapshot_from_config(config_dir: &Path) -> Result<Snapshot> {
    let mut config = Config::load_or_create(config_dir, None, None)?;
    if migrate_legacy_space(&mut config) {
        let _ = config.save(config_dir);
    }
    let local_host = HostInfo {
        id: config.host_id,
        name: config.host_name.clone(),
        os: current_os(),
        displays: Vec::new(),
    };
    let layout = config
        .layout
        .clone()
        .unwrap_or_else(|| Layout::new(0, config.host_id, Vec::new()));

    let mut peers: Vec<PeerSnapshot> = config
        .known_peers
        .iter()
        .map(|kp| PeerSnapshot {
            id: kp.id,
            name: kp.name.clone(),
            os: kp.platform.unwrap_or(Platform::from_wire(kp.os)),
            online: false,
            input_status: InputAvailability::Available,
            latency_ms: None,
            link: None,
            link_hint: None,
            slow_channel: None,
            address: None,
            compat: None,
            displays: kp.displays.clone(),
            lock_arrangement: layout.is_host_locked(kp.id),
        })
        .collect();
    peers.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });

    let empty_online = HashSet::new();
    let mut space = config
        .space
        .as_ref()
        .and_then(|sp| build_space_snapshot(sp, config.host_id, &empty_online));
    if let Some(space) = space.as_mut() {
        // The signed list holds the wire value; a Linux member is `Windows` there. As in
        // `Engine::snapshot`, say what is remembered of each computer instead.
        for member in &mut space.members {
            if member.host_id == config.host_id {
                member.os = current_platform();
            } else if let Some(platform) =
                config.known_peers.iter().find(|kp| kp.id == member.host_id).and_then(|kp| kp.platform)
            {
                member.os = platform;
            }
        }
    }

    let mut local = LocalHostSnapshot::from(&local_host);
    local.os = current_platform();
    local.lock_arrangement = config.local_lock_arrangement;

    let audio_output_host = config.space_options.and_then(|o| o.audio_output_host);
    let audio_send_enabled = config.options.audio_send_enabled;
    let joins_closed_by_removal =
        config.joins_closed_by_removal && space.as_ref().is_some_and(|s| !s.allow_joins);
    let code_advice = code_advice(&config);
    Ok(Snapshot {
        local,
        space,
        peers,
        layout,
        arrangement_notice: None,
        active_host: config.host_id,
        permissions: PermissionsSnapshot::from(seam_platform::permissions()),
        options: config.options,
        transfers: Vec::new(),
        notice: config.pending_notice,
        hints: seam_net::detect_network_hints(),
        joins_closed_by_removal,
        joins_auto_closed: None,
        code_advice,
        audio_redirected_by: None,
        network_error: None,
        stay: None,
        jump_order: Vec::new(),
        audio: AudioSnapshot {
            output_host: audio_output_host,
            send_enabled: audio_send_enabled,
            ..AudioSnapshot::default()
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crossing_record_return_jump_never_changes_focus_or_injection() {
        fn play(mode: u8) -> (Vec<FocusState>, Vec<crate::mock::InjectedEvent>, u64) {
            let local = HostId::from_u128(1);
            let peer = HostId::from_u128(2);
            let display = DisplayInfo {
                id: 1, name: String::new(), local_x: 0, local_y: 0,
                width: 1440, height: 900, scale: 1.0, primary: true,
            };
            let (cursor, backend) = crate::mock::MockPlatform::with_os(Os::MacOs, vec![display]);
            let dir = std::env::temp_dir().join(format!("seam-observe-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let opts = EngineStartOptions {
                enable_mdns: false, host_id: Some(local),
                stepped: Some(Arc::new(AtomicU64::new(10_000))), ..Default::default()
            };
            let engine = Engine::start_with_backend(dir.clone(), backend, opts).unwrap();
            engine.return_fix_parts(0);
            let shared = &engine.shared;
            let (sender, _far) = PeerHandle::unconnected(peer, 1, Os::Windows);
            let mut decisions = Vec::new();
            {
                let mut hot = shared.hot.lock().unwrap();
                hot.crossings = crate::crossing_diagnostics::Recorder::for_test(mode);
                let _ = hot.session.enter_space_as_creator();
                hot.peer_routes.insert(peer, (Os::Windows, sender));
                hot.effective_layout = Layout::new(1, local, vec![
                    seam_proto::Placement { host: local, display_id: 1, gx: 0, gy: 0, w: 1440, h: 900 },
                    seam_proto::Placement { host: peer, display_id: 2, gx: 1440, gy: 0, w: 1440, h: 900 },
                ]);
            }
            let movement = |x, dx| cursor.emit(CapturedEvent::Move { x, y: 450.0, dx, dy: 0.0 });
            assert!(!movement(1435.0, 4.0));
            assert!(movement(1439.0, 6.0));
            let effects = {
                let mut hot = shared.hot.lock().unwrap();
                let before = hot.session.focus();
                assert_eq!(before.host, peer);
                decisions.push(before);
                let focus = FocusState::new(local, before.epoch + 1);
                let actions = hot.session.on_focus_grant_at(focus, 1, 1439.0, 450.0, 10_000);
                hot.session.note_grant_sender(peer, 10_000);
                let hot = &mut *hot;
                hot.crossings.grant(focus, (peer, Some(1)), true, &hot.local_displays, &hot.effective_layout,
                    (1, 1439.0, 450.0));
                hot.crossings.test_start_ms(10_000);
                decisions.push(hot.session.focus());
                resolve_focus_actions_traced(hot, "grant", before, true, "test", actions)
            };
            let filter = std::sync::Mutex::new(seam_platform::warp::ParkWarpFilter::new());
            filter.lock().unwrap().note_warp(Some((30., 90.)), (50., 90.), 0);
            if mode != 0 {
                seam_platform::warp::crossing::note_release(&filter);
            }
            assert_eq!(filter.lock().unwrap().pending_jump(), Some((20., 0.)));
            assert!(effects.execute_on_inject_thread(shared));
            assert!(!cursor.emit(CapturedEvent::ReturnJump));
            let fields = shared.hot.lock().unwrap().crossings.test_fields();
            if mode != 0 {
                let (row, reports) = fields.unwrap();
                assert_eq!((reports, row[25], row[26]), (1, 1, 0));
                let hot = shared.hot.lock().unwrap();
                assert_eq!(hot.session.last_local_cursor(), (1, 1439., 450.));
                assert!(hot.session.entry_guard_armed());
            }
            for down in [true, false] {
                cursor.emit(CapturedEvent::Key { usage: 4, down });
                assert_eq!(shared.hot.lock().unwrap().crossings.test_fields(), fields);
            }
            let mut receiver = ReceiverTracker::default();
            apply_injected_motion_and_check_crossing(shared, &mut receiver, peer, -9.0, 0.0, true, (None, None));
            assert!(movement(1439.0, 1.0));
            {
                let hot = shared.hot.lock().unwrap();
                decisions.push(hot.session.focus());
                assert_eq!(decisions[2].host, peer);
                hot.crossings.check_test_result(mode);
            }
            let result = (decisions, cursor.injected(), cursor.grab_true_calls());
            assert!(result.1.iter().any(|ev| matches!(ev, crate::mock::InjectedEvent::MoveAbs { .. })));
            assert!(result.1.iter().any(|ev| matches!(ev, crate::mock::InjectedEvent::MoveRel { .. })));
            engine.shutdown();
            std::fs::remove_dir_all(dir).unwrap();
            result
        }
        let off = play(0);
        assert_eq!(play(1), off);
        assert_eq!(play(2), off);
    }

    #[test]
    fn crossing_record_never_changes_focus_or_injection() {
        #[derive(Debug, PartialEq)]
        struct Run {
            states: Vec<(FocusState, bool, bool, bool)>,
            injected: Vec<crate::mock::InjectedEvent>,
            grabs: u64,
            releases: u64,
        }
        fn play(mode: u8) -> Run {
            let local = HostId::from_u128(1);
            let peer = HostId::from_u128(2);
            let display = DisplayInfo {
                id: 1, name: String::new(), local_x: 0, local_y: 0,
                width: 1440, height: 900, scale: 1.0, primary: true,
            };
            let (cursor, backend) = crate::mock::MockPlatform::with_os(Os::MacOs, vec![display]);
            let dir = std::env::temp_dir().join(format!("seam-observe-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            let opts = EngineStartOptions {
                enable_mdns: false, host_id: Some(local),
                stepped: Some(Arc::new(AtomicU64::new(10_000))), ..Default::default()
            };
            let engine = Engine::start_with_backend(dir.clone(), backend, opts).unwrap();
            let shared = &engine.shared;
            let (sender, _far) = PeerHandle::unconnected(peer, 1, Os::Windows);
            let mut states = Vec::new();
            let snapshot = || {
                let hot = shared.hot.lock().unwrap();
                (hot.session.focus(), hot.session.entry_guard_armed(),
                    hot.session.entry_report_doubted(), cursor.is_grabbed())
            };
            {
                let mut hot = shared.hot.lock().unwrap();
                hot.crossings = crate::crossing_diagnostics::Recorder::for_test(mode);
                let _ = hot.session.enter_space_as_creator();
                hot.peer_routes.insert(peer, (Os::Windows, sender));
                hot.effective_layout = Layout::new(1, local, vec![
                    seam_proto::Placement { host: local, display_id: 1, gx: 0, gy: 0, w: 1440, h: 900 },
                    seam_proto::Placement { host: peer, display_id: 2, gx: 1440, gy: 0, w: 1440, h: 900 },
                ]);
            }
            let movement = |x, dx| cursor.emit(CapturedEvent::Move { x, y: 450.0, dx, dy: 0.0 });
            assert!(!movement(1435.0, 4.0));
            assert!(movement(1439.0, 6.0));
            let mut receiver = ReceiverTracker::default();
            states.push(snapshot());
            assert_eq!(states[0].0.host, peer);
            assert!(states[0].3);
            let releases = shared.test_releases.load(Ordering::Relaxed);
            handle_inject_message(shared, &mut receiver, peer, Message::FocusGrant {
                driver: local, epoch: states[0].0.epoch + 1, to: local, display_id: 1, x: 1439., y: 450.,
            }, None);
            states.push(snapshot());
            assert_eq!(states[1].0.host, local);
            assert!(states[1].1 && !states[1].3);
            assert_eq!(shared.test_releases.load(Ordering::Relaxed), releases + 1);
            let fields = shared.hot.lock().unwrap().crossings.test_fields();
            for down in [true, false] {
                cursor.emit(CapturedEvent::Key { usage: 4, down });
                assert_eq!(shared.hot.lock().unwrap().crossings.test_fields(), fields);
            }
            apply_injected_motion_and_check_crossing(shared, &mut receiver, peer, -9.0, 0.0, true, (None, None));
            states.push(snapshot());
            assert!(movement(1439.0, 1.0));
            states.push(snapshot());
            assert_eq!(states[3].0.host, peer);
            assert!(states[3].3);
            shared.hot.lock().unwrap().crossings.check_test_result(mode);
            assert!(!cursor.emit(CapturedEvent::EmergencyRelease));
            states.push(snapshot());
            assert_eq!(states[4].0.host, local);
            assert!(!states[4].3);
            assert!(shared.hot.lock().unwrap().session.is_emergency_released());
            let result = Run { states, injected: cursor.injected(), grabs: cursor.grab_true_calls(),
                releases: shared.test_releases.load(Ordering::Relaxed) - releases };
            assert_eq!(result.releases, 2);
            assert!(result.injected.iter().any(|ev| matches!(ev, crate::mock::InjectedEvent::MoveAbs { .. })));
            assert!(result.injected.iter().any(|ev| matches!(ev, crate::mock::InjectedEvent::MoveRel { .. })));
            engine.shutdown();
            std::fs::remove_dir_all(dir).unwrap();
            result
        }
        let off = play(0);
        assert_eq!(play(1), off);
        assert_eq!(play(2), off);
    }

    #[test]
    fn display_change_during_recross_cannot_replace_the_entry_with_the_primary_centre() {
        let display = DisplayInfo {
            id: 1,
            name: "Primary".into(),
            local_x: 0,
            local_y: 0,
            width: 800,
            height: 600,
            scale: 1.0,
            primary: true,
        };
        let (cursor, backend) =
            crate::mock::MockPlatform::with_os(Os::Windows, vec![display.clone()]);
        let dir = std::env::temp_dir().join(format!("seam-entry-{}", uuid::Uuid::new_v4()));
        let engine =
            Engine::start_with_backend(dir.clone(), backend, EngineStartOptions::default())
                .unwrap();
        let shared = &engine.shared;
        let (old, entry) = {
            let mut hot = shared.hot.lock().unwrap();
            let old = hot.session.focus();
            let actions = hot.session.on_focus_grant(2, old.host, 1, 0.0, 173.0);
            (old, resolve_focus_actions(&mut hot, actions))
        };
        // OS still reports the display that disappeared between grant and warp.
        cursor.set_cursor_pos(9, 400.0, 300.0);
        profiles::clamp_cursor(shared, &[display]);
        assert_eq!(
            shared.hot.lock().unwrap().session.last_local_cursor(),
            (1, 0.0, 173.0)
        );
        entry.execute_on_inject_thread(shared);
        // A previously queued hotplug or availability job loses to the newer grant.
        apply_local_warp(shared, old, 1, 400.0, 300.0);
        let first = shared.inject.move_rel_checked(5.0, 2.0);
        assert_eq!((first.x, first.y), (5.0, 175.0));
        engine.shutdown();
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn burst_for_skip() -> (HostId, Instant, motion_replay::MotionReplay) {
        let from = HostId::from_u128(7);
        let mut replay = motion_replay::MotionReplay::new(None).tuned(motion_replay::Tuning {
            skip_after: Some(Duration::from_millis(200)), ..Default::default()
        });
        let start = Instant::now();
        let at = start + Duration::from_millis(310);
        for seq in 1..=210 {
            let arrival = if seq <= 10 { start + Duration::from_millis(seq) } else { at };
            replay.push(from, point(seq), arrival);
            replay.pop_due(arrival).unwrap();
        }
        assert!(replay.skip_due(at));
        for _ in 0..9 {
            replay.calls().unwrap().record(at, Duration::from_millis(60));
        }
        (from, at, replay)
    }

    fn point(seq: u64) -> Motion {
        Motion { epoch: 1, seq, cum_dx: seq as f64, cum_dy: 0.0 }
    }

    const ROOM: motion_skip::Room = motion_skip::Room { x: 10.0, y: 10.0, width: 4000.0, height: 300.0 };

    #[test]
    fn skip_nonpositional_jobs_do_not_consume_the_jump_or_change_order() {
        let (from, now, mut replay) = burst_for_skip();
        let next = |seq| InjectJob::Motion { from, motion: point(seq), receipt: None, at: now };
        let mut ready = std::collections::VecDeque::from([
            next(211), InjectJob::LinkDelay { from, at: now, offset_us: 7 },
            next(212), InjectJob::Heartbeat, next(213), InjectJob::ReleaseInputs, next(214),
        ]);
        let mut m = point(210);
        Backlog { replay: &mut replay, ready: &mut ready, now }.shorten(
            point(209), ROOM, from, &mut m, &mut None,
        );
        assert_eq!(m, point(213));
        assert!(matches!(ready.pop_front(), Some(InjectJob::LinkDelay { .. })));
        assert!(matches!(ready.pop_front(), Some(InjectJob::Heartbeat)));
        assert!(matches!(ready.pop_front(), Some(InjectJob::ReleaseInputs)));
        assert!(matches!(ready.pop_front(), Some(InjectJob::Motion { .. })));
    }

    #[test]
    fn skip_fast_forward_does_not_make_a_second_hole() {
        let (from, at, mut replay) = burst_for_skip();
        let mut ready = (1..=300).map(|i| InjectJob::Motion {
            from, motion: point(210 + i), receipt: None, at: at + Duration::from_micros(i * 900),
        }).collect();
        let mut m = point(210);
        Backlog { replay: &mut replay, ready: &mut ready, now: at + Duration::from_millis(270) }
            .shorten(point(209), ROOM, from, &mut m, &mut None);
        // Stop the jump at the 50 ms release limit. Even explicitly
        // consuming the longer suffix must advance the receipt baseline.
        assert_eq!(m, point(265));
        for i in 56..=300 {
            replay.skip_consumed(from, point(210 + i), at + Duration::from_micros(i * 900));
        }
        for i in 301..=1700 {
            let t = at + Duration::from_micros(i * 900);
            replay.push(from, point(210 + i), t);
            replay.pop_due(t).unwrap();
            // The first 50 ms may continue the original drain.
            if i >= 360 {
                assert!(!replay.skip_due(t));
            }
        }
    }

    #[test]
    fn skip_inside_the_cursor_display_only() {
        let display = |id| DisplayInfo {
            id, name: String::new(), local_x: (id as i32 - 1) * 800, local_y: 0,
            width: 800, height: 600, scale: 1.0, primary: id == 1,
        };
        let displays = [display(1), display(2)];
        let room = skip_room(&displays, (2, 20.0, 100.0)).unwrap();
        assert_eq!(motion_skip::prefix(point(1), room, false, [Some(point(2)), Some(point(750))]), 2);
        let room = skip_room(&displays, (1, 750.0, 100.0)).unwrap();
        assert_eq!(motion_skip::prefix(point(1), room, false, [Some(point(60)), Some(point(2))]), 0);
        assert!(skip_room(&displays, (3, 1.0, 1.0)).is_none());
    }

    #[test]
    fn gauge_disconnect_drops_only_the_lost_links_staged_receipts() {
        let from = HostId::from_u128(1);
        let other = HostId::from_u128(2);
        let mut tracker = ReceiverTracker::default();
        let active = Arc::new(seam_net::gauges::Gauges::default());
        let at = Instant::now();
        let motion = Motion { epoch: 3, seq: 1, cum_dx: 1.0, cum_dy: 0.0 };
        assert!(tracker.hold_early_with(other, motion, 2, 0, Some(active.receive(at))));
        for seq in 1..=32 {
            let old = Arc::new(seam_net::gauges::Gauges::default());
            let weak = Arc::downgrade(&old);
            assert!(tracker.hold_early_with(from, Motion { seq, ..motion }, 2, 0, Some(old.receive(at))));
            drop(old);
            let _ = tracker.on_peer_release_or_disconnect(from);
            assert!(weak.upgrade().is_none());
        }
        let held = tracker.take_early_with(3, 1);
        assert_eq!(held.len(), 33);
        assert!(held.iter().all(|(id, _, receipt)| receipt.is_some() == (*id == other)));
    }

    #[test]
    fn gauge_overflow_at_3072_and_epoch_pruning_do_not_relabel_pending_work() {
        let g = Arc::new(seam_net::gauges::Gauges::default());
        let at = Instant::now();
        let from = HostId::from_u128(1);
        let motion = Motion { epoch: 3, seq: 1, cum_dx: 1.0, cum_dy: 0.0 };
        let (tx, rx) = flume::bounded(4096);
        for _ in 0..3072 { tx.send(InjectJob::Heartbeat).unwrap(); }
        enqueue_inject(&tx, InjectJob::Motion { from, motion, at, receipt: Some(g.receive(at)) });
        let row = g.take(at);
        assert_eq!((rx.len(), row.drops_n, row.pending_n), (3072, 1, 0));
        let mut tracker = ReceiverTracker::default();
        let mut receipt = g.receive(at);
        receipt.stage();
        assert!(tracker.hold_early_with(from, motion, 2, 50, Some(receipt)));
        let (_, _, stamp) = tracker.take_early_with(3, 250).pop().unwrap();
        assert_eq!(stamp.unwrap().received_at(), at);
        assert!(tracker.hold_early_with(from, motion, 2, 51, Some(g.receive(at))));
        tracker.prune_old_motion(4);
        assert_eq!(g.take(at).pending_n, 0);
    }

    // Regression guard for the 516-call sequence. This also passes on the
    // injection loop before the receiver recovery changes.
    #[test]
    fn skip_off_real_inject_loop_preserves_every_call_and_its_order() {
        use crate::mock::{InjectedEvent, MockPlatform};
        use seam_proto::Button;
        let display = DisplayInfo {
            id: 1, name: "Mock".into(), local_x: 0, local_y: 0,
            width: 4000, height: 1000, scale: 1.0, primary: true,
        };
        let (sink, backend) = MockPlatform::with_os(Os::Windows, vec![display]);
        let dir = std::env::temp_dir().join(format!("seam-off-{}", uuid::Uuid::new_v4()));
        let engine = Engine::start_with_backend(dir.clone(), backend, EngineStartOptions {
            bind_addr: Some("127.0.0.1:0".parse().unwrap()), enable_mdns: false,
            ..Default::default()
        }).unwrap();
        // The production engine owns the real injection loop. The backend
        // records calls without installing hooks or touching the desktop.
        let from = HostId::from_u128(7);
        let epoch = {
            let mut hot = engine.shared.hot.lock().unwrap();
            // Initial epoch zero is intentionally unauthorized for clicks.
            let host = hot.session.focus().host;
            let _ = hot.session.on_focus_grant(2, host, 1, 500.0, 300.0);
            hot.session.focus().epoch
        };
        assert_eq!(epoch, 2);
        let tx = &engine.shared.inject_tx;
        let start = Instant::now() - Duration::from_secs(1);
        let mut expected = Vec::new();
        sink.clear_injected();
        for seq in 1..=512 {
            let motion = Motion { epoch, ..point(seq) };
            let at = start + Duration::from_millis(if seq <= 12 { seq } else { 512 });
            tx.send(InjectJob::Motion { from, motion, at, receipt: None }).unwrap();
            expected.push(InjectedEvent::MoveRel { dx: 1.0, dy: 0.0 });
            if seq == 64 {
                tx.send(InjectJob::LinkDelay { from, at, offset_us: 7 }).unwrap();
                tx.send(InjectJob::Motion { from, motion, at, receipt: None }).unwrap();
            }
            if seq == 256 || seq == 300 {
                let down = seq == 256;
                let message = Message::MouseButton {
                    epoch, motion_seq: seq, cum_dx: motion.cum_dx, cum_dy: 0.0, button: Button::Left, down, hops: 1,
                };
                tx.send(InjectJob::Message { from, message, receipt: None }).unwrap();
                expected.push(InjectedEvent::Button { button: Button::Left, down });
            }
            if seq == 400 || seq == 490 {
                let down = seq == 400;
                let message = Message::Key {
                    epoch, motion_seq: seq, cum_dx: motion.cum_dx, cum_dy: 0.0, usage: 4, down, hops: 1,
                };
                tx.send(InjectJob::Message { from, message, receipt: None }).unwrap();
                expected.push(InjectedEvent::Key { usage: 4, down });
            }
        }
        let (ack, done) = flume::bounded(1);
        tx.send(InjectJob::Barrier { ack }).unwrap();
        done.recv_timeout(Duration::from_secs(5)).unwrap();
        let calls = sink.injected();
        engine.shutdown();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!(calls.len(), expected.len());
        assert_eq!(calls, expected);
    }

    #[test]
    fn a_stalled_motion_bunch_is_replayed_over_time_and_a_click_flushes_it() {
        use crate::mock::{InjectedEvent, MockPlatform};
        let start = |name: &str| {
            let display = DisplayInfo {
                id: 1,
                name: name.into(),
                local_x: 0,
                local_y: 0,
                width: 4000,
                height: 1000,
                scale: 1.0,
                primary: true,
            };
            let (mock, backend) = MockPlatform::with_os(Os::Windows, vec![display]);
            let dir = std::env::temp_dir().join(format!("seam-replay-{}", uuid::Uuid::new_v4()));
            let opts = EngineStartOptions {
                bind_addr: Some("127.0.0.1:0".parse().unwrap()),
                enable_mdns: false,
                host_name: Some(name.into()),
                ..Default::default()
            };
            let engine = Engine::start_with_backend(dir.clone(), backend, opts).unwrap();
            (engine, mock, dir)
        };
        let wait = |cond: &mut dyn FnMut() -> bool| {
            let deadline = Instant::now() + Duration::from_secs(8);
            while !cond() {
                assert!(Instant::now() < deadline, "timed out");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let (receiver, sink, receiver_dir) = start("Receiver");
        let (sender, source, sender_dir) = start("Sender");
        let code = receiver.create_space("Replay", None).unwrap();
        sender
            .join_space_at(&code, None, &[receiver.listen_addr().unwrap()])
            .unwrap();
        wait(&mut || source.is_grabbed());
        let from = sender.snapshot().local.id;
        let epoch = receiver.shared.hot.lock().unwrap().session.focus().epoch;
        let moves = || {
            sink.injected()
                .iter()
                .filter(|e| matches!(e, InjectedEvent::MoveRel { dx, dy } if *dx == 1.0 && *dy == 0.0))
                .count()
        };
        let gauges = Arc::new(seam_net::gauges::Gauges::default());
        let send = |seq: u64, at: Instant| {
            let motion = Motion { epoch, seq, cum_dx: seq as f64, cum_dy: 0.0 };
            // Simulate two seconds spent behind a stalled injector, without
            // altering the playout clock or sleeping on the injector.
            let receipt = Some(gauges.receive(Instant::now() - Duration::from_secs(2)));
            receiver.shared.inject_tx.send(InjectJob::Motion { from, motion, at, receipt }).unwrap();
        };

        // One packet, then a stall, then forty packets that arrive together.
        send(1, Instant::now());
        wait(&mut || moves() == 1);
        std::thread::sleep(Duration::from_millis(40));
        let bunch = Instant::now();
        for i in 0..40 {
            send(2 + i, bunch + Duration::from_micros(10 * i));
        }
        wait(&mut || moves() == 41);
        // Replayed at three times the 3 ms rhythm: 39 steps of 1 ms. Never one jump.
        assert!(bunch.elapsed() >= Duration::from_millis(35), "{:?}", bunch.elapsed());

        // A click behind a second bunch lands after all of its motion.
        std::thread::sleep(Duration::from_millis(40));
        let bunch = Instant::now();
        for i in 0..40 {
            send(42 + i, bunch + Duration::from_micros(10 * i));
        }
        let click = Message::MouseButton {
            epoch,
            motion_seq: 81,
            cum_dx: 81.0,
            cum_dy: 0.0,
            button: seam_proto::Button::Left,
            down: true,
            hops: 1,
        };
        receiver
            .shared
            .inject_tx
            .send(InjectJob::Message { from, message: click, receipt: None })
            .unwrap();
        wait(&mut || {
            sink.injected()
                .iter()
                .any(|e| matches!(e, InjectedEvent::Button { down: true, .. }))
        });
        let events = sink.injected();
        assert!(matches!(events.last(), Some(InjectedEvent::Button { down: true, .. })));
        assert_eq!(moves(), 81);
        let row = gauges.take(Instant::now());
        assert_eq!((row.calls_n, row.age_ge2000_n, row.pending_n), (81, 81, 0));

        // The key arrives in the FIFO before an already received motion. Its cumulative
        // checkpoint wins. Disposing of the stale motion must only clear its pending slot.
        let now = Instant::now();
        let baseline = gauges.take(now);
        let receipt = Some(gauges.receive(now));
        assert_eq!(gauges.take(now).pending_n, 1);
        let checkpoint = Message::Key {
            epoch, motion_seq: 82, cum_dx: 82.0, cum_dy: 0.0, usage: 4, down: true, hops: 1,
        };
        let tx = &receiver.shared.inject_tx;
        tx.send(InjectJob::Message { from, message: checkpoint, receipt: None }).unwrap();
        tx.send(InjectJob::Motion {
            from, motion: Motion { epoch, seq: 82, cum_dx: 82.0, cum_dy: 0.0 }, at: now, receipt,
        }).unwrap();
        let (ack, done) = flume::bounded(1);
        tx.send(InjectJob::Barrier { ack }).unwrap();
        done.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(moves(), 82);
        assert_eq!(gauges.take(now), baseline);

        sender.shutdown();
        receiver.shutdown();
        let _ = std::fs::remove_dir_all(receiver_dir);
        let _ = std::fs::remove_dir_all(sender_dir);
    }

    #[tokio::test]
    async fn shutdown_before_runtime_and_config_writer_wait_is_retained() {
        let net_io = NetIoRuntime {
            handle: RuntimeHandle::current(),
            shutdown: Arc::new(Notify::new()),
            thread: Mutex::new(None),
        };
        net_io.shutdown();
        tokio::time::timeout(Duration::from_secs(1), net_io.shutdown.notified())
            .await.expect("network shutdown permit lost");

        let persister = Arc::new(ConfigPersister::new(PathBuf::new()));
        persister.signal_shutdown();
        tokio::time::timeout(Duration::from_secs(1), config_writer_loop(persister))
            .await.expect("config writer missed shutdown");
    }

    #[test]
    fn sanitize_remote_error_message_enforces_single_line_printable_and_length_cap() {
        let hostile = format!(
            "\x1b[31mLine1\r\n\tLine2\x00\x07\n{}",
            "A".repeat(500)
        );
        let clean = sanitize_remote_error_message(&hostile);
        assert!(clean.chars().count() <= MAX_REMOTE_ERROR_CHARS);
        assert!(!clean.chars().any(|c| c.is_control()));
        assert!(!clean.contains('\n') && !clean.contains('\r'));
        assert!(clean.starts_with("[31mLine1 Line2"));

        assert_eq!(
            sanitize_remote_error_message("\x00\x07\n\r\t   "),
            "Could not apply display arrangement"
        );
    }
}

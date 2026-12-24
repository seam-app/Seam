//! Separate low-priority encrypted bulk TCP transport for clipboard payloads and large file/folder
//! streaming (SPEC §F).
//!
//! Design invariants:
//! - Runs on its own dedicated low-priority Tokio runtime (`seam-bulk-io`) and its own TCP
//!   listener/connections, NEVER sharing a socket or hot-path thread with input (`seam-net-io`,
//!   `seam-udp-rx`/`tx`, `seam-inject`).
//! - Every bulk TCP connection establishes its own independent Noise session (`XXpsk3` when static
//!   identities are configured, or `NNpsk0` with the Space PSK) and mutually verifies a per-peer
//!   32-byte session token exchanged over the already-authenticated main peer link, bound to the
//!   bulk Noise handshake hash via BLAKE3.
//! - Streams files in 1 MiB (`1_048_576` B) chunks with per-file BLAKE3 integrity verification and
//!   strict receiver-side size caps.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rand::RngCore;
use seam_proto::{HostId, PROTOCOL_VERSION};
use serde::{Deserialize, Serialize};
use snow::StatelessTransportState;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::{Builder as RuntimeBuilder, Handle as RuntimeHandle};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;
use zeroize::Zeroize;

use crate::membership::{IpBackoffConfig, IpBackoffTracker};
use crate::transport::{MAX_NOISE_MESSAGE, MAX_NOISE_PLAINTEXT};
use crate::NetError;

mod disk;
pub use disk::DiskStamp;
mod pacing;
use pacing::BulkPacer;
mod staging;
pub use staging::sweep_stale_incoming_dirs;

/// File streaming chunk size: 1 MiB (`1_048_576` bytes).
pub const BULK_CHUNK_SIZE: usize = 1024 * 1024;

/// Maximum inline clipboard payload bytes (text + HTML or PNG image): 32 MiB.
pub const MAX_INLINE_BULK_BYTES: usize = 32 * 1024 * 1024;

/// Maximum number of file/directory entries permitted in a single bulk transfer.
pub const MAX_BULK_FILES_PER_TRANSFER: usize = 10_000;

/// Maximum concurrent authenticated inbound bulk transfers.
pub const MAX_CONCURRENT_BULK_CONNECTIONS: usize = 8;

/// Maximum concurrent unauthenticated inbound bulk handshakes (isolated from authenticated transfers).
pub const MAX_CONCURRENT_BULK_HANDSHAKES: usize = 8;

/// Maximum concurrent pending bulk handshakes from a single source IP.
pub const MAX_CONCURRENT_BULK_HANDSHAKES_PER_IP: usize = 2;

/// Maximum concurrent authenticated inbound bulk transfers from a single peer.
pub const MAX_CONCURRENT_BULK_TRANSFERS_PER_PEER: usize = 2;

/// Maximum UTF-8 byte length of a bulk transfer `summary_name`.
const MAX_BULK_SUMMARY_NAME_BYTES: usize = 256;

/// Maximum UTF-8 byte length of a single file entry's relative path.
const MAX_BULK_REL_PATH_BYTES: usize = 1024;

/// Maximum buffered `ClipboardBulkEndpoint` advertisements awaiting `register_peer`.
const MAX_PENDING_ENDPOINTS: usize = 64;

/// Incremental read step for inline bulk payloads (64 KiB; avoids allocating 32 MiB up front
/// before authenticated bytes actually arrive over the wire).
const INLINE_READ_STEP: usize = 64 * 1024;

/// Optional fixed interactive limit. By default the peer RTT controls the rate.
pub const DEFAULT_INPUT_ACTIVE_BULK_CAP_BPS: u64 = 0;

/// Duration after the most recent input activity during which outbound bulk pacing stays active.
const INPUT_ACTIVE_HOLD_MS: u64 = 500;

/// Timeout for bulk TCP connect + Noise handshake + mutual token verification.
pub const BULK_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Timeout for individual bulk control / chunk I/O operations.
pub const BULK_IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Minimum sustained inbound bulk throughput floor (16 KiB/s = 1/8th of the 128 KiB/s pacer
/// floor) so a slow-loris trickle cannot hold inbound transfer slots indefinitely while
/// legitimate transfers on bad Wi-Fi with 100 ms stalls and 128 KiB/s pacing have 8x headroom.
pub const BULK_MIN_SUSTAINED_BYTES_PER_SEC: u64 = 16 * 1024;

/// Fixed base grace period for inbound bulk transfers before the sustained-rate floor is
/// enforced (covers setup, small files, directory creation, and transient stalls).
pub const BULK_TRANSFER_BASE_GRACE: Duration = Duration::from_secs(60);

/// Maximum size of a serialized bulk control frame (header / decision / ack).
const MAX_BULK_CONTROL_FRAME: usize = 256 * 1024;

/// Poly1305 AEAD tag length in bytes.
const AEAD_TAG_LEN: usize = 16;

/// Noise patterns supported for the bulk TCP connection.
const NOISE_NNPSK0_PATTERN: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
const NOISE_XXPSK3_PATTERN: &str = "Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s";

/// Exact Noise handshake ciphertext lengths (empty payloads):
/// - `NNpsk0`: msg 1 `-> psk, e` = 32 + 16 = 48; msg 2 `<- e, ee` = 32 + 16 = 48
/// - `XXpsk3`: msg 1 `-> e` = 48; msg 2 `<- e, ee, s, es` = 96; msg 3 `-> s, se, psk` = 64
const BULK_NNPSK0_MSG1_LEN: usize = 48;
const BULK_NNPSK0_MSG2_LEN: usize = 48;
const BULK_XXPSK3_MSG1_LEN: usize = 48;
const BULK_XXPSK3_MSG2_LEN: usize = 96;
const BULK_XXPSK3_MSG3_LEN: usize = 64;

/// Maximum handshake packet length (guards against non-Noise scanners before allocating).
const MAX_BULK_HANDSHAKE_PACKET: usize = 512;

/// Cryptographic authentication mode for bulk Noise sessions.
#[derive(Clone)]
pub enum BulkNoiseAuth {
    /// Noise `NNpsk0` with the Space's 32-byte PSK + mutually-verified per-peer session token.
    Psk([u8; 32]),
    /// Noise `XXpsk3` with the install's X25519 static keypair and the Space's 32-byte member PSK,
    /// matching the main link's mutual static-key + membership authentication.
    StaticPsk {
        local_private: [u8; 32],
        psk: [u8; 32],
    },
}

impl Drop for BulkNoiseAuth {
    fn drop(&mut self) {
        match self {
            Self::Psk(psk) => psk.zeroize(),
            Self::StaticPsk { local_private, psk } => {
                local_private.zeroize();
                psk.zeroize();
            }
        }
    }
}

/// Wire description of a single file or directory entry inside a bulk `Files` transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkFileEntry {
    /// Forward-slash-delimited relative path (validated & sanitized on the receiver).
    pub rel_path: String,
    /// `true` for a directory entry (`size` must be 0).
    pub is_dir: bool,
    /// Exact regular file size in bytes.
    pub size: u64,
}

/// Payload descriptor carried in [`BulkTransferHeader`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BulkPayloadHeader {
    /// UTF-8 plain text with optional UTF-8 HTML fragment (inline ≤ 32 MiB total).
    InlineText { plain_len: u32, html_len: u32 },
    /// PNG image bytes (inline ≤ 32 MiB).
    InlineImage { png_len: u32 },
    /// One or more files/directories streamed in 1 MiB chunks with per-file BLAKE3.
    Files {
        entries: Vec<BulkFileEntry>,
        total_bytes: u64,
    },
}

/// Header sent at the start of every bulk transfer before any payload bytes flow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BulkTransferHeader {
    pub transfer_id: u64,
    pub seq: u64,
    pub summary_name: String,
    pub total_bytes: u64,
    pub payload: BulkPayloadHeader,
}

/// Receiver admission decision returned immediately after validating [`BulkTransferHeader`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BulkDecision {
    Accept,
    Reject(String),
}

/// Final completion acknowledgement after BLAKE3 verification and staging commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BulkFinalAck {
    Ok,
    Error(String),
}

#[derive(Debug, Serialize, Deserialize)]
struct BulkHello {
    version: u16,
    host_id: HostId,
    /// `BLAKE3("seam-bulk-init-v1" || handshake_hash || peer_token)`.
    proof: [u8; 32],
}

#[derive(Debug, Serialize, Deserialize)]
struct BulkHelloAck {
    ok: bool,
    host_id: HostId,
    /// `BLAKE3("seam-bulk-resp-v1" || handshake_hash || peer_token)`.
    proof: [u8; 32],
    error: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct BulkChunkHeader {
    chunk_len: u32,
}

#[derive(Debug, Serialize, Deserialize)]
struct BulkFileTrailer {
    blake3: [u8; 32],
}

/// Source of bytes for an outbound file entry.
#[derive(Debug, Clone)]
pub enum OutboundFileSource {
    /// Stream directly from a regular file on disk in 1 MiB chunks.
    Disk(PathBuf),
    /// Open and verify the copied file identity on the same handle that supplies the bytes.
    PromisedDisk(PathBuf, DiskStamp),
    /// Deterministic in-memory byte generator (used by loopback 1 GB throughput/latency tests
    /// without thrashing the host SSD).
    Synthetic { len: u64, seed: u8 },
}

/// Specification of one entry to stream in [`BulkNode::send_files`].
#[derive(Debug, Clone)]
pub struct OutboundFileSpec {
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
    pub source: Option<OutboundFileSource>,
}

/// Streaming sink implemented by the receiver to consume incoming chunks and verify/commit files.
pub trait BulkFileReceiver: Send {
    /// Called before streaming begins for `entry_idx` (`entries[entry_idx]`).
    fn begin_entry(&mut self, entry_idx: usize, entry: &BulkFileEntry) -> Result<(), String>;
    /// Called for each decrypted chunk (up to 1 MiB) of the current file entry.
    fn write_chunk(&mut self, data: &[u8]) -> Result<(), String>;
    /// Called after `entry.size` bytes have been written and its BLAKE3 hash verified.
    fn finish_entry(&mut self, entry_idx: usize, blake3: [u8; 32]) -> Result<(), String>;
    /// Called after ALL entries pass BLAKE3 verification.
    fn commit(self: Box<Self>) -> Result<(), String>;
    /// Called if the transfer fails or is aborted so any staged temp files are cleaned up.
    fn abort(self: Box<Self>);
}

/// Receiver policy and callbacks supplied to [`BulkNode::start`].
pub trait BulkHandler: Send + Sync + 'static {
    /// Optional per-transfer signal for an accepted, user-visible download.
    fn inbound_cancel(
        &self,
        _from: HostId,
        _header: &BulkTransferHeader,
    ) -> Option<TransferCancel> {
        None
    }

    /// Maximum accepted file transfer size in bytes (enforced on the receiver!).
    fn max_file_bytes(&self) -> u64;

    /// Decide whether to accept `header` from authenticated peer `from`, and if it is a `Files`
    /// transfer, prepare a [`BulkFileReceiver`] staging sink.
    fn accept_transfer(
        &self,
        from: HostId,
        header: &BulkTransferHeader,
    ) -> Result<Option<Box<dyn BulkFileReceiver>>, String>;

    /// Report inbound progress (`bytes` received so far out of `total`).
    fn on_inbound_progress(&self, from: HostId, transfer_id: u64, bytes: u64, total: u64);

    /// Called after an inline text payload passes BLAKE3 + UTF-8 verification.
    fn on_inline_text(
        &self,
        from: HostId,
        transfer_id: u64,
        seq: u64,
        plain: String,
        html: Option<String>,
    );

    /// Called after an inline PNG payload passes BLAKE3 verification.
    fn on_inline_image(&self, from: HostId, transfer_id: u64, seq: u64, png: Vec<u8>);

    /// Called when an inbound transfer completes (after `commit()` for files) or fails.
    fn on_inbound_finished(&self, from: HostId, transfer_id: u64, result: Result<(), String>);
}

/// Progress callback invoked while streaming an outbound transfer.
pub type OutboundProgressFn = Box<dyn Fn(u64, u64) + Send + Sync>;

/// Pause I/O immediately on local cancellation. Retain the socket until the authenticated
/// peer acknowledges the request, so its worker sees cancellation before a TCP reset.
#[derive(Clone, Default)]
pub struct TransferCancel(tokio::sync::watch::Sender<CancelPhase>);

#[derive(Clone, Copy, Default, PartialEq)]
enum CancelPhase {
    #[default]
    Running,
    Requested,
    Stopped,
}

impl TransferCancel {
    pub fn request(&self) {
        self.0.send_if_modified(|phase| {
            if *phase != CancelPhase::Running {
                return false;
            }
            *phase = CancelPhase::Requested;
            true
        });
    }

    pub fn stop(&self) {
        self.0.send_replace(CancelPhase::Stopped);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow() != CancelPhase::Running
    }

    pub async fn run<F: std::future::Future>(&self, work: F) -> Option<F::Output> {
        let mut rx = self.0.subscribe();
        tokio::pin!(work);
        tokio::select! {
            biased;
            _ = rx.wait_for(|phase| *phase != CancelPhase::Running) => {}
            result = &mut work => return Some(result),
        }
        let _ = timeout(
            Duration::from_millis(150),
            rx.wait_for(|p| *p == CancelPhase::Stopped),
        )
        .await;
        None
    }
}

#[derive(Clone)]
struct PeerBulkRecord {
    link: Option<crate::PeerHandle>,
    peer_ip: IpAddr,
    expected_static_pub: Option<[u8; 32]>,
    /// Secret token WE generated and sent to this peer over the authenticated main link.
    expected_inbound_token: [u8; 32],
    /// Remote bulk listener port advertised by this peer over the authenticated main link.
    outbound_port: Option<u16>,
    /// Secret token this peer sent to us over the authenticated main link.
    outbound_token: Option<[u8; 32]>,
    cancel: Arc<Notify>,
    tx_bytes: Arc<AtomicU64>,
}

struct OutboundPeerTarget {
    addr: SocketAddr,
    token: [u8; 32],
    expected_static: Option<[u8; 32]>,
    cancel: Arc<Notify>,
    link: Option<crate::PeerHandle>,
    tx_bytes: Arc<AtomicU64>,
}

impl Drop for PeerBulkRecord {
    fn drop(&mut self) {
        self.expected_inbound_token.zeroize();
        if let Some(ref mut tok) = self.outbound_token {
            tok.zeroize();
        }
    }
}

struct BulkIpGuard {
    shared: Arc<BulkShared>,
    ip: IpAddr,
}

impl Drop for BulkIpGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.shared.inflight_handshakes_by_ip.lock() {
            if let Some(cnt) = map.get_mut(&self.ip) {
                if *cnt <= 1 {
                    map.remove(&self.ip);
                } else {
                    *cnt -= 1;
                }
            }
        }
    }
}

struct BulkPeerGuard {
    shared: Arc<BulkShared>,
    peer_id: HostId,
}

impl Drop for BulkPeerGuard {
    fn drop(&mut self) {
        if let Ok(mut map) = self.shared.inflight_transfers_by_peer.lock() {
            if let Some(cnt) = map.get_mut(&self.peer_id) {
                if *cnt <= 1 {
                    map.remove(&self.peer_id);
                } else {
                    *cnt -= 1;
                }
            }
        }
    }
}

struct BulkShared {
    local_id: HostId,
    auth: RwLock<BulkNoiseAuth>,
    peers: RwLock<HashMap<HostId, PeerBulkRecord>>,
    /// Endpoints received via `ClipboardBulkEndpoint` slightly before `register_peer` ran
    /// (possible when `NetEvent::Message` races ahead of `NetEvent::PeerConnected`).
    pending_endpoints: Mutex<HashMap<HostId, (u16, [u8; 32])>>,
    endpoint_notify: Notify,
    /// Per-IP brute-force backoff for unauthenticated bulk TCP probes.
    ip_backoff: Mutex<IpBackoffTracker>,
    /// Separate handshake concurrency cap so unauthenticated probes cannot starve active transfers.
    handshake_sem: Arc<Semaphore>,
    inflight_handshakes_by_ip: Mutex<HashMap<IpAddr, usize>>,
    /// Concurrency cap for authenticated inbound transfers.
    inbound_sem: Arc<Semaphore>,
    inflight_transfers_by_peer: Mutex<HashMap<HostId, usize>>,
    handler: Arc<dyn BulkHandler>,
    /// Monotonic epoch used with `last_input_activity_ms` for lock-free input-activity pacing.
    started_at: Instant,
    /// Milliseconds since `started_at` of the most recent interactive input event (`0` = none).
    last_input_activity_ms: AtomicU64,
    /// Outbound bytes/sec cap while input is active (`0` disables pacing).
    input_active_rate_cap_bps: AtomicU64,
    /// Inbound transfer base grace window in milliseconds (SEAM-08-16).
    inbound_rate_grace_ms: AtomicU64,
    /// Inbound transfer minimum sustained throughput floor in bytes/sec (SEAM-08-16).
    inbound_min_rate_bps: AtomicU64,
    next_bulk_write: Mutex<Instant>,
    shutdown: AtomicBool,
    shutdown_notify: Notify,
}

impl BulkShared {
    #[inline]
    fn is_input_active(&self) -> bool {
        let last = self.last_input_activity_ms.load(Ordering::Relaxed);
        if last == 0 {
            return false;
        }
        let now_ms = self.started_at.elapsed().as_millis() as u64;
        now_ms.saturating_sub(last) <= INPUT_ACTIVE_HOLD_MS
    }

    /// Reserve airtime across all outbound transfers. Recheck activity between slices even if
    /// the file chunk was read at full speed before an input burst began.
    async fn write_payload(&self, stream: &mut BulkNoiseStream, data: &[u8]) -> Result<(), NetError> {
        for slice in data.chunks(MAX_NOISE_PLAINTEXT) {
            let cap = self.input_active_rate_cap_bps.load(Ordering::Relaxed);
            let paced = cap > 0 && self.is_input_active();
            if paced {
                let interval = Duration::from_secs_f64(slice.len() as f64 / cap as f64);
                let deadline = {
                    let mut next = self.next_bulk_write.lock().unwrap_or_else(|e| e.into_inner());
                    *next = (*next).max(Instant::now()) + interval;
                    *next
                };
                tokio::time::sleep_until(deadline.into()).await;
            } else if let Some(deadline) = stream.pacer.next_write(slice.len(), self.is_input_active())
            {
                // Drain the previous budget before waiting. Buffered frames would otherwise
                // reach the socket together when the next write fills the 256 KiB buffer.
                #[cfg(all(test, feature = "input-bench"))]
                let start = Instant::now();
                stream.flush().await?;
                #[cfg(all(test, feature = "input-bench"))]
                let flushed = Instant::now();
                tokio::time::sleep_until(deadline.into()).await;
                #[cfg(all(test, feature = "input-bench"))]
                crate::node::connection_bench::bulk_wait(start, flushed, deadline, Instant::now());
            }
            stream.write_noise_frame(slice).await?;
            if paced {
                stream.flush().await?;
            }
        }
        Ok(())
    }

    fn try_acquire_ip_slot(self: &Arc<Self>, raw_ip: IpAddr) -> Option<BulkIpGuard> {
        let ip = normalize_ip(raw_ip);
        let mut map = self
            .inflight_handshakes_by_ip
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cnt = map.entry(ip).or_insert(0);
        if *cnt >= MAX_CONCURRENT_BULK_HANDSHAKES_PER_IP {
            return None;
        }
        *cnt += 1;
        Some(BulkIpGuard {
            shared: Arc::clone(self),
            ip,
        })
    }

    fn try_acquire_peer_slot(self: &Arc<Self>, peer_id: HostId) -> Option<BulkPeerGuard> {
        let mut map = self
            .inflight_transfers_by_peer
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let cnt = map.entry(peer_id).or_insert(0);
        if *cnt >= MAX_CONCURRENT_BULK_TRANSFERS_PER_PEER {
            return None;
        }
        *cnt += 1;
        Some(BulkPeerGuard {
            shared: Arc::clone(self),
            peer_id,
        })
    }
}

/// Dedicated low-priority bulk TCP server & client for clipboard payloads and file streaming.
pub struct BulkNode {
    local_addr: SocketAddr,
    shared: Arc<BulkShared>,
    rt_handle: RuntimeHandle,
    rt_shutdown: Arc<Notify>,
    rt_thread: Mutex<Option<JoinHandle<()>>>,
}

impl BulkNode {
    /// Start a dedicated low-priority bulk runtime (`seam-bulk-io`) and TCP listener.
    ///
    /// If `preferred_port` is non-zero and available, binds it; otherwise falls back to an
    /// ephemeral port (`0`). The actual bound port is returned by [`Self::local_port`] and
    /// advertised to authenticated peers over the main link.
    pub fn start(
        local_id: HostId,
        auth: BulkNoiseAuth,
        bind_addr: Option<SocketAddr>,
        preferred_port: u16,
        handler: Arc<dyn BulkHandler>,
    ) -> Result<Self, NetError> {
        let rt_shutdown = Arc::new(Notify::new());
        let rt_shutdown_c = Arc::clone(&rt_shutdown);
        let (tx, rx) = flume::bounded::<Result<(RuntimeHandle, SocketAddr, TcpListener), NetError>>(1);

        let rt_thread = std::thread::Builder::new()
            .name("seam-bulk-io".into())
            .spawn(move || {
                set_current_thread_low_priority();
                let rt = match RuntimeBuilder::new_multi_thread()
                    .worker_threads(2)
                    .thread_name("seam-bulk-worker")
                    .on_thread_start(set_current_thread_low_priority)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ = tx.send(Err(NetError::Io(std::io::Error::other(format!(
                            "failed to build seam-bulk-io runtime: {err}"
                        )))));
                        return;
                    }
                };
                // Bind listener inside the bulk runtime so Tokio registers it with the bulk
                // reactor AND callers inside another Tokio runtime never hit `block_on` panic.
                let bind_res = rt.block_on(async {
                    let explicit_bind = bind_addr.map(|mut a| {
                        a.set_port(preferred_port);
                        a
                    });
                    let listener = match bind_bulk_listener(explicit_bind, preferred_port) {
                        Ok(l) => l,
                        Err(_) if preferred_port != 0 => {
                            let fallback_bind = bind_addr.map(|mut a| {
                                a.set_port(0);
                                a
                            });
                            bind_bulk_listener(fallback_bind, 0)?
                        }
                        Err(err) => return Err(err),
                    };
                    let local_addr = listener.local_addr()?;
                    Ok((local_addr, listener))
                });
                match bind_res {
                    Ok((local_addr, listener)) => {
                        let _ = tx.send(Ok((rt.handle().clone(), local_addr, listener)));
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err));
                        return;
                    }
                }
                rt.block_on(async move {
                    rt_shutdown_c.notified().await;
                });
                rt.shutdown_timeout(Duration::from_millis(500));
            })
            .map_err(|e| NetError::Io(std::io::Error::other(e)))?;

        let (rt_handle, local_addr, listener) = rx
            .recv()
            .map_err(|_| NetError::Io(std::io::Error::other("seam-bulk-io exited on start")))??;

        let shared = Arc::new(BulkShared {
            local_id,
            auth: RwLock::new(auth),
            peers: RwLock::new(HashMap::new()),
            pending_endpoints: Mutex::new(HashMap::new()),
            endpoint_notify: Notify::new(),
            ip_backoff: Mutex::new(IpBackoffTracker::new(IpBackoffConfig::default())),
            handshake_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_BULK_HANDSHAKES)),
            inflight_handshakes_by_ip: Mutex::new(HashMap::new()),
            inbound_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_BULK_CONNECTIONS)),
            inflight_transfers_by_peer: Mutex::new(HashMap::new()),
            handler,
            started_at: Instant::now(),
            last_input_activity_ms: AtomicU64::new(0),
            input_active_rate_cap_bps: AtomicU64::new(DEFAULT_INPUT_ACTIVE_BULK_CAP_BPS),
            inbound_rate_grace_ms: AtomicU64::new(BULK_TRANSFER_BASE_GRACE.as_millis() as u64),
            inbound_min_rate_bps: AtomicU64::new(BULK_MIN_SUSTAINED_BYTES_PER_SEC),
            next_bulk_write: Mutex::new(Instant::now()),
            shutdown: AtomicBool::new(false),
            shutdown_notify: Notify::new(),
        });

        let accept_shared = Arc::clone(&shared);
        rt_handle.spawn(async move {
            bulk_accept_loop(accept_shared, listener).await;
        });

        Ok(Self {
            local_addr,
            shared,
            rt_handle,
            rt_shutdown,
            rt_thread: Mutex::new(Some(rt_thread)),
        })
    }

    /// Actual bound TCP address of the bulk listener.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    #[cfg(test)]
    fn set_inbound_rate_policy_for_test(&self, base_grace: Duration, min_bytes_per_sec: u64) {
        self.shared
            .inbound_rate_grace_ms
            .store(base_grace.as_millis() as u64, Ordering::Relaxed);
        self.shared
            .inbound_min_rate_bps
            .store(min_bytes_per_sec.max(1), Ordering::Relaxed);
    }

    /// Actual bound TCP port of the bulk listener.
    pub fn local_port(&self) -> u16 {
        self.local_addr.port()
    }

    /// Handle to the dedicated low-priority bulk Tokio runtime.
    pub fn runtime_handle(&self) -> &RuntimeHandle {
        &self.rt_handle
    }

    /// Notify the bulk transport that interactive input (cursor/keyboard/scroll) is currently
    /// active so outbound clipboard/file transfers pace themselves for the next ~500 ms and never
    /// saturate Wi-Fi airtime. Lock-free and safe to call from high-priority input threads.
    #[inline]
    pub fn notify_input_activity(&self) {
        let now_ms = self.shared.started_at.elapsed().as_millis() as u64;
        self.shared
            .last_input_activity_ms
            .store(now_ms.max(1), Ordering::Relaxed);
    }

    /// Override the outbound bulk throughput cap (bytes/sec) applied while interactive input is
    /// active (`0` restores adaptive pacing).
    pub fn set_input_active_rate_cap_bps(&self, cap_bps: u64) {
        self.shared
            .input_active_rate_cap_bps
            .store(cap_bps, Ordering::Relaxed);
    }

    /// Update the active Noise auth credentials (e.g. if the Space PSK rotates).
    pub fn update_auth(&self, auth: BulkNoiseAuth) {
        if let Ok(mut guard) = self.shared.auth.write() {
            *guard = auth;
        }
    }

    /// Register an authenticated main-link peer and mint a fresh 32-byte inbound bulk auth token
    /// to send to that peer via `Message::ClipboardBulkEndpoint`.
    pub fn register_peer(
        &self,
        peer_id: HostId,
        peer_addr: SocketAddr,
        expected_static_pub: Option<[u8; 32]>,
    ) -> [u8; 32] {
        let mut token = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut token);

        let peer_ip = normalize_ip(peer_addr.ip());
        let mut peers = self.shared.peers.write().expect("bulk peers lock");
        let early_endpoint = self
            .shared
            .pending_endpoints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&peer_id);
        if let Some(existing) = peers.get_mut(&peer_id) {
            existing.peer_ip = peer_ip;
            existing.expected_static_pub = expected_static_pub;
            existing.expected_inbound_token = token;
            existing.tx_bytes = Arc::new(AtomicU64::new(0));
            if let Some((port, out_tok)) = early_endpoint {
                existing.outbound_port = Some(port);
                existing.outbound_token = Some(out_tok);
                self.shared.endpoint_notify.notify_waiters();
            }
        } else {
            let (outbound_port, outbound_token) = match early_endpoint {
                Some((port, out_tok)) => (Some(port), Some(out_tok)),
                None => (None, None),
            };
            peers.insert(
                peer_id,
                PeerBulkRecord {
                    link: None,
                    peer_ip,
                    expected_static_pub,
                    expected_inbound_token: token,
                    outbound_port,
                    outbound_token,
                    cancel: Arc::new(Notify::new()),
                    tx_bytes: Arc::new(AtomicU64::new(0)),
                },
            );
            if early_endpoint.is_some() {
                self.shared.endpoint_notify.notify_waiters();
            }
        }
        token
    }

    /// Record the peer's advertised bulk TCP port and outbound auth token (received over the
    /// authenticated main link in `Message::ClipboardBulkEndpoint`).
    pub fn set_peer_endpoint(&self, peer_id: HostId, port: u16, token: [u8; 32]) {
        if port == 0 {
            return;
        }
        let mut peers = self.shared.peers.write().expect("bulk peers lock");
        if let Some(rec) = peers.get_mut(&peer_id) {
            rec.outbound_port = Some(port);
            rec.outbound_token = Some(token);
            self.shared.endpoint_notify.notify_waiters();
        } else {
            let mut pending = self
                .shared
                .pending_endpoints
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if pending.contains_key(&peer_id) || pending.len() < MAX_PENDING_ENDPOINTS {
                pending.insert(peer_id, (port, token));
            }
        }
    }

    /// Use this authenticated peer's main-link RTT as the delay signal for bulk transfers.
    pub fn set_peer_link(&self, peer: crate::PeerHandle) {
        if let Some(record) = self
            .shared
            .peers
            .write()
            .expect("bulk peers lock")
            .get_mut(&peer.host_id())
        {
            record.link = Some(peer);
        }
    }

    /// Revoke a peer's bulk credentials on disconnect/removal and abort any active bulk transfers
    /// involving that peer.
    pub fn unregister_peer(&self, peer_id: HostId) {
        let mut peers = self.shared.peers.write().expect("bulk peers lock");
        self.shared
            .pending_endpoints
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&peer_id);
        let removed = peers.remove(&peer_id);
        drop(peers);
        if let Some(rec) = removed {
            rec.cancel.notify_waiters();
        }
    }

    /// Check membership before starting potentially expensive source-directory enumeration.
    pub fn has_peer(&self, peer_id: HostId) -> bool {
        self.shared.peers.read().expect("bulk peers lock").contains_key(&peer_id)
    }

    /// Cumulative outbound bulk wire bytes sent to `peer_id`.
    pub fn peer_tx_bytes(&self, peer_id: HostId) -> u64 {
        self.shared
            .peers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&peer_id)
            .map_or(0, |rec| rec.tx_bytes.load(Ordering::Relaxed))
    }

    /// Resolve the peer's bulk target address, outbound token, expected static pubkey, and cancel
    /// handle (waiting briefly for `ClipboardBulkEndpoint` if the peer just connected).
    async fn resolve_peer_outbound(
        &self,
        peer_id: HostId,
    ) -> Result<OutboundPeerTarget, NetError> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let notified = self.shared.endpoint_notify.notified();
            {
                let peers = self.shared.peers.read().expect("bulk peers lock");
                let Some(rec) = peers.get(&peer_id) else {
                    return Err(NetError::NotConnected(peer_id));
                };
                if let (Some(port), Some(token)) = (rec.outbound_port, rec.outbound_token) {
                    let addr = SocketAddr::new(rec.peer_ip, port);
                    return Ok(OutboundPeerTarget {
                        addr,
                        token,
                        expected_static: rec.expected_static_pub,
                        cancel: Arc::clone(&rec.cancel),
                        link: rec.link.clone(),
                        tx_bytes: Arc::clone(&rec.tx_bytes),
                    });
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(NetError::HandshakeFailed(format!(
                    "peer {peer_id} has not advertised a bulk endpoint"
                )));
            }
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            let _ = timeout(rem, notified).await;
        }
    }

    /// Push an inline UTF-8 text (+ optional HTML) payload to `peer_id` over a dedicated bulk TCP
    /// Noise connection.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_inline_text(
        &self,
        peer_id: HostId,
        transfer_id: u64,
        seq: u64,
        summary_name: String,
        plain: Vec<u8>,
        html: Option<Vec<u8>>,
        on_progress: Option<OutboundProgressFn>,
    ) -> Result<(), NetError> {
        let html_len = html.as_ref().map_or(0, Vec::len);
        let total = plain.len().saturating_add(html_len);
        if total > MAX_INLINE_BULK_BYTES {
            return Err(NetError::FrameTooLarge {
                len: total,
                max: MAX_INLINE_BULK_BYTES,
            });
        }
        let header = BulkTransferHeader {
            transfer_id,
            seq,
            summary_name,
            total_bytes: total as u64,
            payload: BulkPayloadHeader::InlineText {
                plain_len: plain.len() as u32,
                html_len: html_len as u32,
            },
        };

        let OutboundPeerTarget {
            addr,
            token,
            expected_static,
            cancel,
            link,
            tx_bytes,
        } = self.resolve_peer_outbound(peer_id).await?;
        let auth = self.shared.auth.read().expect("bulk auth lock").clone();
        let local_id = self.shared.local_id;
        let shared_pace = Arc::clone(&self.shared);

        let fut = async move {
            let mut stream =
                dial_bulk_authenticated(addr, local_id, peer_id, &auth, &token, expected_static)
                    .await?;
            stream.pacer = BulkPacer::new(link);
            stream.tx_bytes = Some(tx_bytes);
            stream.write_control(&header).await?;
            match stream.read_control::<BulkDecision>().await? {
                BulkDecision::Accept => {}
                BulkDecision::Reject(reason) => return Err(NetError::PeerRejected(reason)),
            }

            let mut hasher = blake3::Hasher::new();
            let mut sent = 0u64;
            for data in std::iter::once(&plain).chain(html.as_ref()) {
                hasher.update(data);
                shared_pace.write_payload(&mut stream, data).await?;
                sent += data.len() as u64;
                if let Some(ref cb) = on_progress {
                    cb(sent, total as u64);
                }
            }
            stream.flush().await?;
            let trailer = BulkFileTrailer {
                blake3: *hasher.finalize().as_bytes(),
            };
            stream.write_control(&trailer).await?;

            match stream.read_control::<BulkFinalAck>().await? {
                BulkFinalAck::Ok => Ok(()),
                BulkFinalAck::Error(err) => Err(NetError::PeerRejected(err)),
            }
        };

        tokio::select! {
            _ = self.shared.shutdown_notify.notified() => Err(NetError::NotConnected(peer_id)),
            _ = cancel.notified() => Err(NetError::NotConnected(peer_id)),
            res = fut => res,
        }
    }

    /// Push an inline PNG image payload (≤ 32 MiB) to `peer_id` over a dedicated bulk TCP Noise
    /// connection.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_inline_image(
        &self,
        peer_id: HostId,
        transfer_id: u64,
        seq: u64,
        summary_name: String,
        png: Vec<u8>,
        on_progress: Option<OutboundProgressFn>,
    ) -> Result<(), NetError> {
        if png.len() > MAX_INLINE_BULK_BYTES {
            return Err(NetError::FrameTooLarge {
                len: png.len(),
                max: MAX_INLINE_BULK_BYTES,
            });
        }
        let total = png.len() as u64;
        let header = BulkTransferHeader {
            transfer_id,
            seq,
            summary_name,
            total_bytes: total,
            payload: BulkPayloadHeader::InlineImage {
                png_len: png.len() as u32,
            },
        };

        let OutboundPeerTarget {
            addr,
            token,
            expected_static,
            cancel,
            link,
            tx_bytes,
        } = self.resolve_peer_outbound(peer_id).await?;
        let auth = self.shared.auth.read().expect("bulk auth lock").clone();
        let local_id = self.shared.local_id;
        let shared_pace = Arc::clone(&self.shared);

        let fut = async move {
            let mut stream =
                dial_bulk_authenticated(addr, local_id, peer_id, &auth, &token, expected_static)
                    .await?;
            stream.pacer = BulkPacer::new(link);
            stream.tx_bytes = Some(tx_bytes);
            stream.write_control(&header).await?;
            match stream.read_control::<BulkDecision>().await? {
                BulkDecision::Accept => {}
                BulkDecision::Reject(reason) => return Err(NetError::PeerRejected(reason)),
            }

            let mut hasher = blake3::Hasher::new();
            let mut sent = 0u64;
            for chunk in png.chunks(BULK_CHUNK_SIZE) {
                hasher.update(chunk);
                shared_pace.write_payload(&mut stream, chunk).await?;
                sent += chunk.len() as u64;
                if let Some(ref cb) = on_progress {
                    cb(sent, total);
                }
            }
            stream.flush().await?;
            let trailer = BulkFileTrailer {
                blake3: *hasher.finalize().as_bytes(),
            };
            stream.write_control(&trailer).await?;

            match stream.read_control::<BulkFinalAck>().await? {
                BulkFinalAck::Ok => Ok(()),
                BulkFinalAck::Error(err) => Err(NetError::PeerRejected(err)),
            }
        };

        tokio::select! {
            _ = self.shared.shutdown_notify.notified() => Err(NetError::NotConnected(peer_id)),
            _ = cancel.notified() => Err(NetError::NotConnected(peer_id)),
            res = fut => res,
        }
    }

    /// Stream one or more files/directories to `peer_id` over a dedicated bulk TCP Noise
    /// connection in 1 MiB chunks with per-file BLAKE3 verification.
    #[allow(clippy::too_many_arguments)]
    pub async fn send_files(
        &self,
        peer_id: HostId,
        transfer_id: u64,
        seq: u64,
        summary_name: String,
        specs: Vec<OutboundFileSpec>,
        on_progress: Option<OutboundProgressFn>,
    ) -> Result<(), NetError> {
        if specs.len() > MAX_BULK_FILES_PER_TRANSFER {
            return Err(NetError::PeerRejected(format!(
                "too many files ({} > {})",
                specs.len(),
                MAX_BULK_FILES_PER_TRANSFER
            )));
        }
        let mut total_bytes = 0u64;
        let mut entries = Vec::with_capacity(specs.len());
        for s in &specs {
            total_bytes = total_bytes
                .checked_add(s.size)
                .ok_or_else(|| NetError::PeerRejected("total transfer size overflow".into()))?;
            entries.push(BulkFileEntry {
                rel_path: s.rel_path.clone(),
                is_dir: s.is_dir,
                size: s.size,
            });
        }

        let header = BulkTransferHeader {
            transfer_id,
            seq,
            summary_name,
            total_bytes,
            payload: BulkPayloadHeader::Files {
                entries,
                total_bytes,
            },
        };

        let OutboundPeerTarget {
            addr,
            token,
            expected_static,
            cancel,
            link,
            tx_bytes,
        } = self.resolve_peer_outbound(peer_id).await?;
        let auth = self.shared.auth.read().expect("bulk auth lock").clone();
        let local_id = self.shared.local_id;
        let shared_pace = Arc::clone(&self.shared);

        let fut = async move {
            let mut stream =
                dial_bulk_authenticated(addr, local_id, peer_id, &auth, &token, expected_static)
                    .await?;
            stream.pacer = BulkPacer::new(link);
            stream.tx_bytes = Some(tx_bytes);
            stream.write_control(&header).await?;
            match stream.read_control::<BulkDecision>().await? {
                BulkDecision::Accept => {}
                BulkDecision::Reject(reason) => return Err(NetError::PeerRejected(reason)),
            }

            // A waiting file promise can read as soon as the receiver stages one whole chunk.
            const FIRST_CHUNK: usize = 32 * 1024;
            let mut chunk_buf = Vec::new();
            let mut total_sent = 0u64;

            let mut files = specs.into_iter().map(|spec| (disk::prefetch(&spec), spec));
            let mut ahead: std::collections::VecDeque<_> = files.by_ref().take(3).collect();
            while let Some((disk, spec)) = ahead.pop_front() {
                if let Some(next) = files.next() {
                    ahead.push_back(next);
                }
                if spec.is_dir {
                    continue;
                }
                let mut hasher = blake3::Hasher::new();
                let mut remaining = spec.size;

                match spec.source {
                    Some(OutboundFileSource::Disk(_) | OutboundFileSource::PromisedDisk(_, _)) => {
                        let read = disk.expect("disk source has a read-ahead worker");
                        loop {
                            let part =
                                read.parts.recv_async().await.map_err(|_| {
                                    std::io::Error::other("bulk file reader stopped")
                                })??;
                            match part {
                                disk::Part::Bytes(buf) => {
                                    let mut payload = buf.as_slice();
                                    if total_sent == 0 && payload.len() > FIRST_CHUNK {
                                        let (prefix, rest) = payload.split_at(FIRST_CHUNK);
                                        stream
                                            .write_control_no_flush(&BulkChunkHeader {
                                                chunk_len: FIRST_CHUNK as u32,
                                            })
                                            .await?;
                                        shared_pace.write_payload(&mut stream, prefix).await?;
                                        stream.flush().await?;
                                        payload = rest;
                                    }
                                    stream
                                        .write_control_no_flush(&BulkChunkHeader {
                                            chunk_len: payload.len() as u32,
                                        })
                                        .await?;
                                    shared_pace.write_payload(&mut stream, payload).await?;
                                    total_sent += buf.len() as u64;
                                    let _ = read.recycle.try_send(buf);
                                    if let Some(ref cb) = on_progress {
                                        cb(total_sent, total_bytes);
                                    }
                                }
                                disk::Part::Digest(blake3) => {
                                    stream
                                        .write_control_no_flush(&BulkFileTrailer { blake3 })
                                        .await?;
                                    break;
                                }
                            }
                        }
                        continue;
                    }
                    Some(OutboundFileSource::Synthetic { len, seed }) => {
                        if len != spec.size {
                            return Err(NetError::PeerRejected(
                                "synthetic source length mismatch".into(),
                            ));
                        }
                        // Fill once with deterministic non-zero pattern so encryption & BLAKE3 do
                        // realistic work without allocating per chunk.
                        chunk_buf.resize(BULK_CHUNK_SIZE, 0u8);
                        for (i, b) in chunk_buf.iter_mut().enumerate() {
                            *b = seed.wrapping_add((i & 0xFF) as u8);
                        }
                        let mut chunk_idx = 0u64;
                        while remaining > 0 {
                            let n = (remaining as usize).min(BULK_CHUNK_SIZE);
                            chunk_buf[0] = seed.wrapping_add((chunk_idx & 0xFF) as u8);
                            hasher.update(&chunk_buf[..n]);
                            stream
                                .write_control_no_flush(&BulkChunkHeader { chunk_len: n as u32 })
                                .await?;
                            shared_pace.write_payload(&mut stream, &chunk_buf[..n]).await?;
                            remaining -= n as u64;
                            total_sent += n as u64;
                            chunk_idx += 1;
                            if let Some(ref cb) = on_progress {
                                cb(total_sent, total_bytes);
                            }
                        }
                    }
                    None => {
                        if spec.size != 0 {
                            return Err(NetError::PeerRejected(
                                "missing file source for non-empty entry".into(),
                            ));
                        }
                    }
                }

                let trailer = BulkFileTrailer {
                    blake3: *hasher.finalize().as_bytes(),
                };
                stream.write_control_no_flush(&trailer).await?;
            }
            stream.flush().await?;

            match stream.read_control::<BulkFinalAck>().await? {
                BulkFinalAck::Ok => Ok(()),
                BulkFinalAck::Error(err) => Err(NetError::PeerRejected(err)),
            }
        };

        tokio::select! {
            _ = self.shared.shutdown_notify.notified() => Err(NetError::NotConnected(peer_id)),
            _ = cancel.notified() => Err(NetError::NotConnected(peer_id)),
            res = fut => res,
        }
    }

    /// Stop accepting bulk connections, abort active transfers, and shut down the bulk runtime.
    pub fn shutdown(&self) {
        if self.shared.shutdown.swap(true, Ordering::AcqRel) {
            return;
        }
        self.shared.shutdown_notify.notify_waiters();
        if let Ok(mut peers) = self.shared.peers.write() {
            for (_, rec) in peers.drain() {
                rec.cancel.notify_waiters();
            }
        }
        // There is exactly one runtime owner. Keep a permit if it has published the listener
        // but has not yet reached its shutdown wait.
        self.rt_shutdown.notify_one();
        if let Some(handle) = self
            .rt_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for BulkNode {
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn bulk_accept_loop(shared: Arc<BulkShared>, listener: TcpListener) {
    loop {
        tokio::select! {
            _ = shared.shutdown_notify.notified() => break,
            res = listener.accept() => {
                match res {
                    Ok((stream, addr)) => {
                        let blocked = {
                            let mut tracker = shared
                                .ip_backoff
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            tracker.check(addr.ip(), Instant::now()).is_err()
                        };
                        if blocked {
                            tracing::debug!(%addr, "dropping inbound bulk TCP connection: per-IP backoff active");
                            drop(stream);
                            continue;
                        }
                        let Ok(hs_permit) = Arc::clone(&shared.handshake_sem).try_acquire_owned() else {
                            tracing::debug!(%addr, "dropping inbound bulk TCP connection: handshake cap reached");
                            drop(stream);
                            continue;
                        };
                        let Some(ip_guard) = shared.try_acquire_ip_slot(addr.ip()) else {
                            tracing::debug!(%addr, "dropping inbound bulk TCP connection: per-IP handshake cap reached");
                            drop(hs_permit);
                            drop(stream);
                            continue;
                        };
                        let st = Arc::clone(&shared);
                        tokio::spawn(async move {
                            if let Err(err) = handle_inbound_bulk(st, stream, addr, hs_permit, ip_guard).await {
                                tracing::debug!(%addr, error = %err, "inbound bulk connection ended with error");
                            }
                        });
                    }
                    Err(err) => {
                        if shared.shutdown.load(Ordering::Acquire) {
                            break;
                        }
                        tracing::warn!(error = %err, "bulk TCP accept error");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

async fn handle_inbound_bulk(
    shared: Arc<BulkShared>,
    stream: TcpStream,
    addr: SocketAddr,
    hs_permit: OwnedSemaphorePermit,
    ip_guard: BulkIpGuard,
) -> Result<(), NetError> {
    let record_auth_failure = |st: &BulkShared| {
        let mut tracker = st.ip_backoff.lock().unwrap_or_else(|e| e.into_inner());
        let _ = tracker.record_failure(addr.ip(), Instant::now());
    };

    let auth = shared.auth.read().expect("bulk auth lock").clone();
    let (mut noise_stream, handshake_hash, remote_static) =
        match timeout(BULK_HANDSHAKE_TIMEOUT, bulk_noise_handshake(stream, &auth, false)).await {
            Ok(Ok(res)) => res,
            Ok(Err(err)) => {
                if !matches!(err, NetError::Io(_)) {
                    record_auth_failure(&shared);
                }
                return Err(err);
            }
            Err(_) => {
                record_auth_failure(&shared);
                return Err(NetError::HandshakeFailed(
                    "bulk Noise handshake timed out".into(),
                ));
            }
        };

    // Step 1: Read BulkHello and verify peer is currently an authenticated member on the main
    // link AND knows the exact 32-byte per-peer bulk token bound to this handshake_hash.
    let hello: BulkHello = match timeout(BULK_HANDSHAKE_TIMEOUT, noise_stream.read_control()).await {
        Ok(Ok(h)) => h,
        Ok(Err(err)) => {
            record_auth_failure(&shared);
            return Err(err);
        }
        Err(_) => {
            record_auth_failure(&shared);
            return Err(NetError::HandshakeFailed("bulk Hello timed out".into()));
        }
    };

    if hello.version != PROTOCOL_VERSION {
        record_auth_failure(&shared);
        let _ = noise_stream
            .write_control(&BulkHelloAck {
                ok: false,
                host_id: shared.local_id,
                proof: [0u8; 32],
                error: Some(format!(
                    "protocol version mismatch ({} != {})",
                    hello.version, PROTOCOL_VERSION
                )),
            })
            .await;
        return Err(NetError::VersionMismatch {
            local: PROTOCOL_VERSION,
            remote: hello.version,
            host_id: None,
        });
    }

    let auth_check = {
        let peers = shared.peers.read().expect("bulk peers lock");
        peers.get(&hello.host_id).map(|rec| {
            let expected_proof = bulk_auth_proof(
                b"seam-bulk-init-v1",
                &handshake_hash,
                &rec.expected_inbound_token,
            );
            let token_ok = ct_eq_32(&hello.proof, &expected_proof);
            let static_ok = match (rec.expected_static_pub, remote_static) {
                (Some(expected), Some(actual)) => ct_eq_32(&expected, &actual),
                (Some(_), None) => false,
                (None, _) => true,
            };
            let resp_proof = bulk_auth_proof(
                b"seam-bulk-resp-v1",
                &handshake_hash,
                &rec.expected_inbound_token,
            );
            (token_ok && static_ok, resp_proof, Arc::clone(&rec.cancel))
        })
    };

    let Some((true, resp_proof, peer_cancel)) = auth_check else {
        record_auth_failure(&shared);
        tracing::warn!(%addr, claimed_peer = %hello.host_id, "rejecting unauthorized bulk connection");
        let _ = noise_stream
            .write_control(&BulkHelloAck {
                ok: false,
                host_id: shared.local_id,
                proof: [0u8; 32],
                error: Some("unauthorized peer".to_string()),
            })
            .await;
        return Err(NetError::PeerRejected("unauthorized bulk peer".into()));
    };

    // Authentication succeeded: clear backoff and release the handshake permits BEFORE acquiring
    // the separate authenticated-transfer concurrency slot.
    shared
        .ip_backoff
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .record_success(addr.ip());
    drop((hs_permit, ip_guard));

    let peer_id = hello.host_id;
    let Ok(transfer_permit) = Arc::clone(&shared.inbound_sem).try_acquire_owned() else {
        let _ = noise_stream
            .write_control(&BulkHelloAck {
                ok: false,
                host_id: shared.local_id,
                proof: [0u8; 32],
                error: Some("receiver bulk transfer limit reached".to_string()),
            })
            .await;
        return Err(NetError::PeerRejected("receiver busy".into()));
    };
    let Some(peer_guard) = shared.try_acquire_peer_slot(peer_id) else {
        drop(transfer_permit);
        let _ = noise_stream
            .write_control(&BulkHelloAck {
                ok: false,
                host_id: shared.local_id,
                proof: [0u8; 32],
                error: Some("per-peer bulk transfer limit reached".to_string()),
            })
            .await;
        return Err(NetError::PeerRejected("per-peer bulk limit reached".into()));
    };

    noise_stream
        .write_control(&BulkHelloAck {
            ok: true,
            host_id: shared.local_id,
            proof: resp_proof,
            error: None,
        })
        .await?;

    let receive_fut = receive_bulk_transfer(
        &shared,
        peer_id,
        &mut noise_stream,
        peer_guard,
        transfer_permit,
    );

    tokio::select! {
        _ = shared.shutdown_notify.notified() => Err(NetError::NotConnected(peer_id)),
        _ = peer_cancel.notified() => Err(NetError::NotConnected(peer_id)),
        res = receive_fut => res,
    }
}

async fn receive_bulk_transfer(
    shared: &Arc<BulkShared>,
    peer_id: HostId,
    stream: &mut BulkNoiseStream,
    peer_guard: BulkPeerGuard,
    transfer_permit: OwnedSemaphorePermit,
) -> Result<(), NetError> {
    let header: BulkTransferHeader = timeout(BULK_IO_TIMEOUT, stream.read_control())
        .await
        .map_err(|_| NetError::Io(std::io::Error::new(std::io::ErrorKind::TimedOut, "bulk header timeout")))??;

    // Enforce receiver-side size & entry-count caps BEFORE allocating or creating any files!
    let max_file_bytes = shared.handler.max_file_bytes();
    if let Err(reason) = validate_header_caps(&header, max_file_bytes) {
        drop((peer_guard, transfer_permit));
        let _ = stream.write_control(&BulkDecision::Reject(reason.clone())).await;
        return Err(NetError::PeerRejected(reason));
    }

    let file_sink = match shared.handler.accept_transfer(peer_id, &header) {
        Ok(sink) => sink,
        Err(reason) => {
            drop((peer_guard, transfer_permit));
            let _ = stream.write_control(&BulkDecision::Reject(reason.clone())).await;
            return Err(NetError::PeerRejected(reason));
        }
    };

    let transfer_id = header.transfer_id;
    let cancel = shared.handler.inbound_cancel(peer_id, &header);
    let receive = async {
        if let Err(err) = stream.write_control(&BulkDecision::Accept).await {
            shared.handler.on_inbound_finished(peer_id, transfer_id, Err(err.to_string()));
            return Err(err);
        }
        receive_accepted(
            shared,
            peer_id,
            stream,
            peer_guard,
            transfer_permit,
            header,
            file_sink,
        )
        .await
    };
    if let Some(cancel) = cancel {
        if let Some(result) = cancel.run(receive).await {
            return result;
        }
        shared
            .handler
            .on_inbound_finished(peer_id, transfer_id, Err("transfer cancelled".into()));
        Ok(())
    } else {
        receive.await
    }
}

async fn receive_accepted(
    shared: &Arc<BulkShared>,
    peer_id: HostId,
    stream: &mut BulkNoiseStream,
    peer_guard: BulkPeerGuard,
    transfer_permit: OwnedSemaphorePermit,
    header: BulkTransferHeader,
    file_sink: Option<Box<dyn BulkFileReceiver>>,
) -> Result<(), NetError> {
    let transfer_id = header.transfer_id;
    let seq = header.seq;
    let total_bytes = header.total_bytes;

    // Enforce a minimum sustained inbound rate (with generous base grace) so a slow-loris peer
    // cannot hold inbound transfer slots indefinitely without tripping the 30s idle timeout.
    stream.inbound_budget = Some(InboundRateBudget::new(
        Duration::from_millis(shared.inbound_rate_grace_ms.load(Ordering::Relaxed)),
        shared.inbound_min_rate_bps.load(Ordering::Relaxed),
    ));

    let result: Result<(), String> = match header.payload {
        BulkPayloadHeader::InlineText {
            plain_len,
            html_len,
        } => {
            let mut hasher = blake3::Hasher::new();
            let plain = match read_bulk_vec_incremental(
                stream,
                plain_len as usize,
                &mut hasher,
                |done| {
                    shared
                        .handler
                        .on_inbound_progress(peer_id, transfer_id, done as u64, total_bytes);
                },
            )
            .await
            {
                Ok(v) => v,
                Err(e) => {
                    return finish_inbound_err(
                        shared,
                        peer_id,
                        transfer_id,
                        stream,
                        e.to_string(),
                        peer_guard,
                        transfer_permit,
                    )
                    .await;
                }
            };
            let plain_bytes = plain.len() as u64;
            let html = match read_bulk_vec_incremental(
                stream,
                html_len as usize,
                &mut hasher,
                |done| {
                    shared.handler.on_inbound_progress(
                        peer_id,
                        transfer_id,
                        plain_bytes + done as u64,
                        total_bytes,
                    );
                },
            )
            .await
            {
                Ok(v) => v,
                Err(e) => {
                    return finish_inbound_err(
                        shared,
                        peer_id,
                        transfer_id,
                        stream,
                        e.to_string(),
                        peer_guard,
                        transfer_permit,
                    )
                    .await;
                }
            };

            let trailer: BulkFileTrailer = match stream.read_control().await {
                Ok(t) => t,
                Err(e) => {
                    return finish_inbound_err(
                        shared,
                        peer_id,
                        transfer_id,
                        stream,
                        e.to_string(),
                        peer_guard,
                        transfer_permit,
                    )
                    .await;
                }
            };
            if !ct_eq_32(hasher.finalize().as_bytes(), &trailer.blake3) {
                Err("BLAKE3 checksum mismatch on inline text".to_string())
            } else {
                match String::from_utf8(plain) {
                    Ok(plain_str) => {
                        let html_opt = if html.is_empty() {
                            None
                        } else {
                            match String::from_utf8(html) {
                                Ok(h) => Some(h),
                                Err(_) => {
                                    return finish_inbound_err(
                                        shared,
                                        peer_id,
                                        transfer_id,
                                        stream,
                                        "invalid UTF-8 in inline HTML".to_string(),
                                        peer_guard,
                                        transfer_permit,
                                    )
                                    .await;
                                }
                            }
                        };
                        shared
                            .handler
                            .on_inline_text(peer_id, transfer_id, seq, plain_str, html_opt);
                        Ok(())
                    }
                    Err(_) => Err("invalid UTF-8 in inline text".to_string()),
                }
            }
        }
        BulkPayloadHeader::InlineImage { png_len } => {
            let mut hasher = blake3::Hasher::new();
            let png = match read_bulk_vec_incremental(
                stream,
                png_len as usize,
                &mut hasher,
                |done| {
                    shared
                        .handler
                        .on_inbound_progress(peer_id, transfer_id, done as u64, total_bytes);
                },
            )
            .await
            {
                Ok(v) => v,
                Err(e) => {
                    return finish_inbound_err(
                        shared,
                        peer_id,
                        transfer_id,
                        stream,
                        e.to_string(),
                        peer_guard,
                        transfer_permit,
                    )
                    .await;
                }
            };

            let trailer: BulkFileTrailer = match stream.read_control().await {
                Ok(t) => t,
                Err(e) => {
                    return finish_inbound_err(
                        shared,
                        peer_id,
                        transfer_id,
                        stream,
                        e.to_string(),
                        peer_guard,
                        transfer_permit,
                    )
                    .await;
                }
            };
            if !ct_eq_32(hasher.finalize().as_bytes(), &trailer.blake3) {
                Err("BLAKE3 checksum mismatch on inline image".to_string())
            } else {
                shared
                    .handler
                    .on_inline_image(peer_id, transfer_id, seq, png);
                Ok(())
            }
        }
        BulkPayloadHeader::Files {
            entries,
            total_bytes: expected_total,
        } => {
            let Some(mut sink) = file_sink else {
                return finish_inbound_err(
                    shared,
                    peer_id,
                    transfer_id,
                    stream,
                    "receiver did not create a file sink".to_string(),
                    peer_guard,
                    transfer_permit,
                )
                .await;
            };

            let mut chunk_buf = vec![0u8; BULK_CHUNK_SIZE];
            let mut total_rx = 0u64;
            let mut file_err: Option<String> = None;

            'entries: for (idx, entry) in entries.iter().enumerate() {
                if let Err(e) = sink.begin_entry(idx, entry) {
                    file_err = Some(e);
                    break 'entries;
                }
                if entry.is_dir {
                    if let Err(e) = sink.finish_entry(idx, [0u8; 32]) {
                        file_err = Some(e);
                        break 'entries;
                    }
                    continue;
                }

                let mut hasher = blake3::Hasher::new();
                let mut entry_rx = 0u64;
                while entry_rx < entry.size {
                    let ch: BulkChunkHeader = match stream.read_control().await {
                        Ok(c) => c,
                        Err(e) => {
                            file_err = Some(e.to_string());
                            break 'entries;
                        }
                    };
                    let clen = ch.chunk_len as usize;
                    if clen == 0 || clen > BULK_CHUNK_SIZE {
                        file_err = Some(format!("invalid chunk length {clen}"));
                        break 'entries;
                    }
                    let remaining = entry.size - entry_rx;
                    if (clen as u64) > remaining {
                        file_err = Some(format!(
                            "chunk length {clen} exceeds remaining file bytes {remaining}"
                        ));
                        break 'entries;
                    }
                    // The validated manifest total is already bounded by the receiver limit.
                    if total_rx.saturating_add(clen as u64) > expected_total {
                        file_err = Some("received bytes exceed transfer size cap".to_string());
                        break 'entries;
                    }

                    if let Err(e) = stream.read_bulk_exact(&mut chunk_buf[..clen]).await {
                        file_err = Some(e.to_string());
                        break 'entries;
                    }
                    hasher.update(&chunk_buf[..clen]);
                    if let Err(e) = sink.write_chunk(&chunk_buf[..clen]) {
                        file_err = Some(e);
                        break 'entries;
                    }
                    entry_rx += clen as u64;
                    total_rx += clen as u64;
                    shared
                        .handler
                        .on_inbound_progress(peer_id, transfer_id, total_rx, expected_total);
                }

                let trailer: BulkFileTrailer = match stream.read_control().await {
                    Ok(t) => t,
                    Err(e) => {
                        file_err = Some(e.to_string());
                        break 'entries;
                    }
                };
                let actual_hash = *hasher.finalize().as_bytes();
                if !ct_eq_32(&actual_hash, &trailer.blake3) {
                    // A transfer with the top bit of its number set (a file drag) never has a
                    // file name in an error: errors are logged.
                    file_err = Some(if transfer_id >> 63 == 1 {
                        format!("BLAKE3 mismatch for entry {idx}")
                    } else {
                        format!("BLAKE3 mismatch for {}", entry.rel_path)
                    });
                    break 'entries;
                }
                if let Err(e) = sink.finish_entry(idx, actual_hash) {
                    file_err = Some(e);
                    break 'entries;
                }
            }

            match file_err {
                None => sink.commit(),
                Some(err) => {
                    sink.abort();
                    Err(err)
                }
            }
        }
    };

    match result {
        Ok(()) => {
            // Finalize handler state and release concurrency slots BEFORE sending `FinalAck::Ok`
            // so a sender that immediately dials the next transfer upon seeing `Ok` never races
            // with task teardown and hits a spurious per-peer concurrency rejection.
            shared
                .handler
                .on_inbound_finished(peer_id, transfer_id, Ok(()));
            drop((peer_guard, transfer_permit));
            stream.write_control(&BulkFinalAck::Ok).await?;
            Ok(())
        }
        Err(reason) => {
            finish_inbound_err(
                shared,
                peer_id,
                transfer_id,
                stream,
                reason,
                peer_guard,
                transfer_permit,
            )
            .await
        }
    }
}

/// Read exactly `expected_len` bytes from `stream`, growing memory incrementally in small chunks
/// only as authenticated Noise frames actually arrive (preventing a peer from causing a 32 MiB
/// allocation via a 60-byte header before sending any payload).
async fn read_bulk_vec_incremental<F>(
    stream: &mut BulkNoiseStream,
    expected_len: usize,
    hasher: &mut blake3::Hasher,
    mut on_progress: F,
) -> Result<Vec<u8>, NetError>
where
    F: FnMut(usize),
{
    let mut out = Vec::with_capacity(expected_len.min(INLINE_READ_STEP));
    let mut last_reported = 0usize;
    while out.len() < expected_len {
        let n = stream.read_noise_frame().await?;
        let remaining = expected_len - out.len();
        if n > remaining {
            return Err(NetError::Crypto(format!(
                "bulk payload frame overflow ({} + {} > {})",
                out.len(),
                n,
                expected_len
            )));
        }
        let slice = &stream.rx_pt[..n];
        hasher.update(slice);
        out.extend_from_slice(slice);
        if out.len() == expected_len || out.len().saturating_sub(last_reported) >= BULK_CHUNK_SIZE {
            last_reported = out.len();
            on_progress(out.len());
        }
    }
    Ok(out)
}

async fn finish_inbound_err(
    shared: &Arc<BulkShared>,
    peer_id: HostId,
    transfer_id: u64,
    stream: &mut BulkNoiseStream,
    reason: String,
    peer_guard: BulkPeerGuard,
    transfer_permit: OwnedSemaphorePermit,
) -> Result<(), NetError> {
    shared
        .handler
        .on_inbound_finished(peer_id, transfer_id, Err(reason.clone()));
    drop((peer_guard, transfer_permit));
    let _ = stream
        .write_control(&BulkFinalAck::Error(reason.clone()))
        .await;
    Err(NetError::PeerRejected(reason))
}

fn validate_header_caps(header: &BulkTransferHeader, max_file_bytes: u64) -> Result<(), String> {
    if header.summary_name.len() > MAX_BULK_SUMMARY_NAME_BYTES {
        return Err(format!(
            "summary_name length {} exceeds cap {MAX_BULK_SUMMARY_NAME_BYTES}",
            header.summary_name.len()
        ));
    }
    match &header.payload {
        BulkPayloadHeader::InlineText {
            plain_len,
            html_len,
        } => {
            let sum = u64::from(*plain_len) + u64::from(*html_len);
            if sum > MAX_INLINE_BULK_BYTES as u64 {
                return Err(format!(
                    "inline text size {sum} exceeds cap {MAX_INLINE_BULK_BYTES}"
                ));
            }
            if sum != header.total_bytes {
                return Err("inline text header total_bytes mismatch".to_string());
            }
            Ok(())
        }
        BulkPayloadHeader::InlineImage { png_len } => {
            let len = u64::from(*png_len);
            if len == 0 || len > MAX_INLINE_BULK_BYTES as u64 {
                return Err(format!(
                    "inline image size {len} exceeds cap {MAX_INLINE_BULK_BYTES}"
                ));
            }
            if len != header.total_bytes {
                return Err("inline image header total_bytes mismatch".to_string());
            }
            Ok(())
        }
        BulkPayloadHeader::Files {
            entries,
            total_bytes,
        } => {
            if entries.is_empty() {
                return Err("empty file transfer".to_string());
            }
            if entries.len() > MAX_BULK_FILES_PER_TRANSFER {
                return Err(format!(
                    "too many entries ({} > {MAX_BULK_FILES_PER_TRANSFER})",
                    entries.len()
                ));
            }
            if *total_bytes != header.total_bytes {
                return Err("file header total_bytes mismatch".to_string());
            }
            if *total_bytes > max_file_bytes {
                return Err(format!(
                    "transfer size {} bytes exceeds receiver cap {} bytes",
                    total_bytes, max_file_bytes
                ));
            }
            let mut sum = 0u64;
            for entry in entries {
                if entry.rel_path.len() > MAX_BULK_REL_PATH_BYTES {
                    return Err("file entry path too long".to_string());
                }
                if entry.is_dir && entry.size != 0 {
                    return Err("directory entry must have size 0".to_string());
                }
                sum = sum
                    .checked_add(entry.size)
                    .ok_or_else(|| "file size sum overflow".to_string())?;
            }
            if sum != *total_bytes {
                return Err("file entry sizes do not sum to total_bytes".to_string());
            }
            Ok(())
        }
    }
}

async fn dial_bulk_authenticated(
    addr: SocketAddr,
    local_id: HostId,
    expected_peer_id: HostId,
    auth: &BulkNoiseAuth,
    peer_token: &[u8; 32],
    expected_static_pub: Option<[u8; 32]>,
) -> Result<BulkNoiseStream, NetError> {
    let tcp = timeout(BULK_HANDSHAKE_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| NetError::HandshakeFailed(format!("bulk TCP connect to {addr} timed out")))??;

    let (mut stream, handshake_hash, remote_static) =
        timeout(BULK_HANDSHAKE_TIMEOUT, bulk_noise_handshake(tcp, auth, true))
            .await
            .map_err(|_| NetError::HandshakeFailed("bulk Noise handshake timed out".into()))??;

    if let Some(expected_pub) = expected_static_pub {
        match remote_static {
            Some(actual_pub) if ct_eq_32(&expected_pub, &actual_pub) => {}
            _ => {
                return Err(NetError::PeerRejected(
                    "bulk peer static key mismatch".into(),
                ));
            }
        }
    }

    let init_proof = bulk_auth_proof(b"seam-bulk-init-v1", &handshake_hash, peer_token);
    stream
        .write_control(&BulkHello {
            version: PROTOCOL_VERSION,
            host_id: local_id,
            proof: init_proof,
        })
        .await?;

    let ack: BulkHelloAck = timeout(BULK_HANDSHAKE_TIMEOUT, stream.read_control())
        .await
        .map_err(|_| NetError::HandshakeFailed("bulk HelloAck timed out".into()))??;

    if !ack.ok {
        return Err(NetError::PeerRejected(
            ack.error.unwrap_or_else(|| "bulk peer rejected".into()),
        ));
    }
    if ack.host_id != expected_peer_id {
        return Err(NetError::PeerRejected(format!(
            "bulk peer host_id mismatch (expected {expected_peer_id}, got {})",
            ack.host_id
        )));
    }
    let expected_resp_proof = bulk_auth_proof(b"seam-bulk-resp-v1", &handshake_hash, peer_token);
    if !ct_eq_32(&ack.proof, &expected_resp_proof) {
        return Err(NetError::PeerRejected(
            "bulk peer mutual authentication proof failed".into(),
        ));
    }

    Ok(stream)
}

fn bulk_auth_proof(domain: &[u8], handshake_hash: &[u8; 32], token: &[u8; 32]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(domain);
    hasher.update(handshake_hash);
    hasher.update(token);
    *hasher.finalize().as_bytes()
}

#[inline]
fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
    bool::from(a.ct_eq(b))
}

fn bind_bulk_listener(bind_addr: Option<SocketAddr>, port: u16) -> Result<TcpListener, NetError> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    use socket2::{Domain, Protocol, SockAddr, Socket, Type};

    let bind_exact = |addr: SocketAddr| -> Result<TcpListener, NetError> {
        let domain = match addr {
            SocketAddr::V4(_) => Domain::IPV4,
            SocketAddr::V6(_) => Domain::IPV6,
        };
        let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
        #[cfg(not(windows))]
        socket.set_reuse_address(true)?;
        socket.set_nonblocking(true)?;
        socket.bind(&SockAddr::from(addr))?;
        socket.listen(128)?;
        let std_listener: std::net::TcpListener = socket.into();
        Ok(TcpListener::from_std(std_listener)?)
    };

    if let Some(addr) = bind_addr {
        return bind_exact(addr);
    }

    let v6_addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
    let v6_res = (|| -> Result<TcpListener, NetError> {
        let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
        #[cfg(not(windows))]
        socket.set_reuse_address(true)?;
        socket.set_only_v6(false)?;
        socket.set_nonblocking(true)?;
        socket.bind(&SockAddr::from(v6_addr))?;
        socket.listen(128)?;
        let std_listener: std::net::TcpListener = socket.into();
        Ok(TcpListener::from_std(std_listener)?)
    })();

    match v6_res {
        Ok(l) => Ok(l),
        Err(_) => bind_exact(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port)),
    }
}

fn normalize_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        IpAddr::V4(v4) => IpAddr::V4(v4),
    }
}

/// Sustained-rate budget for an accepted inbound bulk transfer (SEAM-08-16).
///
/// Allows `base_grace + (bytes_received / min_bytes_per_sec)` wall-clock time from transfer
/// start. With defaults (`60 s` base grace, `16 KiB/s` floor = 1/8th of the 128 KiB/s pacer
/// floor), legitimate transfers on bad Wi-Fi with 100 ms stalls stay far ahead of the deadline,
/// while a 1-byte-every-25s slow-loris trickle is cut off at `base_grace`.
#[derive(Clone, Copy, Debug)]
struct InboundRateBudget {
    started_at: Instant,
    base_grace: Duration,
    min_bytes_per_sec: u64,
    bytes_received: u64,
}

impl InboundRateBudget {
    fn new(base_grace: Duration, min_bytes_per_sec: u64) -> Self {
        Self {
            started_at: Instant::now(),
            base_grace,
            min_bytes_per_sec: min_bytes_per_sec.max(1),
            bytes_received: 0,
        }
    }

    fn record_bytes(&mut self, n: usize) {
        self.bytes_received = self.bytes_received.saturating_add(n as u64);
    }

    fn remaining(&self, now: Instant) -> Option<Duration> {
        let extra_secs = self.bytes_received as f64 / self.min_bytes_per_sec as f64;
        let extra = Duration::try_from_secs_f64(extra_secs).unwrap_or(Duration::MAX);
        let allowed = self.base_grace.saturating_add(extra);
        let deadline = self.started_at.checked_add(allowed)?;
        deadline.checked_duration_since(now)
    }
}

/// Independent Noise transport stream for bulk TCP connections with buffered 256 KiB I/O halves
/// so 1 MiB chunks stream at high throughput with minimal syscalls.
struct BulkNoiseStream {
    pacer: BulkPacer,
    reader: BufReader<OwnedReadHalf>,
    writer: BufWriter<OwnedWriteHalf>,
    transport: StatelessTransportState,
    rx_nonce: u64,
    tx_nonce: u64,
    rx_ct: Vec<u8>,
    rx_pt: Vec<u8>,
    tx_ct: Vec<u8>,
    tx_bytes: Option<Arc<AtomicU64>>,
    inbound_budget: Option<InboundRateBudget>,
}

impl BulkNoiseStream {
    fn new(stream: TcpStream, transport: StatelessTransportState) -> Self {
        let (r, w) = stream.into_split();
        Self {
            pacer: BulkPacer::new(None),
            reader: BufReader::with_capacity(256 * 1024, r),
            writer: BufWriter::with_capacity(256 * 1024, w),
            transport,
            rx_nonce: 0,
            tx_nonce: 0,
            rx_ct: vec![0u8; MAX_NOISE_MESSAGE],
            rx_pt: vec![0u8; MAX_NOISE_PLAINTEXT],
            tx_ct: vec![0u8; 2 + MAX_NOISE_MESSAGE],
            tx_bytes: None,
            inbound_budget: None,
        }
    }

    fn effective_read_timeout(&self) -> Result<Duration, NetError> {
        match self.inbound_budget {
            Some(ref budget) => {
                let Some(rem) = budget.remaining(Instant::now()) else {
                    return Err(NetError::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "inbound bulk transfer below minimum sustained rate",
                    )));
                };
                Ok(BULK_IO_TIMEOUT.min(rem))
            }
            None => Ok(BULK_IO_TIMEOUT),
        }
    }

    async fn write_noise_frame(&mut self, plaintext: &[u8]) -> Result<(), NetError> {
        debug_assert!(plaintext.len() <= MAX_NOISE_PLAINTEXT);
        let nonce = self.tx_nonce;
        self.tx_nonce = self
            .tx_nonce
            .checked_add(1)
            .ok_or_else(|| NetError::Crypto("bulk Noise transmit nonce exhausted".into()))?;
        let ct_len = self
            .transport
            .write_message(nonce, plaintext, &mut self.tx_ct[2..])
            .map_err(|e| NetError::Crypto(format!("bulk Noise encrypt failed: {e}")))?;
        let hdr = (ct_len as u16).to_be_bytes();
        self.tx_ct[0] = hdr[0];
        self.tx_ct[1] = hdr[1];
        timeout(BULK_IO_TIMEOUT, self.writer.write_all(&self.tx_ct[..2 + ct_len]))
            .await
            .map_err(|_| {
                NetError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "bulk TCP write timed out",
                ))
            })??;
        if let Some(ref counter) = self.tx_bytes {
            counter.fetch_add((2 + ct_len) as u64, Ordering::Relaxed);
        }
        Ok(())
    }

    async fn read_ciphertext(&mut self) -> Result<(u64, usize), NetError> {
        let hdr_timeout = self.effective_read_timeout()?;
        let mut hdr = [0u8; 2];
        timeout(hdr_timeout, self.reader.read_exact(&mut hdr))
            .await
            .map_err(|_| {
                NetError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "bulk TCP read timed out",
                ))
            })??;
        let ct_len = u16::from_be_bytes(hdr) as usize;
        if ct_len < AEAD_TAG_LEN + 1 {
            return Err(NetError::Crypto(format!(
                "truncated or empty bulk Noise frame ({ct_len} bytes)"
            )));
        }
        let body_timeout = self.effective_read_timeout()?;
        timeout(body_timeout, self.reader.read_exact(&mut self.rx_ct[..ct_len]))
            .await
            .map_err(|_| {
                NetError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "bulk TCP read body timed out",
                ))
            })??;
        let nonce = self.rx_nonce;
        self.rx_nonce = self
            .rx_nonce
            .checked_add(1)
            .ok_or_else(|| NetError::Crypto("bulk Noise receive nonce exhausted".into()))?;
        Ok((nonce, ct_len))
    }

    async fn read_noise_frame(&mut self) -> Result<usize, NetError> {
        let (nonce, ct_len) = self.read_ciphertext().await?;
        let pt_len = self
            .transport
            .read_message(nonce, &self.rx_ct[..ct_len], &mut self.rx_pt)
            .map_err(|e| NetError::Crypto(format!("bulk Noise decrypt failed: {e}")))?;
        if pt_len == 0 {
            return Err(NetError::Crypto("empty decrypted bulk Noise frame".into()));
        }
        if let Some(ref mut budget) = self.inbound_budget {
            budget.record_bytes(pt_len);
        }
        Ok(pt_len)
    }

    async fn flush(&mut self) -> Result<(), NetError> {
        timeout(BULK_IO_TIMEOUT, self.writer.flush())
            .await
            .map_err(|_| {
                NetError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "bulk TCP flush timed out",
                ))
            })??;
        Ok(())
    }

    async fn write_control_no_flush<T: Serialize>(&mut self, msg: &T) -> Result<(), NetError> {
        let encoded = postcard::to_allocvec(msg)
            .map_err(|e| NetError::Proto(seam_proto::ProtoError::Postcard(e)))?;
        if encoded.len() > MAX_BULK_CONTROL_FRAME {
            return Err(NetError::FrameTooLarge {
                len: encoded.len(),
                max: MAX_BULK_CONTROL_FRAME,
            });
        }
        let len_prefix = (encoded.len() as u32).to_le_bytes();
        if 4 + encoded.len() <= MAX_NOISE_PLAINTEXT {
            let mut buf = Vec::with_capacity(4 + encoded.len());
            buf.extend_from_slice(&len_prefix);
            buf.extend_from_slice(&encoded);
            self.write_noise_frame(&buf).await?;
        } else {
            self.write_noise_frame(&len_prefix).await?;
            for chunk in encoded.chunks(MAX_NOISE_PLAINTEXT) {
                self.write_noise_frame(chunk).await?;
            }
        }
        Ok(())
    }

    async fn write_control<T: Serialize>(&mut self, msg: &T) -> Result<(), NetError> {
        self.write_control_no_flush(msg).await?;
        self.flush().await
    }

    async fn read_control<T: for<'de> Deserialize<'de>>(&mut self) -> Result<T, NetError> {
        let first_len = self.read_noise_frame().await?;
        if first_len < 4 {
            return Err(NetError::Crypto("truncated bulk control length".into()));
        }
        let total = u32::from_le_bytes(self.rx_pt[0..4].try_into().unwrap()) as usize;
        if total > MAX_BULK_CONTROL_FRAME {
            return Err(NetError::FrameTooLarge {
                len: total,
                max: MAX_BULK_CONTROL_FRAME,
            });
        }
        let first_body = first_len - 4;
        if first_body == total {
            let (msg, rest) = postcard::take_from_bytes::<T>(&self.rx_pt[4..first_len])
                .map_err(|e| NetError::Proto(seam_proto::ProtoError::Postcard(e)))?;
            if !rest.is_empty() {
                return Err(NetError::Proto(seam_proto::ProtoError::TrailingBytes {
                    count: rest.len(),
                }));
            }
            return Ok(msg);
        }
        if first_body > total {
            return Err(NetError::Crypto("oversized bulk control frame".into()));
        }
        let mut buf = Vec::with_capacity(total.min(INLINE_READ_STEP));
        buf.extend_from_slice(&self.rx_pt[4..first_len]);
        while buf.len() < total {
            let n = self.read_noise_frame().await?;
            if buf.len() + n > total {
                return Err(NetError::Crypto("bulk control frame overflow".into()));
            }
            buf.extend_from_slice(&self.rx_pt[..n]);
        }
        let (msg, rest) = postcard::take_from_bytes::<T>(&buf)
            .map_err(|e| NetError::Proto(seam_proto::ProtoError::Postcard(e)))?;
        if !rest.is_empty() {
            return Err(NetError::Proto(seam_proto::ProtoError::TrailingBytes {
                count: rest.len(),
            }));
        }
        Ok(msg)
    }

    #[cfg(test)]
    async fn write_bulk_bytes(&mut self, data: &[u8]) -> Result<(), NetError> {
        for slice in data.chunks(MAX_NOISE_PLAINTEXT) {
            self.write_noise_frame(slice).await?;
        }
        self.flush().await
    }

    async fn read_bulk_exact(&mut self, dst: &mut [u8]) -> Result<(), NetError> {
        let mut offset = 0usize;
        while offset < dst.len() {
            let (nonce, ct_len) = self.read_ciphertext().await?;
            let n = ct_len - AEAD_TAG_LEN;
            if offset + n > dst.len() {
                return Err(NetError::Crypto(format!(
                    "bulk payload frame overflow ({} + {} > {})",
                    offset,
                    n,
                    dst.len()
                )));
            }
            self.transport
                .read_message(nonce, &self.rx_ct[..ct_len], &mut dst[offset..offset + n])
                .map_err(|e| NetError::Crypto(format!("bulk Noise decrypt failed: {e}")))?;
            offset += n;
        }
        Ok(())
    }
}

/// Perform an independent Noise handshake (`NNpsk0` or `XXpsk3`) for a bulk TCP connection.
async fn bulk_noise_handshake(
    mut stream: TcpStream,
    auth: &BulkNoiseAuth,
    is_initiator: bool,
) -> Result<(BulkNoiseStream, [u8; 32], Option<[u8; 32]>), NetError> {
    // Keep the sender queue bounded. The receiver can absorb a full application chunk.
    stream.set_nodelay(true)?;
    let is_ipv6 = stream.local_addr().is_ok_and(|a| a.is_ipv6());
    let sock_ref = socket2::SockRef::from(&stream);
    crate::qos::set_sock_ref_dscp(&sock_ref, is_ipv6, crate::qos::DSCP_CS1);
    let _ = sock_ref.set_send_buffer_size(256 * 1024);
    let _ = sock_ref.set_recv_buffer_size(BULK_CHUNK_SIZE);

    let (mut state, is_xx) = match auth {
        BulkNoiseAuth::Psk(psk) => {
            let params: snow::params::NoiseParams = NOISE_NNPSK0_PATTERN
                .parse()
                .map_err(|e| NetError::HandshakeFailed(format!("invalid Noise pattern: {e}")))?;
            let builder = snow::Builder::new(params).psk(0, psk);
            let st = if is_initiator {
                builder.build_initiator()
            } else {
                builder.build_responder()
            }
            .map_err(|e| NetError::HandshakeFailed(format!("init bulk Noise state: {e}")))?;
            (st, false)
        }
        BulkNoiseAuth::StaticPsk { local_private, psk } => {
            let params: snow::params::NoiseParams = NOISE_XXPSK3_PATTERN
                .parse()
                .map_err(|e| NetError::HandshakeFailed(format!("invalid Noise pattern: {e}")))?;
            let builder = snow::Builder::new(params)
                .local_private_key(local_private)
                .psk(3, psk);
            let st = if is_initiator {
                builder.build_initiator()
            } else {
                builder.build_responder()
            }
            .map_err(|e| NetError::HandshakeFailed(format!("init bulk XXpsk3 state: {e}")))?;
            (st, true)
        }
    };

    let mut msg_buf = vec![0u8; MAX_BULK_HANDSHAKE_PACKET];
    let mut payload_buf = vec![0u8; MAX_BULK_HANDSHAKE_PACKET];

    if !is_xx {
        // 2-message NNpsk0: -> psk, e / <- e, ee
        if is_initiator {
            let len = state
                .write_message(&[], &mut msg_buf)
                .map_err(|e| NetError::HandshakeFailed(format!("bulk write msg1: {e}")))?;
            write_hs_packet(&mut stream, &msg_buf[..len]).await?;
            let resp = read_hs_packet(&mut stream).await?;
            if resp.len() != BULK_NNPSK0_MSG2_LEN {
                return Err(NetError::HandshakeFailed(format!(
                    "unexpected bulk NNpsk0 msg2 length ({} bytes)",
                    resp.len()
                )));
            }
            state
                .read_message(&resp, &mut payload_buf)
                .map_err(|e| NetError::WrongSpaceCode(e.to_string()))?;
        } else {
            let init = read_hs_packet(&mut stream).await?;
            if init.len() != BULK_NNPSK0_MSG1_LEN {
                return Err(NetError::HandshakeFailed(format!(
                    "unexpected bulk NNpsk0 msg1 length ({} bytes)",
                    init.len()
                )));
            }
            state
                .read_message(&init, &mut payload_buf)
                .map_err(|e| NetError::WrongSpaceCode(e.to_string()))?;
            let len = state
                .write_message(&[], &mut msg_buf)
                .map_err(|e| NetError::HandshakeFailed(format!("bulk write msg2: {e}")))?;
            write_hs_packet(&mut stream, &msg_buf[..len]).await?;
        }
    } else {
        // 3-message XXpsk3: -> e / <- e, ee, s, es / -> s, se, psk
        if is_initiator {
            let len1 = state
                .write_message(&[], &mut msg_buf)
                .map_err(|e| NetError::HandshakeFailed(format!("bulk XX write msg1: {e}")))?;
            write_hs_packet(&mut stream, &msg_buf[..len1]).await?;
            let m2 = read_hs_packet(&mut stream).await?;
            if m2.len() != BULK_XXPSK3_MSG2_LEN {
                return Err(NetError::HandshakeFailed(format!(
                    "unexpected bulk XXpsk3 msg2 length ({} bytes)",
                    m2.len()
                )));
            }
            state
                .read_message(&m2, &mut payload_buf)
                .map_err(|e| NetError::WrongSpaceCode(e.to_string()))?;
            let len3 = state
                .write_message(&[], &mut msg_buf)
                .map_err(|e| NetError::HandshakeFailed(format!("bulk XX write msg3: {e}")))?;
            write_hs_packet(&mut stream, &msg_buf[..len3]).await?;
        } else {
            let m1 = read_hs_packet(&mut stream).await?;
            if m1.len() != BULK_XXPSK3_MSG1_LEN {
                return Err(NetError::HandshakeFailed(format!(
                    "unexpected bulk XXpsk3 msg1 length ({} bytes)",
                    m1.len()
                )));
            }
            state
                .read_message(&m1, &mut payload_buf)
                .map_err(|e| NetError::HandshakeFailed(format!("bulk XX read msg1: {e}")))?;
            let len2 = state
                .write_message(&[], &mut msg_buf)
                .map_err(|e| NetError::HandshakeFailed(format!("bulk XX write msg2: {e}")))?;
            write_hs_packet(&mut stream, &msg_buf[..len2]).await?;
            let m3 = read_hs_packet(&mut stream).await?;
            if m3.len() != BULK_XXPSK3_MSG3_LEN {
                return Err(NetError::HandshakeFailed(format!(
                    "unexpected bulk XXpsk3 msg3 length ({} bytes)",
                    m3.len()
                )));
            }
            state
                .read_message(&m3, &mut payload_buf)
                .map_err(|e| NetError::WrongSpaceCode(e.to_string()))?;
        }
    }

    let remote_static = state.get_remote_static().and_then(|s| s.try_into().ok());
    let hh_slice = state.get_handshake_hash();
    let mut handshake_hash = [0u8; 32];
    let copy_len = hh_slice.len().min(32);
    handshake_hash[..copy_len].copy_from_slice(&hh_slice[..copy_len]);

    let transport = state
        .into_stateless_transport_mode()
        .map_err(|e| NetError::HandshakeFailed(format!("bulk transition to transport: {e}")))?;

    Ok((
        BulkNoiseStream::new(stream, transport),
        handshake_hash,
        remote_static,
    ))
}

async fn write_hs_packet(stream: &mut TcpStream, data: &[u8]) -> Result<(), NetError> {
    let len = u16::try_from(data.len()).map_err(|_| NetError::FrameTooLarge {
        len: data.len(),
        max: MAX_BULK_HANDSHAKE_PACKET,
    })?;
    let mut frame = Vec::with_capacity(2 + data.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(data);
    stream.write_all(&frame).await?;
    stream.flush().await?;
    Ok(())
}

async fn read_hs_packet(stream: &mut TcpStream) -> Result<Vec<u8>, NetError> {
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr).await?;
    let len = u16::from_be_bytes(hdr) as usize;
    if len == 0 || len > MAX_BULK_HANDSHAKE_PACKET {
        return Err(NetError::HandshakeFailed(format!(
            "invalid bulk handshake length ({len} bytes)"
        )));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

/// Lower the calling OS thread's scheduling priority so bulk TCP/Noise/BLAKE3/disk I/O never
/// competes with high-priority input capture, UDP motion, or injection threads.
pub fn set_current_thread_low_priority() {
    #[cfg(windows)]
    {
        const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
        extern "system" {
            fn GetCurrentThread() -> *mut core::ffi::c_void;
            fn SetThreadPriority(hthread: *mut core::ffi::c_void, npriority: i32) -> i32;
        }
        // SAFETY: Standard Win32 thread priority call on the calling thread pseudo-handle.
        unsafe {
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
    }

    #[cfg(target_os = "macos")]
    {
        // `QOS_CLASS_UTILITY` = 0x11 (below default/user-initiated/user-interactive).
        const QOS_CLASS_UTILITY: u32 = 0x11;
        extern "C" {
            fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
        }
        // SAFETY: Standard macOS libpthread QoS API with scalar arguments.
        unsafe {
            let _ = pthread_set_qos_class_self_np(QOS_CLASS_UTILITY, 0);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::atomic::AtomicU64;
    use std::time::Instant;

    use seam_proto::{DisplayInfo, HostInfo, Os};
    use tokio::time::timeout;
    use uuid::Uuid;

    use super::*;
    use crate::membership::{
        create_initial_space_state, generate_member_psk, space_state_admit_member, IpBackoffConfig,
        NodeIdentity, SpaceMembership,
    };
    use crate::{
        NetConfig, NetEvent, NetNode, UdpFaultConfig, DEFAULT_PEER_TIMEOUT, DEFAULT_PING_INTERVAL,
        DEFAULT_UDP_FALLBACK_TIMEOUT, DEFAULT_UDP_KEEPALIVE_INTERVAL,
    };

    type ReceivedText = (HostId, u64, String, Option<String>);
    type ReceivedFile = (String, Vec<u8>, [u8; 32]);
    type FinishedTransfer = (HostId, u64, Result<(), String>);

    #[derive(Default)]
    struct TestBulkState {
        texts: Mutex<Vec<ReceivedText>>,
        images: Mutex<Vec<(HostId, u64, Vec<u8>)>>,
        files: Mutex<Vec<ReceivedFile>>,
        bytes_received: AtomicU64,
        finished: Mutex<Vec<FinishedTransfer>>,
        aborted_count: AtomicU64,
        notify: Notify,
    }

    struct TestHandler {
        max_bytes: u64,
        sink_discard: bool,
        state: Arc<TestBulkState>,
    }

    struct MemFileReceiver {
        discard: bool,
        entries: Vec<(String, Vec<u8>)>,
        current_idx: Option<usize>,
        state: Arc<TestBulkState>,
    }

    impl BulkFileReceiver for MemFileReceiver {
        fn begin_entry(&mut self, entry_idx: usize, entry: &BulkFileEntry) -> Result<(), String> {
            while self.entries.len() <= entry_idx {
                self.entries.push((String::new(), Vec::new()));
            }
            self.entries[entry_idx].0 = entry.rel_path.clone();
            self.current_idx = Some(entry_idx);
            Ok(())
        }

        fn write_chunk(&mut self, data: &[u8]) -> Result<(), String> {
            self.state
                .bytes_received
                .fetch_add(data.len() as u64, Ordering::Relaxed);
            if !self.discard {
                if let Some(idx) = self.current_idx {
                    self.entries[idx].1.extend_from_slice(data);
                }
            }
            Ok(())
        }

        fn finish_entry(&mut self, entry_idx: usize, blake3: [u8; 32]) -> Result<(), String> {
            if !self.discard {
                let (name, bytes) = std::mem::take(&mut self.entries[entry_idx]);
                self.state
                    .files
                    .lock()
                    .unwrap()
                    .push((name, bytes, blake3));
            }
            Ok(())
        }

        fn commit(self: Box<Self>) -> Result<(), String> {
            Ok(())
        }

        fn abort(self: Box<Self>) {
            self.state.aborted_count.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl BulkHandler for TestHandler {
        fn max_file_bytes(&self) -> u64 {
            self.max_bytes
        }

        fn accept_transfer(
            &self,
            _from: HostId,
            header: &BulkTransferHeader,
        ) -> Result<Option<Box<dyn BulkFileReceiver>>, String> {
            match header.payload {
                BulkPayloadHeader::Files { .. } => Ok(Some(Box::new(MemFileReceiver {
                    discard: self.sink_discard,
                    entries: Vec::new(),
                    current_idx: None,
                    state: Arc::clone(&self.state),
                }))),
                _ => Ok(None),
            }
        }

        fn on_inbound_progress(&self, _from: HostId, _transfer_id: u64, _bytes: u64, _total: u64) {}

        fn on_inline_text(
            &self,
            from: HostId,
            _transfer_id: u64,
            seq: u64,
            plain: String,
            html: Option<String>,
        ) {
            self.state
                .texts
                .lock()
                .unwrap()
                .push((from, seq, plain, html));
        }

        fn on_inline_image(&self, from: HostId, _transfer_id: u64, seq: u64, png: Vec<u8>) {
            self.state.images.lock().unwrap().push((from, seq, png));
        }

        fn on_inbound_finished(&self, from: HostId, transfer_id: u64, result: Result<(), String>) {
            self.state
                .finished
                .lock()
                .unwrap()
                .push((from, transfer_id, result));
            self.state.notify.notify_waiters();
        }
    }

    #[cfg(feature = "input-bench")]
    pub(crate) fn discard_node(id: HostId, identity: &NodeIdentity, psk: [u8; 32]) -> Arc<BulkNode> {
        Arc::new(BulkNode::start(id, BulkNoiseAuth::StaticPsk {
            local_private: *identity.noise_private(), psk,
        }, loopback_bind(), 0, Arc::new(TestHandler {
            max_bytes: 128 << 20, sink_discard: true, state: Arc::default(),
        })).unwrap())
    }

    fn loopback_bind() -> Option<SocketAddr> {
        Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
    }

    #[test]
    fn bulk_xxpsk3_inline_text_html_image_and_files_roundtrip() {
        let id_a = Uuid::from_u128(1001);
        let id_b = Uuid::from_u128(1002);
        let ident_a = NodeIdentity::generate();
        let ident_b = NodeIdentity::generate();
        let psk = generate_member_psk();

        let state_a = Arc::new(TestBulkState::default());
        let state_b = Arc::new(TestBulkState::default());

        let node_a = BulkNode::start(
            id_a,
            BulkNoiseAuth::StaticPsk {
                local_private: *ident_a.noise_private(),
                psk,
            },
            loopback_bind(),
            0,
            Arc::new(TestHandler {
                max_bytes: 64 * 1024 * 1024,
                sink_discard: false,
                state: Arc::clone(&state_a),
            }),
        )
        .unwrap();

        let node_b = BulkNode::start(
            id_b,
            BulkNoiseAuth::StaticPsk {
                local_private: *ident_b.noise_private(),
                psk,
            },
            loopback_bind(),
            0,
            Arc::new(TestHandler {
                max_bytes: 64 * 1024 * 1024,
                sink_discard: false,
                state: Arc::clone(&state_b),
            }),
        )
        .unwrap();

        let tok_a = node_a.register_peer(id_b, node_b.local_addr(), Some(*ident_b.noise_public()));
        // Exercise both orders of main-link registration and endpoint advertisement.
        node_b.set_peer_endpoint(id_a, node_a.local_port(), tok_a);
        let tok_b = node_b.register_peer(id_a, node_a.local_addr(), Some(*ident_a.noise_public()));
        node_a.set_peer_endpoint(id_b, node_b.local_port(), tok_b);
        let endpoint = node_b.runtime_handle().block_on(node_b.resolve_peer_outbound(id_a)).unwrap();
        assert_eq!((endpoint.addr, endpoint.token), (node_a.local_addr(), tok_a));

        // 1. Inline text + HTML.
        node_a
            .runtime_handle()
            .block_on(node_a.send_inline_text(
                id_b,
                1,
                10,
                "Text".into(),
                b"Hello Seam!".to_vec(),
                Some(b"<b>Hello Seam!</b>".to_vec()),
                None,
            ))
            .unwrap();
        assert!(node_a.peer_tx_bytes(id_b) > 0);
        let texts = state_b.texts.lock().unwrap().clone();
        assert_eq!(texts.len(), 1);
        assert_eq!(
            texts[0],
            (
                id_a,
                10,
                "Hello Seam!".to_string(),
                Some("<b>Hello Seam!</b>".to_string())
            )
        );

        // 2. Inline PNG (2 MiB).
        let img = vec![0x89u8; 2 * 1024 * 1024];
        node_a
            .runtime_handle()
            .block_on(node_a.send_inline_image(id_b, 2, 11, "shot.png".into(), img.clone(), None))
            .unwrap();
        let imgs = state_b.images.lock().unwrap().clone();
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].2, img);

        // 3. Multi-chunk file (> 1 MiB) with BLAKE3 check.
        let file_len = 2 * BULK_CHUNK_SIZE as u64 + 12345;
        let progress_bytes = Arc::new(AtomicU64::new(0));
        let pb = Arc::clone(&progress_bytes);
        node_a
            .runtime_handle()
            .block_on(node_a.send_files(
                id_b,
                3,
                12,
                "big.bin".into(),
                vec![OutboundFileSpec {
                    rel_path: "folder/big.bin".into(),
                    is_dir: false,
                    size: file_len,
                    source: Some(OutboundFileSource::Synthetic {
                        len: file_len,
                        seed: 0x33,
                    }),
                }],
                Some(Box::new(move |sent, _tot| {
                    pb.store(sent, Ordering::Relaxed);
                })),
            ))
            .unwrap();

        assert_eq!(progress_bytes.load(Ordering::Relaxed), file_len);
        let rx_files = state_b.files.lock().unwrap().clone();
        assert_eq!(rx_files.len(), 1);
        assert_eq!(rx_files[0].0, "folder/big.bin");
        assert_eq!(rx_files[0].1.len() as u64, file_len);
        assert_eq!(
            *blake3::hash(&rx_files[0].1).as_bytes(),
            rx_files[0].2,
            "received file must match verified BLAKE3 digest"
        );

        node_a.shutdown();
        node_b.shutdown();
    }

    #[test]
    fn bulk_rejects_unauthorized_peer_wrong_static_key_and_oversized_transfer() {
        let id_a = Uuid::from_u128(2001);
        let id_b = Uuid::from_u128(2002);
        let ident_a = NodeIdentity::generate();
        let ident_b = NodeIdentity::generate();
        let ident_evil = NodeIdentity::generate();
        let psk = generate_member_psk();

        let state_b = Arc::new(TestBulkState::default());
        let node_b = BulkNode::start(
            id_b,
            BulkNoiseAuth::StaticPsk {
                local_private: *ident_b.noise_private(),
                psk,
            },
            loopback_bind(),
            0,
            Arc::new(TestHandler {
                max_bytes: 512 * 1024, // 512 KiB strict receiver cap
                sink_discard: false,
                state: Arc::clone(&state_b),
            }),
        )
        .unwrap();

        // Wrong static key (impersonator knowing PSK and even token!) must be rejected.
        let node_evil = BulkNode::start(
            id_a,
            BulkNoiseAuth::StaticPsk {
                local_private: *ident_evil.noise_private(),
                psk,
            },
            loopback_bind(),
            0,
            Arc::new(TestHandler {
                max_bytes: 512 * 1024,
                sink_discard: false,
                state: Arc::new(TestBulkState::default()),
            }),
        )
        .unwrap();

        let tok_b = node_b.register_peer(id_a, node_evil.local_addr(), Some(*ident_a.noise_public()));
        node_evil.register_peer(id_b, node_b.local_addr(), Some(*ident_b.noise_public()));
        node_evil.set_peer_endpoint(id_b, node_b.local_port(), tok_b);

        let err_evil = node_evil
            .runtime_handle()
            .block_on(node_evil.send_inline_text(
                id_b,
                1,
                1,
                "Text".into(),
                b"spoof".to_vec(),
                None,
                None,
            ));
        assert!(err_evil.is_err(), "wrong static key must be rejected");

        // Legitimate peer A with wrong token must also be rejected.
        let node_a = BulkNode::start(
            id_a,
            BulkNoiseAuth::StaticPsk {
                local_private: *ident_a.noise_private(),
                psk,
            },
            loopback_bind(),
            0,
            Arc::new(TestHandler {
                max_bytes: 512 * 1024,
                sink_discard: false,
                state: Arc::new(TestBulkState::default()),
            }),
        )
        .unwrap();
        node_a.register_peer(id_b, node_b.local_addr(), Some(*ident_b.noise_public()));
        node_a.set_peer_endpoint(id_b, node_b.local_port(), [0xFF; 32]);
        let err_tok = node_a
            .runtime_handle()
            .block_on(node_a.send_inline_text(
                id_b,
                2,
                2,
                "Text".into(),
                b"bad-token".to_vec(),
                None,
                None,
            ));
        assert!(err_tok.is_err(), "wrong bulk token must be rejected");

        // Now give A the real token, and try sending a 2 MiB file exceeding B's 512 KiB cap.
        node_a.set_peer_endpoint(id_b, node_b.local_port(), tok_b);
        let err_cap = node_a
            .runtime_handle()
            .block_on(node_a.send_files(
                id_b,
                3,
                3,
                "too_big.bin".into(),
                vec![OutboundFileSpec {
                    rel_path: "too_big.bin".into(),
                    is_dir: false,
                    size: 2 * 1024 * 1024,
                    source: Some(OutboundFileSource::Synthetic {
                        len: 2 * 1024 * 1024,
                        seed: 7,
                    }),
                }],
                None,
            ));
        assert!(err_cap.is_err(), "receiver must enforce size cap before streaming");
        assert_eq!(state_b.bytes_received.load(Ordering::Relaxed), 0);

        node_evil.shutdown();
        node_a.shutdown();
        node_b.shutdown();
    }

    /// End-to-end loopback measurement proving that streaming a 1 GiB encrypted file over the
    /// separate low-priority bulk TCP lane (1 MiB chunks + Noise XXpsk3 + BLAKE3) does NOT raise
    /// UDP motion latency on the main peer link.
    #[tokio::test]
    async fn bulk_1gb_loopback_transfer_does_not_raise_udp_motion_latency() {
        let ident_a = NodeIdentity::generate();
        let ident_b = NodeIdentity::generate();
        let host_a = HostInfo {
            id: Uuid::from_u128(9001),
            name: "BenchBulkA".to_string(),
            os: Os::Windows,
            displays: vec![DisplayInfo {
                id: 1,
                name: "Primary".to_string(),
                local_x: 0,
                local_y: 0,
                width: 1920,
                height: 1080,
                scale: 1.0,
                primary: true,
            }],
        };
        let host_b = HostInfo {
            id: Uuid::from_u128(9002),
            name: "BenchBulkB".to_string(),
            os: Os::MacOs,
            displays: vec![DisplayInfo {
                id: 2,
                name: "Primary".to_string(),
                local_x: 0,
                local_y: 0,
                width: 1920,
                height: 1080,
                scale: 1.0,
                primary: true,
            }],
        };

        let mut space = create_initial_space_state(&host_a, "BulkBench".into(), false, &ident_a);
        space = space_state_admit_member(&space, &host_b, *ident_b.noise_public(), &ident_a).unwrap();
        let member_psk = generate_member_psk();

        let mem_a = SpaceMembership {
            space_state: space.clone(),
            member_psk,
            join_psk: None,
            join_code_tag_hex: None,
            is_owner: true,
        };
        let mem_b = SpaceMembership {
            space_state: space,
            member_psk,
            join_psk: None,
            join_code_tag_hex: None,
            is_owner: false,
        };

        let make_cfg = |host, ident, mem| NetConfig {
            host,
            identity: ident,
            membership: mem,
            port: 0,
            bind_addr: loopback_bind(),
            enable_mdns: false,
            ping_interval: DEFAULT_PING_INTERVAL,
            peer_timeout: DEFAULT_PEER_TIMEOUT,
            udp_keepalive_interval: DEFAULT_UDP_KEEPALIVE_INTERVAL,
            udp_fallback_timeout: DEFAULT_UDP_FALLBACK_TIMEOUT,
            udp_fault: UdpFaultConfig::default(),
            ip_backoff: IpBackoffConfig::default(),
        };

        let (net_a, mut rx_a) = NetNode::start(make_cfg(host_a.clone(), ident_a.clone(), mem_a))
            .await
            .unwrap();
        let probes = Arc::new(transfer_bench::Probes::new());
        let motion = Arc::clone(&probes);
        let (net_b, mut rx_b) = NetNode::start_with_input_handler(
            make_cfg(host_b.clone(), ident_b.clone(), mem_b),
            move |_, event| {
                if let crate::NetInputEvent::Motion(m) = event {
                    motion.record_motion(m);
                }
            },
        )
        .await
        .unwrap();

        net_a.connect_manual(net_b.local_addr());

        async fn wait_conn(
            rx: &mut tokio::sync::mpsc::Receiver<NetEvent>,
        ) -> crate::PeerHandle {
            timeout(Duration::from_secs(5), async {
                while let Some(ev) = rx.recv().await {
                    match ev {
                        NetEvent::PeerConnected { sender, .. } => return sender,
                        NetEvent::DialError { addr, error, .. } => {
                            panic!("unexpected DialError from {addr}: {error}");
                        }
                        _ => {}
                    }
                }
                panic!("channel closed");
            })
            .await
            .unwrap()
        }
        let sender_a = wait_conn(&mut rx_a).await;
        let _sender_b = wait_conn(&mut rx_b).await;

        let udp_deadline = Instant::now() + Duration::from_secs(2);
        while !sender_a.is_udp_active() && Instant::now() < udp_deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(sender_a.is_udp_active(), "UDP must be active before bench");

        // 1. Baseline UDP 250 Hz motion latency (1 second, idle).
        let baseline = net_a
            .bench_peer(host_b.id, Duration::from_secs(1), Duration::from_millis(4))
            .await
            .unwrap();

        // 2. Start separate BulkNodes (dedicated low-priority `seam-bulk-io` runtimes).
        // Stream a full 1 GiB (1024 MiB) in release builds (or when `SEAM_BULK_BENCH_MB` is set),
        // and 32 MiB in unoptimized debug `cargo test --workspace` runs so debug tests stay fast.
        let default_mb: u64 = if cfg!(debug_assertions) { 32 } else { 1024 };
        let bench_mb: u64 = std::env::var("SEAM_BULK_BENCH_MB")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .filter(|&v| v > 0)
            .unwrap_or(default_mb);
        let transfer_bytes: u64 = bench_mb * 1024 * 1024;
        let rx_state_b = Arc::new(TestBulkState::default());
        let bulk_a = Arc::new(
            BulkNode::start(
                host_a.id,
                BulkNoiseAuth::StaticPsk {
                    local_private: *ident_a.noise_private(),
                    psk: member_psk,
                },
                loopback_bind(),
                0,
                Arc::new(TestHandler {
                    max_bytes: transfer_bytes * 2,
                    sink_discard: true,
                    state: Arc::new(TestBulkState::default()),
                }),
            )
            .unwrap(),
        );
        let bulk_b = Arc::new(
            BulkNode::start(
                host_b.id,
                BulkNoiseAuth::StaticPsk {
                    local_private: *ident_b.noise_private(),
                    psk: member_psk,
                },
                loopback_bind(),
                0,
                Arc::new(TestHandler {
                    max_bytes: transfer_bytes * 2,
                    sink_discard: true,
                    state: Arc::clone(&rx_state_b),
                }),
            )
            .unwrap(),
        );
        let tok_b = bulk_b.register_peer(
            host_a.id,
            bulk_a.local_addr(),
            Some(*ident_a.noise_public()),
        );
        let _tok_a = bulk_a.register_peer(
            host_b.id,
            bulk_b.local_addr(),
            Some(*ident_b.noise_public()),
        );
        bulk_a.set_peer_endpoint(host_b.id, bulk_b.local_port(), tok_b);
        bulk_a.set_peer_link(sender_a.clone());

        if std::env::var_os("SEAM_TRANSFER_MATRIX").is_some() {
            transfer_bench::run(
                &bulk_a,
                &net_b,
                sender_a,
                probes,
                transfer_bytes,
                &rx_state_b.bytes_received,
            )
            .await;
            bulk_a.shutdown();
            bulk_b.shutdown();
            net_a.shutdown();
            net_b.shutdown();
            return;
        }

        // 3. Stream `bench_mb` MiB (1 MiB chunks, XXpsk3 Noise + BLAKE3 on both sides)
        //    concurrently with a 250 Hz UDP motion benchmark!
        let bulk_a_send = Arc::clone(&bulk_a);
        let target_b = host_b.id;
        let xfer_start = Instant::now();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<(Result<(), NetError>, Duration)>();
        bulk_a.runtime_handle().spawn(async move {
            let res = bulk_a_send
                .send_files(
                    target_b,
                    99,
                    1,
                    "1gb_payload.bin".into(),
                    vec![OutboundFileSpec {
                        rel_path: "1gb_payload.bin".into(),
                        is_dir: false,
                        size: transfer_bytes,
                        source: Some(OutboundFileSource::Synthetic {
                            len: transfer_bytes,
                            seed: 0xAB,
                        }),
                    }],
                    None,
                )
                .await;
            let _ = done_tx.send((res, xfer_start.elapsed()));
        });

        // Start the loaded probe when the receiver has actually consumed payload.
        // Charge both startup and completion to the same transfer deadline.
        let transfer_deadline = tokio::time::Instant::from_std(xfer_start)
            + Duration::from_secs(30 + bench_mb);
        tokio::time::timeout_at(transfer_deadline, async {
            while rx_state_b.bytes_received.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("bulk benchmark received no payload");
        let under_load = net_a
            .bench_peer(host_b.id, Duration::from_secs(1), Duration::from_millis(4))
            .await
            .unwrap();

        let (xfer_res, xfer_elapsed) = tokio::time::timeout_at(transfer_deadline, done_rx)
            .await.expect("bulk benchmark did not finish").unwrap();
        xfer_res.expect("bulk transfer must succeed with verified BLAKE3");
        assert_eq!(
            rx_state_b.bytes_received.load(Ordering::Relaxed),
            transfer_bytes
        );

        let throughput_mbs = (transfer_bytes as f64 / (1024.0 * 1024.0)) / xfer_elapsed.as_secs_f64();
        println!(
            "{bench_mb} MiB bulk transfer (XXpsk3 + 1MiB chunks + BLAKE3): {:.2} s ({:.1} MiB/s)",
            xfer_elapsed.as_secs_f64(),
            throughput_mbs
        );
        println!(
            "UDP bench BASELINE      (250Hz, 1s): p50={:.1}µs p99={:.1}µs max={:.1}µs jitter_p99={:.1}µs gaps>8ms={} gaps>16ms={}",
            baseline.rtt.p50_us,
            baseline.rtt.p99_us,
            baseline.rtt.max_us,
            baseline.inter_arrival_jitter.p99_us,
            baseline.gaps_over_8ms,
            baseline.gaps_over_16ms
        );
        println!(
            "UDP bench UNDER {bench_mb}MiB (250Hz, 1s): p50={:.1}µs p99={:.1}µs max={:.1}µs jitter_p99={:.1}µs gaps>8ms={} gaps>16ms={}",
            under_load.rtt.p50_us,
            under_load.rtt.p99_us,
            under_load.rtt.max_us,
            under_load.inter_arrival_jitter.p99_us,
            under_load.gaps_over_8ms,
            under_load.gaps_over_16ms
        );

        assert_eq!(under_load.transport, "udp");
        assert!(
            under_load.rtt.p50_us < 2000.0,
            "UDP p50 RTT under 1 GiB bulk load must remain < 2 ms, got {:.1} µs",
            under_load.rtt.p50_us
        );
        assert!(
            under_load.rtt.p99_us < 10_000.0,
            "UDP p99 RTT under 1 GiB bulk load spiked too high: {:.1} µs",
            under_load.rtt.p99_us
        );

        bulk_a.shutdown();
        bulk_b.shutdown();
        net_a.shutdown();
        net_b.shutdown();
    }

    #[test]
    fn bulk_blake3_mismatch_triggers_receiver_abort() {
        let id_a = Uuid::from_u128(3001);
        let id_b = Uuid::from_u128(3002);
        let psk = [0x42u8; 32];
        let state_b = Arc::new(TestBulkState::default());

        let node_b = BulkNode::start(
            id_b,
            BulkNoiseAuth::Psk(psk),
            loopback_bind(),
            0,
            Arc::new(TestHandler {
                max_bytes: 16 * 1024 * 1024,
                sink_discard: false,
                state: Arc::clone(&state_b),
            }),
        )
        .unwrap();

        let tok_b = node_b.register_peer(id_a, node_b.local_addr(), None);

        // Manually connect as authenticated peer A and send a file with a deliberately wrong
        // BLAKE3 trailer -> receiver must reject, return BulkFinalAck::Error, and call abort()!
        let addr_b = node_b.local_addr();
        let err = node_b.runtime_handle().block_on(async move {
            let mut stream = dial_bulk_authenticated(
                addr_b,
                id_a,
                id_b,
                &BulkNoiseAuth::Psk(psk),
                &tok_b,
                None,
            )
            .await
            .unwrap();

            let payload = b"corrupted payload bytes";
            let header = BulkTransferHeader {
                transfer_id: 77,
                seq: 1,
                summary_name: "bad.bin".into(),
                total_bytes: payload.len() as u64,
                payload: BulkPayloadHeader::Files {
                    entries: vec![BulkFileEntry {
                        rel_path: "bad.bin".into(),
                        is_dir: false,
                        size: payload.len() as u64,
                    }],
                    total_bytes: payload.len() as u64,
                },
            };
            stream.write_control(&header).await.unwrap();
            assert_eq!(
                stream.read_control::<BulkDecision>().await.unwrap(),
                BulkDecision::Accept
            );
            stream
                .write_control_no_flush(&BulkChunkHeader {
                    chunk_len: payload.len() as u32,
                })
                .await
                .unwrap();
            stream.write_bulk_bytes(payload).await.unwrap();
            // Deliberately bogus BLAKE3 digest.
            stream
                .write_control(&BulkFileTrailer { blake3: [0xFF; 32] })
                .await
                .unwrap();
            stream.read_control::<BulkFinalAck>().await.unwrap()
        });

        assert!(
            matches!(err, BulkFinalAck::Error(ref msg) if msg.contains("BLAKE3")),
            "expected BLAKE3 mismatch error, got {err:?}"
        );
        assert_eq!(state_b.aborted_count.load(Ordering::Relaxed), 1);
        assert!(state_b.files.lock().unwrap().is_empty());

        node_b.shutdown();
    }

    /// The private mark of a clipboard item travels as the name of its transfer. The header is
    /// the one 0.8.5 writes and reads, byte for byte; only the text of the name differs, and an
    /// older version shows that text and does nothing else with it.
    #[test]
    fn a_marked_transfer_header_is_the_old_header_with_another_name() {
        let header = |name: &str| BulkTransferHeader {
            transfer_id: 7,
            seq: 9,
            summary_name: name.into(),
            total_bytes: 5,
            payload: BulkPayloadHeader::InlineText { plain_len: 5, html_len: 0 },
        };
        // As 0.8.5 sends a text: two numbers, the length of the name and the name, the size,
        // then the kind of payload with its two lengths.
        let old: &[u8] = &[7, 9, 4, b'T', b'e', b'x', b't', 5, 0, 5, 0];
        assert_eq!(postcard::to_allocvec(&header("Text")).unwrap(), old);
        assert_eq!(postcard::from_bytes::<BulkTransferHeader>(old).unwrap(), header("Text"));

        for name in ["Private text", "Copied text", "Private image.png", "Copied image.png"] {
            let mut marked = vec![7, 9, name.len() as u8];
            marked.extend_from_slice(name.as_bytes());
            marked.extend_from_slice(&[5, 0, 5, 0]);
            assert_eq!(postcard::to_allocvec(&header(name)).unwrap(), marked, "{name}");
            assert_eq!(postcard::from_bytes::<BulkTransferHeader>(&marked).unwrap(), header(name));
            assert!(validate_header_caps(&header(name), 1024).is_ok(), "{name} is within every version's limit");
        }
    }

    #[test]
    fn bulk_rejects_zero_byte_noise_frame_and_fuzz_headers_never_panic() {
        // 1. Fuzz BulkTransferHeader postcard decoder + validate_header_caps.
        let mut state: u64 = 0x517C_C1B7_2722_0A95;
        let mut next_u64 = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for _ in 0..1000 {
            let len = (next_u64() as usize) % 256;
            let mut buf = vec![0u8; len];
            for b in &mut buf {
                *b = (next_u64() & 0xFF) as u8;
            }
            if let Ok((hdr, rest)) = postcard::take_from_bytes::<BulkTransferHeader>(&buf) {
                if rest.is_empty() {
                    let _ = validate_header_caps(&hdr, 1024 * 1024);
                }
            }
        }

        // Oversized summary_name rejected before any allocation.
        let bad_summary = BulkTransferHeader {
            transfer_id: 1,
            seq: 1,
            summary_name: "A".repeat(MAX_BULK_SUMMARY_NAME_BYTES + 1),
            total_bytes: 4,
            payload: BulkPayloadHeader::InlineText {
                plain_len: 4,
                html_len: 0,
            },
        };
        assert!(validate_header_caps(&bad_summary, 1024).is_err());

        // 2. Zero-byte Noise transport frame (ct_len == AEAD_TAG_LEN) must be rejected immediately
        //    instead of spinning forever inside read_control / read_bulk_exact.
        let id_a = Uuid::from_u128(3101);
        let id_b = Uuid::from_u128(3102);
        let psk = [0x55u8; 32];
        let state_b = Arc::new(TestBulkState::default());

        let node_b = BulkNode::start(
            id_b,
            BulkNoiseAuth::Psk(psk),
            loopback_bind(),
            0,
            Arc::new(TestHandler {
                max_bytes: 16 * 1024 * 1024,
                sink_discard: false,
                state: Arc::clone(&state_b),
            }),
        )
        .unwrap();
        let tok_b = node_b.register_peer(id_a, node_b.local_addr(), None);
        let addr_b = node_b.local_addr();

        let res = node_b.runtime_handle().block_on(async move {
            let mut stream = dial_bulk_authenticated(
                addr_b,
                id_a,
                id_b,
                &BulkNoiseAuth::Psk(psk),
                &tok_b,
                None,
            )
            .await
            .unwrap();
            // Send a valid empty (0-byte plaintext -> 16-byte tag) Noise frame!
            stream.write_noise_frame(&[]).await.unwrap();
            stream.flush().await.unwrap();
            timeout(Duration::from_secs(2), stream.read_control::<BulkDecision>()).await
        });
        // Server must close/reject quickly instead of hanging until BULK_IO_TIMEOUT (30s).
        assert!(
            matches!(res, Ok(Err(_))),
            "expected prompt rejection of 0-byte bulk Noise frame, got {res:?}"
        );

        node_b.shutdown();
    }

    #[test]
    fn rapid_back_to_back_sequential_bulk_transfers_never_hit_per_peer_slot_race() {
        let id_a = Uuid::from_u128(3201);
        let id_b = Uuid::from_u128(3202);
        let psk = [0x66u8; 32];
        let state_a = Arc::new(TestBulkState::default());
        let state_b = Arc::new(TestBulkState::default());

        let node_a = BulkNode::start(
            id_a,
            BulkNoiseAuth::Psk(psk),
            loopback_bind(),
            0,
            Arc::new(TestHandler {
                max_bytes: 16 * 1024 * 1024,
                sink_discard: false,
                state: Arc::clone(&state_a),
            }),
        )
        .unwrap();
        let node_b = BulkNode::start(
            id_b,
            BulkNoiseAuth::Psk(psk),
            loopback_bind(),
            0,
            Arc::new(TestHandler {
                max_bytes: 16 * 1024 * 1024,
                sink_discard: false,
                state: Arc::clone(&state_b),
            }),
        )
        .unwrap();

        let tok_b = node_b.register_peer(id_a, node_a.local_addr(), None);
        node_a.register_peer(id_b, node_b.local_addr(), None);
        node_a.set_peer_endpoint(id_b, node_b.local_addr().port(), tok_b);

        // Execute 12 consecutive back-to-back transfers (> MAX_CONCURRENT_BULK_TRANSFERS_PER_PEER)
        // with zero sleep between them; releasing peer_guard before FinalAck guarantees zero
        // spurious "per-peer bulk limit reached" rejections.
        node_a.runtime_handle().block_on(async {
            for seq in 1..=12u64 {
                node_a
                    .send_inline_text(
                        id_b,
                        seq,
                        seq,
                        format!("rapid-{seq}"),
                        format!("payload-{seq}").into_bytes(),
                        None,
                        None,
                    )
                    .await
                    .unwrap_or_else(|e| panic!("rapid transfer {seq} failed: {e}"));
            }
        });

        assert_eq!(state_b.texts.lock().unwrap().len(), 12);
        node_a.shutdown();
        node_b.shutdown();
    }

    #[test]
    fn input_activity_engages_bulk_rate_cap() {
        let id_a = Uuid::from_u128(0xB401);
        let id_b = Uuid::from_u128(0xB402);
        let psk = [0x61u8; 32];
        let state_a = Arc::new(TestBulkState::default());
        let state_b = Arc::new(TestBulkState::default());

        let node_a = BulkNode::start(
            id_a,
            BulkNoiseAuth::Psk(psk),
            loopback_bind(),
            0,
            Arc::new(TestHandler {
                max_bytes: 16 * 1024 * 1024,
                sink_discard: false,
                state: Arc::clone(&state_a),
            }),
        )
        .unwrap();
        let node_b = BulkNode::start(
            id_b,
            BulkNoiseAuth::Psk(psk),
            loopback_bind(),
            0,
            Arc::new(TestHandler {
                max_bytes: 16 * 1024 * 1024,
                sink_discard: false,
                state: Arc::clone(&state_b),
            }),
        )
        .unwrap();

        let tok_b = node_b.register_peer(id_a, node_a.local_addr(), None);
        node_a.register_peer(id_b, node_b.local_addr(), None);
        node_a.set_peer_endpoint(id_b, node_b.local_addr().port(), tok_b);

        // Cap to 1 MiB/s while input is active and send 256 KiB -> should take >= ~180 ms.
        node_a.set_input_active_rate_cap_bps(1024 * 1024);
        node_a.notify_input_activity();

        let start = Instant::now();
        let payload = vec![b'z'; 256 * 1024];
        node_a.runtime_handle().block_on(async {
            node_a
                .send_inline_text(id_b, 1, 1, "paced".into(), payload, None, None)
                .await
                .unwrap();
        });
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(150),
            "expected bulk pacing >= 150 ms while input active, got {elapsed:?}"
        );

        node_a.shutdown();
        node_b.shutdown();
    }

    #[test]
    fn inbound_rate_budget_allows_bad_wifi_at_pacer_floor_and_aborts_slow_loris() {
        let mut budget = InboundRateBudget::new(
            BULK_TRANSFER_BASE_GRACE,
            BULK_MIN_SUSTAINED_BYTES_PER_SEC,
        );
        let t0 = budget.started_at;

        // Simulate bad Wi-Fi with 100 ms stalls and pacing at the 128 KiB/s floor (effective
        // ~64 KiB/s across stalls): after 300 s, ~19.2 MiB received -> plenty of budget left.
        let mut t = t0;
        for _ in 0..300 {
            t += Duration::from_secs(1);
            budget.record_bytes(64 * 1024);
            assert!(
                budget.remaining(t).is_some(),
                "legitimate transfer at half of 128 KiB/s floor must never be cut off"
            );
        }

        // Simulate slow-loris trickle (1 byte every 25s, never tripping 30s idle timeout):
        // must be cut off right after the 60s base grace window.
        let mut trickle = InboundRateBudget::new(
            BULK_TRANSFER_BASE_GRACE,
            BULK_MIN_SUSTAINED_BYTES_PER_SEC,
        );
        let s0 = trickle.started_at;
        trickle.record_bytes(1);
        assert!(trickle.remaining(s0 + Duration::from_secs(25)).is_some());
        trickle.record_bytes(1);
        assert!(trickle.remaining(s0 + Duration::from_secs(50)).is_some());
        trickle.record_bytes(1);
        assert!(
            trickle.remaining(s0 + Duration::from_secs(61)).is_none(),
            "1-byte-every-25s trickle must be cut off after base grace"
        );
    }

    #[test]
    fn inbound_slow_loris_bulk_transfer_is_aborted_and_releases_slot() {
        let psk = [0x66u8; 32];
        let id_a = Uuid::from_u128(0x6001);
        let id_b = Uuid::from_u128(0x6002);
        let state_b = Arc::new(TestBulkState::default());

        let node_b = BulkNode::start(
            id_b,
            BulkNoiseAuth::Psk(psk),
            loopback_bind(),
            0,
            Arc::new(TestHandler {
                max_bytes: 16 * 1024 * 1024,
                sink_discard: true,
                state: Arc::clone(&state_b),
            }),
        )
        .unwrap();
        // Tight test grace (150ms) so the test finishes quickly without waiting 60s.
        node_b.set_inbound_rate_policy_for_test(
            Duration::from_millis(150),
            BULK_MIN_SUSTAINED_BYTES_PER_SEC,
        );
        let tok_b = node_b.register_peer(id_a, node_b.local_addr(), None);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut stream = dial_bulk_authenticated(
                node_b.local_addr(),
                id_a,
                id_b,
                &BulkNoiseAuth::Psk(psk),
                &tok_b,
                None,
            )
            .await
            .unwrap();

            let header = BulkTransferHeader {
                transfer_id: 1,
                seq: 1,
                summary_name: "slowloris.bin".into(),
                total_bytes: 64 * 1024,
                payload: BulkPayloadHeader::InlineText {
                    plain_len: 64 * 1024,
                    html_len: 0,
                },
            };
            stream.write_control(&header).await.unwrap();
            let decision: BulkDecision = stream.read_control().await.unwrap();
            assert!(matches!(decision, BulkDecision::Accept));

            // Trickle 1 byte every 50 ms (20 B/s << 16 KiB/s floor) without ever tripping 30s idle.
            let started = Instant::now();
            let mut aborted = false;
            for _ in 0..20 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if stream.write_noise_frame(b"x").await.is_err()
                    || stream.flush().await.is_err()
                {
                    aborted = true;
                    break;
                }
                if !state_b.finished.lock().unwrap().is_empty() {
                    aborted = true;
                    break;
                }
            }
            assert!(
                aborted,
                "slow-loris bulk transfer must be aborted by sustained-rate budget (elapsed {:?})",
                started.elapsed()
            );

            // Wait briefly for server handler to record failure and release the peer slot.
            let deadline = Instant::now() + Duration::from_secs(2);
            while state_b.finished.lock().unwrap().is_empty() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let finished = state_b.finished.lock().unwrap().clone();
            assert!(
                matches!(finished.first(), Some((_, 1, Err(_)))),
                "expected aborted inbound transfer result, got {finished:?}"
            );
            assert_eq!(
                node_b
                    .shared
                    .inflight_transfers_by_peer
                    .lock()
                    .unwrap()
                    .get(&id_a)
                    .copied()
                    .unwrap_or(0),
                0,
                "aborted slow-loris transfer must release its per-peer slot"
            );
        });

        node_b.shutdown();
    }
}

#[cfg(test)]
#[path = "transfer_bench.rs"]
mod transfer_bench;

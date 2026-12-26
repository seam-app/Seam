use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use seam_proto::{decode_message, Message, MAX_FRAME_SIZE};
use sha2::{Digest, Sha256};
use snow::StatelessTransportState;
use socket2::{Domain, Protocol, SockAddr, Socket, TcpKeepalive, Type};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use zeroize::{Zeroize, Zeroizing};

#[cfg(feature = "input-bench")]
use crate::input_trace::{self, Stage};
#[cfg(all(test, feature = "input-bench"))]
use crate::node::connection_bench::{control_mark, ControlStage};
use crate::NetError;

/// Default Seam peer TCP listening port.
pub const DEFAULT_PORT: u16 = 24800;

/// Connection mode byte for an existing authorized member-to-member link (uses `member_psk`).
pub const CONN_MODE_MEMBER: u8 = 0x01;

/// Connection mode byte for a new computer requesting admission to a Space (runs SPAKE2 over
/// `join_psk` before Noise `XXpsk3`).
pub const CONN_MODE_JOIN: u8 = 0x02;

/// Fixed wire length of a SPAKE2 (`Ed25519Group`) message: 1-byte side tag (`'A'`/`'B'`) plus
/// 32-byte compressed Ed25519 point.
pub const SPAKE2_MSG_LEN: usize = 33;

/// SPAKE2 side tag byte emitted by `Spake2::start_a` (the joining initiator).
const SPAKE2_SIDE_A: u8 = b'A';

/// Explicit asymmetric SPAKE2 identity for the joining initiator (protocol v8).
///
/// The mDNS `code_tag` is intentionally not mixed into `id_a`/`id_b`: `join_psk` already commits
/// cryptographically to the normalized join code via Argon2id and is hashed into the SPAKE2
/// transcript, so keeping identities fixed to role+version avoids threading optional discovery
/// metadata into the transport layer and keeps existing owner configs migrating cleanly.
const SPAKE2_ID_INITIATOR: &[u8] = b"seam-join-initiator-v8";

/// Explicit asymmetric SPAKE2 identity for the Space owner responder (protocol v8).
const SPAKE2_ID_OWNER: &[u8] = b"seam-join-owner-v8";

/// Domain-separation prefix for deriving the 32-byte Noise `XXpsk3` PSK from the 32-byte SPAKE2
/// session key. Raw `join_psk` is intentionally NOT mixed alongside the SPAKE2 output.
const JOIN_NOISE_PSK_DOMAIN: &[u8] = b"seam-join-noise-psk-v8\0";

/// Derive the 32-byte Noise `XXpsk3` join PSK from the 32-byte SPAKE2 shared key using a
/// domain-separated SHA-256 hash.
fn derive_join_noise_psk(spake2_key: &[u8]) -> Zeroizing<[u8; 32]> {
    let mut hasher = Sha256::new();
    hasher.update(JOIN_NOISE_PSK_DOMAIN);
    hasher.update(spake2_key);
    let out: [u8; 32] = hasher.finalize().into();
    Zeroizing::new(out)
}

/// Noise protocol pattern: mutual static X25519 authentication + PSK mixed in message 3
/// (`-> e`, `<- e, ee, s, es`, `-> s, se, psk`) with ChaChaPoly + BLAKE2s.
pub const NOISE_PATTERN: &str = "Noise_XXpsk3_25519_ChaChaPoly_BLAKE2s";

/// Noise specification hard limit on ciphertext length per transport message.
pub const MAX_NOISE_MESSAGE: usize = 65_535;

/// Poly1305 AEAD authentication tag length in bytes.
const AEAD_TAG_LEN: usize = 16;

/// Maximum plaintext bytes per Noise transport frame (`65535 - 16`).
pub const MAX_NOISE_PLAINTEXT: usize = MAX_NOISE_MESSAGE - AEAD_TAG_LEN;

/// Chunk header flag byte: final chunk of a message.
const CHUNK_FINAL: u8 = 0x00;

/// Chunk header flag byte: more chunks follow for this message.
const CHUNK_MORE: u8 = 0x01;

/// Maximum postcard payload bytes carried per Noise frame (`65519 - 1 = 65518`).
const MAX_CHUNK_PAYLOAD: usize = MAX_NOISE_PLAINTEXT - 1;

/// Maximum Noise transport chunks permitted for a single reassembled [`Message`]
/// (`MAX_FRAME_SIZE = 65536` fits in at most 2 full chunks; 4 provides safe headroom while
/// preventing zero/tiny-chunk CPU spin DoS).
const MAX_CHUNKS_PER_MESSAGE: usize = 4;

/// Timeout for completing the Noise handshake and Hello/Join exchange.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);

/// Exact ciphertext lengths for Noise `XXpsk3` with empty payloads (per Noise Rev 34 §9.2,
/// `e` in a PSK handshake calls `MixKey(e)` which initializes `k`, so msg 1 carries a 16-byte
/// AEAD tag on its empty payload):
/// - msg 1 (`-> e`): 32 + 16 = 48 bytes
/// - msg 2 (`<- e, ee, s, es`): 32 + (32 + 16) + 16 = 96 bytes
/// - msg 3 (`-> s, se, psk`): (32 + 16) + 16 = 64 bytes
const NOISE_XXPSK3_MSG1_LEN: usize = 48;
const NOISE_XXPSK3_MSG2_LEN: usize = 96;
const NOISE_XXPSK3_MSG3_LEN: usize = 64;

/// Maximum valid handshake packet length (guards against non-Noise scanners such as HTTP/TLS
/// before allocating or waiting for large bogus lengths).
const MAX_HANDSHAKE_PACKET_LEN: usize = 256;

/// Timeout for a single TCP write so a half-open socket never stalls the writer indefinitely,
/// sized to match `DEFAULT_PEER_TIMEOUT` so brief Wi-Fi stalls do not drop the link.
const WRITE_TIMEOUT: Duration = Duration::from_secs(4);

/// Completed Noise `XXpsk3` handshake output.
pub struct HandshakeResult {
    pub reader: NoiseReader,
    pub writer: NoiseWriter,
    /// 32-byte BLAKE2s Noise handshake hash binding protocol, ephemerals, static keys, and PSK.
    pub handshake_hash: [u8; 32],
    /// Authenticated 32-byte X25519 static public key of the remote peer.
    pub remote_static_pub: [u8; 32],
    /// Negotiated connection mode (`CONN_MODE_MEMBER` or `CONN_MODE_JOIN`).
    pub mode: u8,
}

/// Bind a TCP listener with `SO_REUSEADDR` and dual-stack IPv4+IPv6 support when `bind_addr` is `None`.
pub fn bind_listener(bind_addr: Option<SocketAddr>, port: u16) -> Result<TcpListener, NetError> {
    if let Some(addr) = bind_addr {
        return bind_exact(addr);
    }

    let v6_addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), port);
    match bind_dual_stack(v6_addr) {
        Ok(listener) => Ok(listener),
        Err(v6_err) => {
            tracing::debug!(
                error = %v6_err,
                port,
                "dual-stack IPv6 bind failed; falling back to IPv4"
            );
            let v4_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), port);
            bind_exact(v4_addr)
        }
    }
}

fn bind_dual_stack(addr: SocketAddr) -> Result<TcpListener, NetError> {
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    socket.set_only_v6(false)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SockAddr::from(addr))?;
    socket.listen(128)?;
    let std_listener: std::net::TcpListener = socket.into();
    Ok(TcpListener::from_std(std_listener)?)
}

fn bind_exact(addr: SocketAddr) -> Result<TcpListener, NetError> {
    let domain = match addr {
        SocketAddr::V4(_) => Domain::IPV4,
        SocketAddr::V6(_) => Domain::IPV6,
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SockAddr::from(addr))?;
    socket.listen(128)?;
    let std_listener: std::net::TcpListener = socket.into();
    Ok(TcpListener::from_std(std_listener)?)
}

/// Configure low-latency TCP options (`TCP_NODELAY`, DSCP EF, moderate socket buffers, and OS
/// keepalive) on a connected control/input stream.
pub fn configure_tcp_stream(stream: &TcpStream) -> Result<(), NetError> {
    stream.set_nodelay(true)?;
    let is_ipv6 = stream.local_addr().is_ok_and(|a| a.is_ipv6());
    let sock_ref = socket2::SockRef::from(stream);
    crate::qos::set_socket_service_type(&sock_ref, crate::qos::ServiceType::Control);
    crate::qos::set_sock_ref_dscp(&sock_ref, is_ipv6, crate::qos::DSCP_EF);
    // Moderate control TCP buffers prevent bufferbloat while comfortably holding bursts.
    let _ = sock_ref.set_send_buffer_size(64 * 1024);
    let _ = sock_ref.set_recv_buffer_size(64 * 1024);
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(5))
        .with_interval(Duration::from_secs(1));
    if let Err(err) = sock_ref.set_tcp_keepalive(&keepalive) {
        tracing::debug!(error = %err, "failed to configure TCP keepalive");
    }
    Ok(())
}

/// Perform the control handshake as the initiator (dialing peer):
/// - `CONN_MODE_MEMBER` (`0x01`): Noise `XXpsk3(member_psk)` with the 1-byte mode prefix on msg 1.
/// - `CONN_MODE_JOIN` (`0x02`): 2-message asymmetric SPAKE2 (`Ed25519Group`) prelude over
///   `join_psk` (prefixed with `CONN_MODE_JOIN`), followed by Noise `XXpsk3` keyed by the
///   domain-separated SPAKE2 output (`SEAM-08-05`).
pub async fn noise_handshake_initiator(
    mut stream: TcpStream,
    mode: u8,
    local_private_key: &[u8; 32],
    psk: &[u8; 32],
) -> Result<HandshakeResult, NetError> {
    if mode != CONN_MODE_MEMBER && mode != CONN_MODE_JOIN {
        return Err(NetError::HandshakeFailed(format!(
            "unknown connection mode 0x{mode:02x}"
        )));
    }
    configure_tcp_stream(&stream)?;
    #[cfg(all(windows, feature = "input-bench"))]
    if mode == CONN_MODE_MEMBER
        && crate::input_trace::LOOPBACK_RELAY_PORT.load(std::sync::atomic::Ordering::Relaxed) != 0
        && stream.peer_addr()?.ip().is_loopback()
    {
        let socket = socket2::SockRef::from(&stream).try_clone()?;
        *crate::input_trace::LOOPBACK_TCP_SOURCE.lock().expect("mock source socket") = Some(socket.into());
    }

    let noise_psk: Zeroizing<[u8; 32]> = if mode == CONN_MODE_JOIN {
        let id_a = Identity::new(SPAKE2_ID_INITIATOR);
        let id_b = Identity::new(SPAKE2_ID_OWNER);
        let (spake_state, spake_msg_a) =
            Spake2::<Ed25519Group>::start_a(&Password::new(psk), &id_a, &id_b);
        debug_assert_eq!(spake_msg_a.len(), SPAKE2_MSG_LEN);

        // Send `[CONN_MODE_JOIN][u16 BE len = 33][33-byte SPAKE2 X]` in a single write.
        timeout(
            HANDSHAKE_TIMEOUT,
            write_mode_and_packet(&mut stream, CONN_MODE_JOIN, &spake_msg_a),
        )
        .await
        .map_err(|_| {
            NetError::HandshakeFailed("handshake timed out writing SPAKE2 message".into())
        })??;

        let spake_msg_b = timeout(HANDSHAKE_TIMEOUT, read_spake2_reply_initiator(&mut stream))
            .await
            .map_err(|_| {
                NetError::HandshakeFailed("handshake timed out reading SPAKE2 reply".into())
            })??;

        let mut spake2_key = Zeroizing::new(
            spake_state
                .finish(&spake_msg_b)
                .map_err(|e| NetError::WrongSpaceCode(format!("SPAKE2 failed: {e}")))?,
        );
        if spake2_key.len() != 32 {
            return Err(NetError::WrongSpaceCode(
                "unexpected SPAKE2 key length".into(),
            ));
        }
        let derived = derive_join_noise_psk(&spake2_key);
        spake2_key.zeroize();
        derived
    } else {
        Zeroizing::new(*psk)
    };

    let params: snow::params::NoiseParams = NOISE_PATTERN
        .parse()
        .map_err(|e| NetError::HandshakeFailed(format!("invalid Noise pattern: {e}")))?;

    let state_res = snow::Builder::new(params)
        .local_private_key(local_private_key)
        .psk(3, noise_psk.as_slice())
        .build_initiator()
        .map_err(|e| NetError::HandshakeFailed(format!("failed to initialize Noise initiator: {e}")));
    drop(noise_psk);
    let mut state = state_res?;

    let mut msg_buf = vec![0u8; 512];
    let mut payload_buf = vec![0u8; 512];

    // -> e (prefixed with 1-byte mode header on CONN_MODE_MEMBER; raw packet after SPAKE2 on JOIN)
    let len1 = state
        .write_message(&[], &mut msg_buf)
        .map_err(|e| NetError::HandshakeFailed(format!("write handshake msg 1: {e}")))?;
    if mode == CONN_MODE_JOIN {
        timeout(HANDSHAKE_TIMEOUT, write_raw_packet(&mut stream, &msg_buf[..len1]))
            .await
            .map_err(|_| NetError::HandshakeFailed("handshake timed out writing msg 1".into()))?
            .map_err(map_post_pake_join_err)?;
    } else {
        timeout(
            HANDSHAKE_TIMEOUT,
            write_mode_and_packet(&mut stream, mode, &msg_buf[..len1]),
        )
        .await
        .map_err(|_| NetError::HandshakeFailed("handshake timed out writing msg 1".into()))??;
    }

    // <- e, ee, s, es
    let msg2_res = timeout(HANDSHAKE_TIMEOUT, read_raw_packet(&mut stream))
        .await
        .map_err(|_| NetError::HandshakeFailed("handshake timed out reading msg 2".into()))?;
    let msg2 = if mode == CONN_MODE_JOIN {
        msg2_res.map_err(map_post_pake_join_err)?
    } else {
        msg2_res?
    };
    if msg2.len() != NOISE_XXPSK3_MSG2_LEN {
        let detail = format!("unexpected Noise XXpsk3 msg 2 length ({} bytes)", msg2.len());
        return Err(if mode == CONN_MODE_JOIN {
            NetError::WrongSpaceCode(detail)
        } else {
            NetError::HandshakeFailed(detail)
        });
    }
    state.read_message(&msg2, &mut payload_buf).map_err(|e| {
        let detail = format!("read handshake msg 2: {e}");
        if mode == CONN_MODE_JOIN {
            NetError::WrongSpaceCode(detail)
        } else {
            NetError::HandshakeFailed(detail)
        }
    })?;

    // -> s, se, psk
    let len3 = state
        .write_message(&[], &mut msg_buf)
        .map_err(|e| NetError::HandshakeFailed(format!("write handshake msg 3: {e}")))?;
    let write3_res = timeout(
        HANDSHAKE_TIMEOUT,
        write_raw_packet(&mut stream, &msg_buf[..len3]),
    )
    .await
    .map_err(|_| NetError::HandshakeFailed("handshake timed out writing msg 3".into()))?;
    if mode == CONN_MODE_JOIN {
        write3_res.map_err(map_post_pake_join_err)?;
    } else {
        write3_res?;
    }

    finalize_handshake(stream, state, mode)
}

/// Perform the control handshake as the responder (listening peer).
///
/// Reads the 1-byte connection mode first and invokes `select_psk(mode)` **before** reading or
/// sending any PAKE/Noise bytes, preserving non-owner rejection (`SEAM-08-12`) and join backoff
/// (`SEAM-08-19`) before spending CPU on SPAKE2.
/// - `CONN_MODE_MEMBER` (`0x01`): Noise `XXpsk3(member_psk)` directly.
/// - `CONN_MODE_JOIN` (`0x02`): SPAKE2 (`Ed25519Group`) prelude over `join_psk`, then Noise
///   `XXpsk3` keyed by the domain-separated SPAKE2 output (`SEAM-08-05`).
pub async fn noise_handshake_responder<F>(
    mut stream: TcpStream,
    local_private_key: &[u8; 32],
    select_psk: F,
) -> Result<HandshakeResult, NetError>
where
    F: FnOnce(u8) -> Result<[u8; 32], NetError>,
{
    configure_tcp_stream(&stream)?;

    let mut mode_byte = [0u8; 1];
    timeout(HANDSHAKE_TIMEOUT, stream.read_exact(&mut mode_byte))
        .await
        .map_err(|_| NetError::HandshakeFailed("handshake timed out reading mode header".into()))??;
    let mode = mode_byte[0];
    if mode != CONN_MODE_MEMBER && mode != CONN_MODE_JOIN {
        return Err(NetError::HandshakeFailed(format!(
            "unknown connection mode 0x{mode:02x}"
        )));
    }
    let raw_psk = Zeroizing::new(select_psk(mode)?);

    let noise_psk: Zeroizing<[u8; 32]> = if mode == CONN_MODE_JOIN {
        let spake_msg_a = timeout(HANDSHAKE_TIMEOUT, read_spake2_msg_responder(&mut stream))
            .await
            .map_err(|_| {
                NetError::HandshakeFailed("handshake timed out reading SPAKE2 message".into())
            })??;
        if spake_msg_a[0] != SPAKE2_SIDE_A {
            return Err(NetError::HandshakeFailed(format!(
                "invalid SPAKE2 initiator side byte 0x{:02x}",
                spake_msg_a[0]
            )));
        }

        let id_a = Identity::new(SPAKE2_ID_INITIATOR);
        let id_b = Identity::new(SPAKE2_ID_OWNER);
        let (spake_state, spake_msg_b) =
            Spake2::<Ed25519Group>::start_b(&Password::new(raw_psk.as_slice()), &id_a, &id_b);
        drop(raw_psk);

        // Validate and finish SPAKE2 on the initiator's message BEFORE replying with `Y` so a
        // malformed/non-curve point closes immediately without eliciting a PAKE response.
        let mut spake2_key = Zeroizing::new(spake_state.finish(&spake_msg_a).map_err(|e| {
            NetError::HandshakeFailed(format!("invalid SPAKE2 initiator message: {e}"))
        })?);
        if spake2_key.len() != 32 {
            return Err(NetError::HandshakeFailed(
                "unexpected SPAKE2 key length".into(),
            ));
        }
        let derived = derive_join_noise_psk(&spake2_key);
        spake2_key.zeroize();

        debug_assert_eq!(spake_msg_b.len(), SPAKE2_MSG_LEN);
        timeout(HANDSHAKE_TIMEOUT, write_raw_packet(&mut stream, &spake_msg_b))
            .await
            .map_err(|_| {
                NetError::HandshakeFailed("handshake timed out writing SPAKE2 reply".into())
            })??;
        derived
    } else {
        raw_psk
    };

    let params: snow::params::NoiseParams = NOISE_PATTERN
        .parse()
        .map_err(|e| NetError::HandshakeFailed(format!("invalid Noise pattern: {e}")))?;

    let state_res = snow::Builder::new(params)
        .local_private_key(local_private_key)
        .psk(3, noise_psk.as_slice())
        .build_responder()
        .map_err(|e| NetError::HandshakeFailed(format!("failed to initialize Noise responder: {e}")));
    drop(noise_psk);
    let mut state = state_res?;

    let mut msg_buf = vec![0u8; 512];
    let mut payload_buf = vec![0u8; 512];

    // <- e
    let msg1 = timeout(HANDSHAKE_TIMEOUT, read_raw_packet(&mut stream))
        .await
        .map_err(|_| NetError::HandshakeFailed("handshake timed out reading msg 1".into()))??;
    if msg1.len() != NOISE_XXPSK3_MSG1_LEN {
        return Err(NetError::HandshakeFailed(format!(
            "unexpected Noise XXpsk3 msg 1 length ({} bytes)",
            msg1.len()
        )));
    }
    state
        .read_message(&msg1, &mut payload_buf)
        .map_err(|e| NetError::HandshakeFailed(format!("read handshake msg 1: {e}")))?;

    // -> e, ee, s, es
    let len2 = state
        .write_message(&[], &mut msg_buf)
        .map_err(|e| NetError::HandshakeFailed(format!("write handshake msg 2: {e}")))?;
    timeout(
        HANDSHAKE_TIMEOUT,
        write_raw_packet(&mut stream, &msg_buf[..len2]),
    )
    .await
    .map_err(|_| NetError::HandshakeFailed("handshake timed out writing msg 2".into()))??;

    // <- s, se, psk
    let msg3 = timeout(HANDSHAKE_TIMEOUT, read_raw_packet(&mut stream))
        .await
        .map_err(|_| NetError::HandshakeFailed("handshake timed out reading msg 3".into()))??;
    if msg3.len() != NOISE_XXPSK3_MSG3_LEN {
        return Err(NetError::HandshakeFailed(format!(
            "unexpected Noise XXpsk3 msg 3 length ({} bytes)",
            msg3.len()
        )));
    }
    state
        .read_message(&msg3, &mut payload_buf)
        .map_err(|e| NetError::WrongSpaceCode(e.to_string()))?;

    finalize_handshake(stream, state, mode)
}

fn finalize_handshake(
    stream: TcpStream,
    state: snow::HandshakeState,
    mode: u8,
) -> Result<HandshakeResult, NetError> {
    let remote_static_slice = state
        .get_remote_static()
        .ok_or_else(|| NetError::HandshakeFailed("missing remote static key after XXpsk3".into()))?;
    let remote_static_pub: [u8; 32] = remote_static_slice.try_into().map_err(|_| {
        NetError::HandshakeFailed(format!(
            "unexpected remote static key length ({})",
            remote_static_slice.len()
        ))
    })?;

    let hh_slice = state.get_handshake_hash();
    let mut handshake_hash = [0u8; 32];
    let copy_len = hh_slice.len().min(32);
    handshake_hash[..copy_len].copy_from_slice(&hh_slice[..copy_len]);

    let transport = Arc::new(
        state
            .into_stateless_transport_mode()
            .map_err(|e| NetError::HandshakeFailed(format!("transition to transport mode: {e}")))?,
    );

    let (read_half, write_half) = stream.into_split();
    Ok(HandshakeResult {
        reader: NoiseReader::new(read_half, Arc::clone(&transport)),
        writer: NoiseWriter::new(write_half, transport),
        handshake_hash,
        remote_static_pub,
        mode,
    })
}

async fn write_mode_and_packet(
    stream: &mut TcpStream,
    mode: u8,
    data: &[u8],
) -> Result<(), NetError> {
    let len = u16::try_from(data.len()).map_err(|_| NetError::FrameTooLarge {
        len: data.len(),
        max: MAX_NOISE_MESSAGE,
    })?;
    let mut frame = Vec::with_capacity(3 + data.len());
    frame.push(mode);
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(data);
    stream.write_all(&frame).await?;
    stream.flush().await?;
    Ok(())
}

async fn write_raw_packet(stream: &mut TcpStream, data: &[u8]) -> Result<(), NetError> {
    let len = u16::try_from(data.len()).map_err(|_| NetError::FrameTooLarge {
        len: data.len(),
        max: MAX_NOISE_MESSAGE,
    })?;
    let mut frame = Vec::with_capacity(2 + data.len());
    frame.extend_from_slice(&len.to_be_bytes());
    frame.extend_from_slice(data);
    stream.write_all(&frame).await?;
    stream.flush().await?;
    Ok(())
}

async fn read_raw_packet(stream: &mut TcpStream) -> Result<Vec<u8>, NetError> {
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr).await?;
    let len = u16::from_be_bytes(hdr) as usize;
    if len == 0 || len > MAX_HANDSHAKE_PACKET_LEN {
        return Err(NetError::HandshakeFailed(format!(
            "invalid handshake frame length ({len} bytes)"
        )));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

/// Read the responder's fixed-length 33-byte SPAKE2 reply `[u16 BE len = 33][33 bytes]`.
///
/// Distinguishes an immediate 0-byte close (non-owner rejecting `CONN_MODE_JOIN`, join backoff, or
/// protocol-v7 peer closing immediately) from a truncated or malformed PAKE reply (`>= 1` byte sent
/// followed by EOF, wrong length, etc.), mapping the latter to [`NetError::WrongSpaceCode`] so
/// malformed PAKE messages surface the same user-facing error as wrong credentials.
async fn read_spake2_reply_initiator(
    stream: &mut TcpStream,
) -> Result<[u8; SPAKE2_MSG_LEN], NetError> {
    let mut b0 = [0u8; 1];
    let n = stream.read(&mut b0).await?;
    if n == 0 {
        return Err(NetError::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "peer closed before SPAKE2 reply",
        )));
    }
    let mut b1 = [0u8; 1];
    stream
        .read_exact(&mut b1)
        .await
        .map_err(|_| NetError::WrongSpaceCode("truncated SPAKE2 reply header".into()))?;
    let len = u16::from_be_bytes([b0[0], b1[0]]) as usize;
    if len != SPAKE2_MSG_LEN {
        return Err(NetError::WrongSpaceCode(format!(
            "unexpected SPAKE2 reply length ({len} bytes)"
        )));
    }
    let mut buf = [0u8; SPAKE2_MSG_LEN];
    stream
        .read_exact(&mut buf)
        .await
        .map_err(|_| NetError::WrongSpaceCode("truncated SPAKE2 reply".into()))?;
    Ok(buf)
}

/// Read the initiator's fixed-length 33-byte SPAKE2 message `[u16 BE len = 33][33 bytes]`.
/// Rejects any length other than `SPAKE2_MSG_LEN` before reading the body or allocating.
async fn read_spake2_msg_responder(
    stream: &mut TcpStream,
) -> Result<[u8; SPAKE2_MSG_LEN], NetError> {
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr).await?;
    let len = u16::from_be_bytes(hdr) as usize;
    if len != SPAKE2_MSG_LEN {
        return Err(NetError::HandshakeFailed(format!(
            "unexpected SPAKE2 initiator message length ({len} bytes)"
        )));
    }
    let mut buf = [0u8; SPAKE2_MSG_LEN];
    stream.read_exact(&mut buf).await?;
    Ok(buf)
}

/// After the joiner has already received a valid SPAKE2 reply from the responder, any subsequent
/// Noise framing/close error from that responder must surface identically to wrong credentials.
fn map_post_pake_join_err(err: NetError) -> NetError {
    match err {
        NetError::WrongSpaceCode(_) => err,
        other => NetError::WrongSpaceCode(other.to_string()),
    }
}

/// Encrypted Noise stream reader with pre-allocated buffers (zero allocation on the hot path).
pub struct NoiseReader {
    stream: OwnedReadHalf,
    transport: Arc<StatelessTransportState>,
    rx_nonce: u64,
    ct_buf: Vec<u8>,
    pt_buf: Vec<u8>,
    reassembly: Vec<u8>,
}

impl NoiseReader {
    pub(crate) fn local_endpoint(&self) -> Option<(std::net::IpAddr, u32)> {
        self.stream.local_addr().ok().map(|addr| {
            let scope = match addr {
                SocketAddr::V6(v6) => v6.scope_id(),
                SocketAddr::V4(_) => 0,
            };
            (addr.ip().to_canonical(), scope)
        })
    }

    fn new(stream: OwnedReadHalf, transport: Arc<StatelessTransportState>) -> Self {
        Self {
            stream,
            transport,
            rx_nonce: 0,
            ct_buf: vec![0u8; MAX_NOISE_MESSAGE],
            pt_buf: vec![0u8; MAX_NOISE_PLAINTEXT],
            reassembly: Vec::new(),
        }
    }

    /// Read and decrypt the next complete [`Message`] from the encrypted stream.
    pub async fn read_message(&mut self) -> Result<Message, NetError> {
        self.reassembly.clear();
        let mut chunks_seen = 0usize;

        loop {
            chunks_seen += 1;
            if chunks_seen > MAX_CHUNKS_PER_MESSAGE {
                return Err(NetError::Crypto(format!(
                    "message exceeded maximum chunk count ({MAX_CHUNKS_PER_MESSAGE})"
                )));
            }

            let mut hdr = [0u8; 2];
            self.stream.read_exact(&mut hdr).await?;
            let ct_len = u16::from_be_bytes(hdr) as usize;
            if ct_len < AEAD_TAG_LEN + 1 {
                return Err(NetError::Crypto(format!(
                    "truncated Noise transport frame ({ct_len} bytes)"
                )));
            }

            self.stream.read_exact(&mut self.ct_buf[..ct_len]).await?;
            #[cfg(feature = "input-bench")]
            let received_at = std::time::Instant::now();

            let nonce = self.rx_nonce;
            self.rx_nonce = self
                .rx_nonce
                .checked_add(1)
                .ok_or_else(|| NetError::Crypto("Noise receive nonce exhausted".into()))?;

            let pt_len = self
                .transport
                .read_message(nonce, &self.ct_buf[..ct_len], &mut self.pt_buf)
                .map_err(|e| NetError::Crypto(format!("Noise decrypt failed: {e}")))?;

            if pt_len == 0 {
                return Err(NetError::Crypto("empty decrypted chunk".into()));
            }

            let flags = self.pt_buf[0];
            let chunk = &self.pt_buf[1..pt_len];

            match flags {
                CHUNK_FINAL if self.reassembly.is_empty() => {
                    let msg = decode_message(chunk)?;
                    #[cfg(all(test, feature = "input-bench"))]
                    control_mark(&msg, ControlStage::Read, || received_at);
                    #[cfg(feature = "input-bench")]
                    if input_trace::is_reliable_input(&msg) {
                        input_trace::received(0, received_at, std::time::Instant::now());
                    }
                    return Ok(msg);
                }
                CHUNK_FINAL => {
                    if self.reassembly.len() + chunk.len() > MAX_FRAME_SIZE {
                        return Err(NetError::FrameTooLarge {
                            len: self.reassembly.len() + chunk.len(),
                            max: MAX_FRAME_SIZE,
                        });
                    }
                    self.reassembly.extend_from_slice(chunk);
                    return Ok(decode_message(&self.reassembly)?);
                }
                CHUNK_MORE => {
                    if chunk.is_empty() {
                        return Err(NetError::Crypto(
                            "empty continuation chunk in Noise stream".into(),
                        ));
                    }
                    if self.reassembly.len() + chunk.len() > MAX_FRAME_SIZE {
                        return Err(NetError::FrameTooLarge {
                            len: self.reassembly.len() + chunk.len(),
                            max: MAX_FRAME_SIZE,
                        });
                    }
                    self.reassembly.extend_from_slice(chunk);
                }
                other => {
                    return Err(NetError::Crypto(format!("unknown chunk flags 0x{other:02x}")));
                }
            }
        }
    }
}

/// Encrypted Noise stream writer with pre-allocated buffers for zero-allocation hot-path writes.
pub struct NoiseWriter {
    stream: OwnedWriteHalf,
    transport: Arc<StatelessTransportState>,
    tx_nonce: u64,
    bytes_written: u64,
    plain_buf: Vec<u8>,
    wire_buf: Vec<u8>,
}

impl NoiseWriter {
    fn new(stream: OwnedWriteHalf, transport: Arc<StatelessTransportState>) -> Self {
        Self {
            stream,
            transport,
            tx_nonce: 0,
            bytes_written: 0,
            plain_buf: vec![0u8; 1 + MAX_FRAME_SIZE],
            wire_buf: vec![0u8; 2 + MAX_NOISE_MESSAGE],
        }
    }

    /// Cumulative encrypted wire bytes flushed on this stream.
    #[inline]
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Serialize, encrypt, write, and immediately flush a [`Message`].
    pub async fn write_message(&mut self, msg: &Message) -> Result<(), NetError> {
        #[cfg(feature = "input-bench")]
        input_trace::message(Stage::Encode, msg);
        let encoded_len = match postcard::to_slice(msg, &mut self.plain_buf[1..1 + MAX_FRAME_SIZE])
        {
            Ok(slice) => slice.len(),
            Err(postcard::Error::SerializeBufferFull) => {
                return Err(NetError::FrameTooLarge {
                    len: MAX_FRAME_SIZE + 1,
                    max: MAX_FRAME_SIZE,
                });
            }
            Err(err) => return Err(NetError::Proto(seam_proto::ProtoError::Postcard(err))),
        };

        if encoded_len <= MAX_CHUNK_PAYLOAD {
            self.plain_buf[0] = CHUNK_FINAL;
            self.encrypt_and_send_slice(
                0,
                1 + encoded_len,
                #[cfg(feature = "input-bench")]
                msg,
            )
            .await?;
            return Ok(());
        }

        let mut offset = 0usize;
        while offset < encoded_len {
            let end = (offset + MAX_CHUNK_PAYLOAD).min(encoded_len);
            let is_final = end == encoded_len;
            let chunk_len = end - offset;

            let mut chunk_buf = Vec::with_capacity(1 + chunk_len);
            chunk_buf.push(if is_final { CHUNK_FINAL } else { CHUNK_MORE });
            chunk_buf.extend_from_slice(&self.plain_buf[1 + offset..1 + end]);
            self.encrypt_and_send_bytes(&chunk_buf).await?;

            offset = end;
        }
        Ok(())
    }

    async fn encrypt_and_send_slice(
        &mut self,
        start: usize,
        end: usize,
        #[cfg(feature = "input-bench")] msg: &Message,
    ) -> Result<(), NetError> {
        let nonce = self.tx_nonce;
        self.tx_nonce = self
            .tx_nonce
            .checked_add(1)
            .ok_or_else(|| NetError::Crypto("Noise transmit nonce exhausted".into()))?;

        let ct_len = self
            .transport
            .write_message(nonce, &self.plain_buf[start..end], &mut self.wire_buf[2..])
            .map_err(|e| NetError::Crypto(format!("Noise encrypt failed: {e}")))?;

        let hdr = (ct_len as u16).to_be_bytes();
        self.wire_buf[0] = hdr[0];
        self.wire_buf[1] = hdr[1];

        #[cfg(all(test, feature = "input-bench"))]
        control_mark(msg, ControlStage::Write, std::time::Instant::now);
        #[cfg(feature = "input-bench")]
        if input_trace::is_reliable_input(msg) {
            input_trace::input_write();
            input_trace::mark(Stage::Send, 0);
        }
        timeout(WRITE_TIMEOUT, async {
            self.stream.write_all(&self.wire_buf[..2 + ct_len]).await?;
            self.stream.flush().await
        })
        .await
        .map_err(|_| {
            NetError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "TCP write timed out",
            ))
        })??;

        self.bytes_written = self.bytes_written.saturating_add((2 + ct_len) as u64);

        #[cfg(all(test, feature = "input-bench"))]
        control_mark(msg, ControlStage::Flushed, std::time::Instant::now);
        Ok(())
    }

    async fn encrypt_and_send_bytes(&mut self, plaintext: &[u8]) -> Result<(), NetError> {
        let nonce = self.tx_nonce;
        self.tx_nonce = self
            .tx_nonce
            .checked_add(1)
            .ok_or_else(|| NetError::Crypto("Noise transmit nonce exhausted".into()))?;

        let ct_len = self
            .transport
            .write_message(nonce, plaintext, &mut self.wire_buf[2..])
            .map_err(|e| NetError::Crypto(format!("Noise encrypt failed: {e}")))?;

        let hdr = (ct_len as u16).to_be_bytes();
        self.wire_buf[0] = hdr[0];
        self.wire_buf[1] = hdr[1];

        timeout(WRITE_TIMEOUT, async {
            self.stream.write_all(&self.wire_buf[..2 + ct_len]).await?;
            self.stream.flush().await
        })
        .await
        .map_err(|_| {
            NetError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "TCP write timed out",
            ))
        })??;

        self.bytes_written = self.bytes_written.saturating_add((2 + ct_len) as u64);

        Ok(())
    }

    /// Gracefully shut down the underlying TCP write half.
    pub async fn shutdown(&mut self) {
        let _ = self.stream.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::membership::NodeIdentity;

    #[tokio::test]
    async fn noise_reader_rejects_empty_continuation_chunk_and_excessive_chunks() {
        let id_i = NodeIdentity::generate();
        let id_r = NodeIdentity::generate();
        let psk = [0x33u8; 32];

        let listener = Arc::new(
            bind_listener(
                Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
                0,
            )
            .unwrap(),
        );
        let addr = listener.local_addr().unwrap();

        let l1 = Arc::clone(&listener);
        let id_r1 = id_r.clone();
        let srv = tokio::spawn(async move {
            let (sock, _) = l1.accept().await.unwrap();
            let mut hs = noise_handshake_responder(sock, id_r1.noise_private(), |_| Ok(psk))
                .await
                .unwrap();
            hs.reader.read_message().await
        });

        let sock = TcpStream::connect(addr).await.unwrap();
        let mut hs_i =
            noise_handshake_initiator(sock, CONN_MODE_MEMBER, id_i.noise_private(), &psk)
                .await
                .unwrap();
        // Send an empty CHUNK_MORE frame (`[CHUNK_MORE]`, 0 payload bytes): must be rejected!
        hs_i.writer.encrypt_and_send_bytes(&[CHUNK_MORE]).await.unwrap();

        let err = tokio::time::timeout(HANDSHAKE_TIMEOUT, srv)
            .await.expect("loopback reader did not terminate").unwrap().unwrap_err();
        assert!(
            matches!(err, NetError::Crypto(_)),
            "expected Crypto error on empty CHUNK_MORE, got {err:?}"
        );

        // Now test > MAX_CHUNKS_PER_MESSAGE tiny CHUNK_MORE chunks: must also be rejected!
        let l2 = Arc::clone(&listener);
        let srv2 = tokio::spawn(async move {
            let (sock, _) = l2.accept().await.unwrap();
            let mut hs = noise_handshake_responder(sock, id_r.noise_private(), |_| Ok(psk))
                .await
                .unwrap();
            hs.reader.read_message().await
        });

        let sock2 = TcpStream::connect(addr).await.unwrap();
        let mut hs_i2 =
            noise_handshake_initiator(sock2, CONN_MODE_MEMBER, id_i.noise_private(), &psk)
                .await
                .unwrap();
        for _ in 0..=MAX_CHUNKS_PER_MESSAGE {
            if hs_i2
                .writer
                .encrypt_and_send_bytes(&[CHUNK_MORE, 0x01])
                .await
                .is_err()
            {
                break;
            }
        }
        let err2 = tokio::time::timeout(HANDSHAKE_TIMEOUT, srv2)
            .await.expect("loopback reader did not terminate").unwrap().unwrap_err();
        assert!(
            matches!(err2, NetError::Crypto(_)),
            "expected Crypto error on excessive chunks, got {err2:?}"
        );
    }

    /// Everything a stranger can send before authenticating: the mode byte, the SPAKE2 message
    /// and the first Noise messages. Whatever arrives, the responder must return an error: no
    /// panic, no hang past the handshake timeout, and never an authenticated session.
    #[tokio::test]
    async fn responder_rejects_random_and_malformed_streams_before_authentication() {
        use rand::{RngCore, SeedableRng};

        let mut rng = rand::rngs::StdRng::seed_from_u64(0x5EA4_0824);
        let id_r = NodeIdentity::generate();
        let psk = [0x44u8; 32];
        let listener =
            bind_listener(Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)), 0).unwrap();
        let addr = listener.local_addr().unwrap();

        for case in 0..400u32 {
            let mut bytes = Vec::new();
            let mut random = |n: usize, out: &mut Vec<u8>| {
                let start = out.len();
                out.resize(start + n, 0);
                rng.fill_bytes(&mut out[start..]);
            };
            match case % 8 {
                // Nothing but noise, including the empty stream.
                0 => {
                    let n = (case as usize / 8) % 200;
                    random(n, &mut bytes);
                }
                // Join: a well-framed SPAKE2 message with a random point.
                1 => {
                    bytes.extend_from_slice(&[CONN_MODE_JOIN, 0, SPAKE2_MSG_LEN as u8, SPAKE2_SIDE_A]);
                    random(SPAKE2_MSG_LEN - 1, &mut bytes);
                }
                // Join: the same, followed by random "Noise" frames.
                2 => {
                    bytes.extend_from_slice(&[CONN_MODE_JOIN, 0, SPAKE2_MSG_LEN as u8, SPAKE2_SIDE_A]);
                    random(SPAKE2_MSG_LEN - 1, &mut bytes);
                    for len in [48usize, 64] {
                        bytes.extend_from_slice(&(len as u16).to_be_bytes());
                        random(len, &mut bytes);
                    }
                }
                // Join: wrong side byte, wrong length, truncated body.
                3 => {
                    bytes.extend_from_slice(&[CONN_MODE_JOIN, 0, SPAKE2_MSG_LEN as u8]);
                    random(SPAKE2_MSG_LEN, &mut bytes);
                }
                4 => {
                    bytes.push(CONN_MODE_JOIN);
                    random(2, &mut bytes);
                    let n = (case as usize) % 70;
                    random(n, &mut bytes);
                }
                // Member: well-framed random Noise messages of the real lengths.
                5 => {
                    bytes.push(CONN_MODE_MEMBER);
                    for len in [48usize, 64] {
                        bytes.extend_from_slice(&(len as u16).to_be_bytes());
                        random(len, &mut bytes);
                    }
                }
                // Member: an arbitrary length prefix, then random bytes (possibly too few).
                6 => {
                    bytes.push(CONN_MODE_MEMBER);
                    random(2, &mut bytes);
                    let n = (case as usize * 37) % 300;
                    random(n, &mut bytes);
                }
                // An unknown mode byte.
                _ => {
                    random(41, &mut bytes);
                    if bytes[0] == CONN_MODE_MEMBER || bytes[0] == CONN_MODE_JOIN {
                        bytes[0] = 0xFF;
                    }
                }
            }

            let key = *id_r.noise_private();
            let client = tokio::spawn(async move {
                let mut sock = TcpStream::connect(addr).await.unwrap();
                let _ = sock.write_all(&bytes).await;
                // Closing our half ends the responder's read at once instead of at its timeout.
                let _ = sock.shutdown().await;
                let mut sink = Vec::new();
                let _ = sock.read_to_end(&mut sink).await;
            });
            let (sock, _) = listener.accept().await.unwrap();
            let outcome = tokio::time::timeout(
                HANDSHAKE_TIMEOUT * 4,
                noise_handshake_responder(sock, &key, |_| Ok(psk)),
            )
            .await
            .unwrap_or_else(|_| panic!("case {case}: the responder hung"));
            assert!(
                outcome.is_err(),
                "case {case}: random bytes produced an authenticated session"
            );
            client.await.unwrap();
        }
    }

    struct FixedRng([u8; 32]);

    impl rand::RngCore for FixedRng {
        fn next_u32(&mut self) -> u32 {
            u32::from_le_bytes(self.0[..4].try_into().unwrap())
        }
        fn next_u64(&mut self) -> u64 {
            u64::from_le_bytes(self.0[..8].try_into().unwrap())
        }
        fn fill_bytes(&mut self, dest: &mut [u8]) {
            for (i, b) in dest.iter_mut().enumerate() {
                *b = self.0[i % self.0.len()];
            }
        }
        fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand::Error> {
            self.fill_bytes(dest);
            Ok(())
        }
    }

    impl rand::CryptoRng for FixedRng {}
    impl snow::types::Random for FixedRng {}

    struct FixedRngResolver([u8; 32]);

    impl snow::resolvers::CryptoResolver for FixedRngResolver {
        fn resolve_rng(&self) -> Option<Box<dyn snow::types::Random>> {
            Some(Box::new(FixedRng(self.0)))
        }
        fn resolve_dh(
            &self,
            _choice: &snow::params::DHChoice,
        ) -> Option<Box<dyn snow::types::Dh>> {
            None
        }
        fn resolve_hash(
            &self,
            _choice: &snow::params::HashChoice,
        ) -> Option<Box<dyn snow::types::Hash>> {
            None
        }
        fn resolve_cipher(
            &self,
            _choice: &snow::params::CipherChoice,
        ) -> Option<Box<dyn snow::types::Cipher>> {
            None
        }
    }

    fn build_deterministic_responder(
        local_priv: &[u8; 32],
        ephemeral_seed: [u8; 32],
        psk: &[u8; 32],
    ) -> snow::HandshakeState {
        let params: snow::params::NoiseParams = NOISE_PATTERN.parse().unwrap();
        let resolver = Box::new(snow::resolvers::FallbackResolver::new(
            Box::new(FixedRngResolver(ephemeral_seed)),
            Box::new(snow::resolvers::DefaultResolver),
        ));
        snow::Builder::with_resolver(params, resolver)
            .local_private_key(local_priv)
            .psk(3, psk)
            .build_responder()
            .unwrap()
    }

    /// Regression test for SEAM-08-05: a fake owner that does not know `join_psk` must NOT be
    /// able to complete an unauthenticated Noise `XXpsk3` msg2 and extract an offline dictionary
    /// oracle from the joiner's msg3.
    #[tokio::test]
    async fn seam_08_05_fake_owner_gets_no_offline_oracle_from_raw_noise() {
        let joiner_id = NodeIdentity::generate();
        let fake_owner_id = NodeIdentity::generate();
        let real_secret =
            crate::secret::SpaceSecret::from_code_and_password("K7QF2-M9XAB", Some("correct-pw"))
                .unwrap();
        let wrong_secret =
            crate::secret::SpaceSecret::from_code_and_password("K7QF2-M9XAB", Some("wrong-pw"))
                .unwrap();
        let attacker_ephemeral = [0xA5u8; 32];

        let listener = bind_listener(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            0,
        )
        .unwrap();
        let addr = listener.local_addr().unwrap();

        let fake_priv = *fake_owner_id.noise_private();
        let real_psk = *real_secret.psk();
        let wrong_psk = *wrong_secret.psk();

        // Fake owner attempts the SEAM-08-05 attack: read mode + first packet, if it is raw
        // Noise msg1 (48 bytes), answer with attacker-generated msg2 without knowing join_psk,
        // capture msg3, and test candidate PSKs offline!
        let attacker_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut mode = [0u8; 1];
            sock.read_exact(&mut mode).await.unwrap();
            assert_eq!(mode[0], CONN_MODE_JOIN);
            let first_pkt = read_raw_packet(&mut sock).await.unwrap();
            if first_pkt.len() != NOISE_XXPSK3_MSG1_LEN {
                // Protocol 8 sends a 33-byte SPAKE2 prelude before Noise, defeating the raw-Noise
                // msg2 attack immediately.
                return false;
            }
            let mut st = build_deterministic_responder(&fake_priv, attacker_ephemeral, &[0u8; 32]);
            let mut buf = [0u8; 256];
            st.read_message(&first_pkt, &mut buf).unwrap();
            let len2 = st.write_message(&[], &mut buf).unwrap();
            write_raw_packet(&mut sock, &buf[..len2]).await.unwrap();
            let msg3 = read_raw_packet(&mut sock).await.unwrap();

            // Offline dictionary test using saved attacker keys:
            let try_offline = |candidate_psk: &[u8; 32]| -> bool {
                let mut replay =
                    build_deterministic_responder(&fake_priv, attacker_ephemeral, candidate_psk);
                let mut tmp = [0u8; 256];
                replay.read_message(&first_pkt, &mut tmp).unwrap();
                let _ = replay.write_message(&[], &mut tmp).unwrap();
                replay.read_message(&msg3, &mut tmp).is_ok()
            };
            let cracked_real = try_offline(&real_psk);
            let matched_wrong = try_offline(&wrong_psk);
            cracked_real && !matched_wrong
        });

        let sock = TcpStream::connect(addr).await.unwrap();
        let _ = noise_handshake_initiator(
            sock,
            CONN_MODE_JOIN,
            joiner_id.noise_private(),
            real_secret.psk(),
        )
        .await;

        let attacker_extracted_offline_oracle = attacker_task.await.unwrap();
        assert!(
            !attacker_extracted_offline_oracle,
            "SEAM-08-05: fake owner must NOT obtain an offline password oracle from CONN_MODE_JOIN"
        );
    }

    /// Find a 32-byte value that fails Ed25519 point decompression (for malformed-PAKE tests).
    fn invalid_ed25519_point_bytes() -> [u8; 32] {
        let id_a = Identity::new(SPAKE2_ID_INITIATOR);
        let id_b = Identity::new(SPAKE2_ID_OWNER);
        for candidate in 0u8..=255 {
            let mut msg = [0u8; SPAKE2_MSG_LEN];
            msg[0] = b'B';
            msg[1] = candidate;
            let (st, _) = Spake2::<Ed25519Group>::start_a(&Password::new(b"test"), &id_a, &id_b);
            if matches!(st.finish(&msg), Err(spake2::Error::CorruptMessage)) {
                let mut out = [0u8; 32];
                out[0] = candidate;
                return out;
            }
        }
        panic!("expected a non-curve compressed Ed25519 point");
    }

    /// Strong SEAM-08-05 proof against a protocol-8 SPAKE2-speaking fake owner:
    /// Even if the attacker runs SPAKE2 with a known scalar `y`, commits to one wrong guess online,
    /// completes Noise msg1/msg2 with known `(e_r, s_r)`, and captures the joiner's Noise msg3,
    /// no offline candidate password (including the true password) verifies msg3 without knowing
    /// the joiner's ephemeral SPAKE2 scalar `x`.
    #[tokio::test]
    async fn seam_08_05_spake2_fake_owner_has_no_offline_oracle() {
        let joiner_id = NodeIdentity::generate();
        let fake_owner_id = NodeIdentity::generate();
        let real_secret =
            crate::secret::SpaceSecret::from_code_and_password("K7QF2-M9XAB", Some("correct-pw"))
                .unwrap();
        let guess_secret =
            crate::secret::SpaceSecret::from_code_and_password("K7QF2-M9XAB", Some("online-guess"))
                .unwrap();
        let other_secret =
            crate::secret::SpaceSecret::from_code_and_password("K7QF2-M9XAB", Some("other-wrong"))
                .unwrap();

        let fake_spake_seed = [0x5Cu8; 32];
        let fake_noise_ephemeral = [0xA5u8; 32];
        let fake_priv = *fake_owner_id.noise_private();
        let real_psk = *real_secret.psk();
        let guess_psk = *guess_secret.psk();
        let other_psk = *other_secret.psk();

        let listener = bind_listener(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            0,
        )
        .unwrap();
        let addr = listener.local_addr().unwrap();

        let attacker_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut mode = [0u8; 1];
            sock.read_exact(&mut mode).await.unwrap();
            assert_eq!(mode[0], CONN_MODE_JOIN);

            // 1. Receive joiner's SPAKE2 X.
            let spake_x = read_spake2_msg_responder(&mut sock).await.unwrap();
            assert_eq!(spake_x[0], SPAKE2_SIDE_A);

            // 2. Commit to a single wrong online guess using known scalar y, reply with Y.
            let id_a = Identity::new(SPAKE2_ID_INITIATOR);
            let id_b = Identity::new(SPAKE2_ID_OWNER);
            let (st_b, spake_y) = Spake2::<Ed25519Group>::start_b_with_rng(
                &Password::new(guess_psk),
                &id_a,
                &id_b,
                FixedRng(fake_spake_seed),
            );
            let guess_key = st_b.finish(&spake_x).unwrap();
            let guess_noise_psk = derive_join_noise_psk(&guess_key);
            write_raw_packet(&mut sock, &spake_y).await.unwrap();

            // 3. Complete Noise msg1/msg2 with deterministic ephemeral e_r and capture msg3.
            let msg1 = read_raw_packet(&mut sock).await.unwrap();
            assert_eq!(msg1.len(), NOISE_XXPSK3_MSG1_LEN);
            let mut noise =
                build_deterministic_responder(&fake_priv, fake_noise_ephemeral, &guess_noise_psk);
            let mut buf = [0u8; 256];
            noise.read_message(&msg1, &mut buf).unwrap();
            let len2 = noise.write_message(&[], &mut buf).unwrap();
            write_raw_packet(&mut sock, &buf[..len2]).await.unwrap();
            let msg3 = read_raw_packet(&mut sock).await.unwrap();
            assert_eq!(msg3.len(), NOISE_XXPSK3_MSG3_LEN);

            // Online guess must fail Noise msg3 authentication.
            assert!(
                noise.read_message(&msg3, &mut buf).is_err(),
                "wrong online guess must not decrypt joiner msg3"
            );

            // 4. Offline dictionary attack attempts against captured (X, Y, msg1, msg2, msg3):
            //    Neither re-deriving SPAKE2 with the attacker's scalar y nor testing raw join_psk
            //    verifies msg3 for ANY candidate password (including the true password!).
            for candidate in [&other_psk, &real_psk, &guess_psk] {
                let (replay_b, _) = Spake2::<Ed25519Group>::start_b_with_rng(
                    &Password::new(candidate),
                    &id_a,
                    &id_b,
                    FixedRng(fake_spake_seed),
                );
                let cand_spake_key = replay_b.finish(&spake_x).unwrap();
                let cand_derived_psk = derive_join_noise_psk(&cand_spake_key);

                for tested_noise_psk in [&*cand_derived_psk, candidate] {
                    let mut replay_noise = build_deterministic_responder(
                        &fake_priv,
                        fake_noise_ephemeral,
                        tested_noise_psk,
                    );
                    let mut tmp = [0u8; 256];
                    replay_noise.read_message(&msg1, &mut tmp).unwrap();
                    let _ = replay_noise.write_message(&[], &mut tmp).unwrap();
                    assert!(
                        replay_noise.read_message(&msg3, &mut tmp).is_err(),
                        "SEAM-08-05: offline candidate must NOT verify joiner msg3"
                    );
                }
            }
        });

        let sock = TcpStream::connect(addr).await.unwrap();
        let hs_res = noise_handshake_initiator(
            sock,
            CONN_MODE_JOIN,
            joiner_id.noise_private(),
            real_secret.psk(),
        )
        .await;
        // Initiator completes Noise msg3, then reading the first transport reply fails because the
        // attacker cannot produce a valid encrypted JoinReply (tested end-to-end in membership).
        if let Ok(mut hs) = hs_res {
            assert!(hs.reader.read_message().await.is_err());
        }
        attacker_task.await.unwrap();
    }

    /// `CONN_MODE_MEMBER` must remain byte-for-byte identical to protocol 7 (no SPAKE2 prelude).
    #[tokio::test]
    async fn conn_mode_member_wire_format_is_unchanged() {
        let id_i = NodeIdentity::generate();
        let id_r = NodeIdentity::generate();
        let member_psk = [0x99u8; 32];

        let listener = bind_listener(
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            0,
        )
        .unwrap();
        let addr = listener.local_addr().unwrap();

        let id_r_priv = *id_r.noise_private();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut mode = [0u8; 1];
            sock.read_exact(&mut mode).await.unwrap();
            assert_eq!(mode[0], CONN_MODE_MEMBER);

            // First packet on CONN_MODE_MEMBER is directly 48-byte Noise XXpsk3 msg1 (no PAKE).
            let msg1 = read_raw_packet(&mut sock).await.unwrap();
            assert_eq!(msg1.len(), NOISE_XXPSK3_MSG1_LEN);

            let params: snow::params::NoiseParams = NOISE_PATTERN.parse().unwrap();
            let mut st = snow::Builder::new(params)
                .local_private_key(&id_r_priv)
                .psk(3, &member_psk)
                .build_responder()
                .unwrap();
            let mut buf = [0u8; 256];
            st.read_message(&msg1, &mut buf).unwrap();
            let len2 = st.write_message(&[], &mut buf).unwrap();
            assert_eq!(len2, NOISE_XXPSK3_MSG2_LEN);
            write_raw_packet(&mut sock, &buf[..len2]).await.unwrap();

            let msg3 = read_raw_packet(&mut sock).await.unwrap();
            assert_eq!(msg3.len(), NOISE_XXPSK3_MSG3_LEN);
            st.read_message(&msg3, &mut buf).unwrap();
        });

        let sock = TcpStream::connect(addr).await.unwrap();
        let hs = noise_handshake_initiator(
            sock,
            CONN_MODE_MEMBER,
            id_i.noise_private(),
            &member_psk,
        )
        .await
        .expect("CONN_MODE_MEMBER must complete raw Noise XXpsk3 without SPAKE2");
        assert_eq!(hs.remote_static_pub, *id_r.noise_public());
        srv.await.unwrap();
    }

    /// Responder rejects malformed/truncated/bad-side/non-curve SPAKE2 messages on CONN_MODE_JOIN
    /// without panicking and without sending any PAKE reply bytes.
    #[tokio::test]
    async fn responder_rejects_malformed_and_truncated_spake2_without_replying() {
        let id_r = NodeIdentity::generate();
        let join_psk = [0x44u8; 32];
        let bad_point = invalid_ed25519_point_bytes();

        let mut wrong_side = Vec::with_capacity(1 + 2 + SPAKE2_MSG_LEN);
        wrong_side.push(CONN_MODE_JOIN);
        wrong_side.extend_from_slice(&(SPAKE2_MSG_LEN as u16).to_be_bytes());
        wrong_side.push(b'B'); // wrong side: expected 'A'
        wrong_side.extend_from_slice(&[0x11u8; 32]);

        let mut corrupt_point = Vec::with_capacity(1 + 2 + SPAKE2_MSG_LEN);
        corrupt_point.push(CONN_MODE_JOIN);
        corrupt_point.extend_from_slice(&(SPAKE2_MSG_LEN as u16).to_be_bytes());
        corrupt_point.push(SPAKE2_SIDE_A);
        corrupt_point.extend_from_slice(&bad_point);

        let mut wrong_len = vec![CONN_MODE_JOIN, 0x00, 0x10];
        wrong_len.extend_from_slice(&[0xAA; 16]);

        let mut truncated = vec![CONN_MODE_JOIN, 0x00, SPAKE2_MSG_LEN as u8, SPAKE2_SIDE_A, 1, 2];

        // Simulated v0.7 joiner sending 48-byte Noise msg1 instead of 33-byte SPAKE2 X.
        let mut v7_joiner = vec![CONN_MODE_JOIN, 0x00, NOISE_XXPSK3_MSG1_LEN as u8];
        v7_joiner.extend_from_slice(&[0x77; NOISE_XXPSK3_MSG1_LEN]);

        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("wrong_side", wrong_side),
            ("corrupt_point", corrupt_point),
            ("wrong_len", wrong_len),
            ("truncated", truncated.split_off(0)),
            ("v7_joiner_msg1", v7_joiner),
        ];

        for (label, wire) in cases {
            let listener = bind_listener(
                Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
                0,
            )
            .unwrap();
            let addr = listener.local_addr().unwrap();
            let id_r_priv = *id_r.noise_private();

            let srv = tokio::spawn(async move {
                let (sock, _) = listener.accept().await.unwrap();
                noise_handshake_responder(sock, &id_r_priv, |_| Ok(join_psk)).await
            });

            let mut cli = TcpStream::connect(addr).await.unwrap();
            cli.write_all(&wire).await.unwrap();
            let _ = cli.shutdown().await;

            // Responder must close without sending any PAKE reply bytes and must not hang.
            let mut reply = [0u8; 64];
            let read_res = timeout(Duration::from_secs(1), cli.read(&mut reply))
                .await
                .unwrap_or_else(|_| panic!("{label}: responder hung instead of closing cleanly"));
            match read_res {
                Ok(0) | Err(_) => {}
                Ok(n) => panic!("{label}: responder must send 0 bytes on malformed PAKE, sent {n}"),
            }

            let srv_res = timeout(Duration::from_secs(1), srv)
                .await
                .unwrap_or_else(|_| panic!("{label}: responder task hung"))
                .unwrap();
            assert!(
                srv_res.is_err(),
                "{label}: responder must reject malformed SPAKE2"
            );
        }
    }
}

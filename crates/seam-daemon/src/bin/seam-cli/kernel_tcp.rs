//! Packet-level impairment for one established IPv4 mock connection, including its ACKs.
//! The optional WinDivert 2.x DLL is loaded only by the loopback benchmark.

use super::{LatencySummary, Link};
use anyhow::{ensure, Context, Result};
use libloading::Library;
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::ffi::CString;
use std::io;
use std::net::TcpStream;
use std::os::windows::io::AsRawSocket;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;
use windows_sys::Win32::Networking::WinSock::{
    TCP_INFO_v0, WSAGetLastError, WSAIoctl, SIO_TCP_INFO, SIO_TCP_SET_ACK_FREQUENCY,
};

fn ioctl(
    stream: &TcpStream,
    code: u32,
    value: u32,
    info: Option<&mut TCP_INFO_v0>,
) -> io::Result<usize> {
    let (output, size) = match info {
        Some(info) => (
            std::ptr::from_mut(info).cast(),
            size_of::<TCP_INFO_v0>() as u32,
        ),
        None => (std::ptr::null_mut(), 0),
    };
    let mut written = 0;
    // Synchronous call. Both buffers and the byte count live until it returns.
    let rc = unsafe {
        WSAIoctl(
            stream.as_raw_socket() as usize,
            code,
            (&raw const value).cast(),
            4,
            output,
            size,
            &mut written,
            std::ptr::null_mut(),
            None,
        )
    };
    if rc == 0 {
        Ok(written as usize)
    } else {
        Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }))
    }
}

pub(super) fn ack_every_packet(stream: &TcpStream) -> Result<()> {
    ioctl(stream, SIO_TCP_SET_ACK_FREQUENCY, 1, None).context("setting TCP ACK frequency")?;
    Ok(())
}

#[derive(Default, Serialize)]
pub(super) struct Counters {
    retransmitted_bytes: u64,
    fast_retransmits: u64,
    timeout_episodes: u64,
    duplicate_acks: u64,
}

impl Counters {
    pub fn read(source: &TcpStream, sink: &TcpStream) -> Result<Self> {
        let mut counters = Self::default();
        for stream in [source, sink] {
            let mut info = TCP_INFO_v0::default();
            ensure!(
                ioctl(stream, SIO_TCP_INFO, 0, Some(&mut info))? == size_of::<TCP_INFO_v0>(),
                "short SIO_TCP_INFO"
            );
            counters.retransmitted_bytes += u64::from(info.BytesRetrans);
            counters.fast_retransmits += u64::from(info.FastRetrans);
            counters.timeout_episodes += u64::from(info.TimeoutEpisodes);
            counters.duplicate_acks += u64::from(info.DupAcksIn);
        }
        Ok(counters)
    }

    pub fn since(self, old: Self) -> Self {
        Self {
            retransmitted_bytes: self.retransmitted_bytes - old.retransmitted_bytes,
            fast_retransmits: self.fast_retransmits - old.fast_retransmits,
            timeout_episodes: self.timeout_episodes - old.timeout_episodes,
            duplicate_acks: self.duplicate_acks - old.duplicate_acks,
        }
    }
}

// WinDivert 2.x NETWORK ABI. Addresses are returned opaque and passed back unchanged.
type Address = [u64; 10];
type Open = unsafe extern "C" fn(*const i8, i32, i16, u64) -> isize;
type Recv = unsafe extern "C" fn(isize, *mut u8, u32, *mut u32, *mut Address) -> i32;
type SendPacket = unsafe extern "C" fn(isize, *const u8, u32, *mut u32, *const Address) -> i32;
type Shutdown = unsafe extern "C" fn(isize, i32) -> i32;
type Close = unsafe extern "C" fn(isize) -> i32;

struct Driver {
    handle: isize,
    recv: Recv,
    send: SendPacket,
    shutdown: Shutdown,
    close: Close,
    _library: Library,
}

impl Driver {
    fn open(filter: &CString) -> Result<Self> {
        let dll = PathBuf::from(std::env::var_os("SEAM_INPUT_WINDIVERT_DLL")
            .context("kernel impairment requires SEAM_INPUT_WINDIVERT_DLL (WinDivert 2.x), an installed driver and an elevated process")?);
        ensure!(dll.is_absolute(), "use an absolute WinDivert DLL path");
        // Symbols belong to the selected DLL. Keep it loaded until the handle is closed.
        unsafe {
            let library = Library::new(dll)?;
            let open: Open = *library.get(b"WinDivertOpen\0")?;
            let recv = *library.get(b"WinDivertRecv\0")?;
            let send = *library.get(b"WinDivertSend\0")?;
            let shutdown = *library.get(b"WinDivertShutdown\0")?;
            let close = *library.get(b"WinDivertClose\0")?;
            let handle = open(filter.as_ptr(), 0, 0, 0x10); // NETWORK, NO_INSTALL
            if handle == -1 {
                return Err(io::Error::last_os_error())
                    .context("opening installed WinDivert driver");
            }
            Ok(Self {
                handle,
                recv,
                send,
                shutdown,
                close,
                _library: library,
            })
        }
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        unsafe {
            (self.close)(self.handle);
        }
    }
}

#[derive(Default)]
struct Observations {
    packets: u64,
    drops: u64,
    acks: u64,
    // First missing byte per dropped data segment, with its direction and capture time.
    lost: Vec<(usize, u32, Instant)>,
    recovered_us: Vec<u64>,
}

impl Observations {
    fn record(
        &mut self,
        direction: usize,
        seq: u32,
        data_len: usize,
        flags: u8,
        dropped: bool,
        now: Instant,
    ) {
        self.packets += 1;
        self.acks += u64::from(data_len == 0 && flags == 0x10);
        self.drops += u64::from(dropped);
        if data_len == 0 {
            return;
        }
        if dropped {
            if !self
                .lost
                .iter()
                .any(|&(d, s, _)| (d, s) == (direction, seq))
            {
                self.lost.push((direction, seq, now));
            }
        } else {
            self.lost.retain(|&(d, s, at)| {
                if d == direction && s.wrapping_sub(seq) < data_len as u32 {
                    self.recovered_us.push((now - at).as_micros() as u64);
                    false
                } else {
                    true
                }
            });
        }
    }
}

#[derive(Serialize)]
pub(super) struct Segments {
    packets: u64,
    drops: u64,
    ack_only: u64,
    outstanding_drops: usize,
    recovery_us: Option<LatencySummary>,
}

pub(super) struct Shim {
    driver: Arc<Driver>,
    reader: Option<JoinHandle<io::Result<()>>>,
    writer: tokio::task::JoinHandle<io::Result<()>>,
    observations: Arc<Mutex<Observations>>,
}

impl Shim {
    pub fn start(
        stream: &TcpStream,
        link: Arc<Link>,
        runtime: &tokio::runtime::Handle,
    ) -> Result<Self> {
        let (src, dst) = (stream.peer_addr()?, stream.local_addr()?);
        ensure!(
            [src, dst]
                .iter()
                .all(|a| a.ip() == std::net::Ipv4Addr::LOCALHOST),
            "expected mock loopback sockets"
        );
        let (src, dst) = (src.port(), dst.port());
        let filter = CString::new(format!("loopback and ip and tcp and ip.SrcAddr == 127.0.0.1 and ip.DstAddr == 127.0.0.1 and ((tcp.SrcPort == {src} and tcp.DstPort == {dst}) or (tcp.SrcPort == {dst} and tcp.DstPort == {src}))"))?;
        let driver = Arc::new(Driver::open(&filter)?);
        let observations = Arc::new(Mutex::new(Observations::default()));
        let obs = observations.clone();
        let capture = driver.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let reader = std::thread::Builder::new()
            .name("seam-bench-tcp".into())
            .spawn(move || {
                let mut buf = vec![0u8; 65535];
                let mut epoch = None;
                let mut index = [0u64; 2];
                loop {
                    let mut n = 0;
                    let mut addr = [0; 10];
                    if unsafe {
                        (capture.recv)(
                            capture.handle,
                            buf.as_mut_ptr(),
                            buf.len() as u32,
                            &mut n,
                            &mut addr,
                        )
                    } == 0
                    {
                        return Err(io::Error::last_os_error());
                    }
                    let now = Instant::now();
                    let start = *link.start.lock().expect("relay clock");
                    if epoch != Some(start) {
                        epoch = Some(start);
                        index = [0; 2];
                    }
                    let ip_header = usize::from(buf[0] & 15) * 4;
                    let packet = &buf[..n as usize];
                    let tcp = packet
                        .get(ip_header..)
                        .filter(|tcp| tcp.len() >= 20)
                        .ok_or_else(|| io::Error::other("invalid TCP header"))?;
                    let direction = usize::from(u16::from_be_bytes([tcp[0], tcp[1]]) != src);
                    let data_len = tcp
                        .len()
                        .checked_sub(usize::from(tcp[12] >> 4) * 4)
                        .ok_or_else(|| io::Error::other("invalid TCP length"))?;
                    let seq = u32::from_be_bytes(tcp[4..8].try_into().expect("sequence"));
                    index[direction] += 1;
                    let (due, lost) = link.profile.delivery(
                        start,
                        now.max(start),
                        index[direction],
                        3 + direction as u64,
                    );
                    obs.lock()
                        .expect("segment counters")
                        .record(direction, seq, data_len, tcp[13], lost, now);
                    if !lost && tx.send((due, addr, packet.to_vec())).is_err() {
                        return Ok(());
                    }
                }
            })?;
        let inject = driver.clone();
        let writer = runtime.spawn(async move {
            let mut pending = BinaryHeap::new();
            loop {
                let due = pending.peek().map(|Reverse((at, _, _))| *at);
                tokio::select! {
                    biased;
                    _ = async { if let Some(at) = due { tokio::time::sleep_until(at).await; } }, if due.is_some() => {
                        let Reverse((_, addr, bytes)): Reverse<(_, Address, Vec<u8>)> = pending.pop().unwrap();
                        if unsafe { (inject.send)(inject.handle, bytes.as_ptr(), bytes.len() as u32, std::ptr::null_mut(), &addr) } == 0 {
                            return Err(io::Error::last_os_error());
                        }
                    }
                    next = rx.recv() => match next {
                        Some((at, addr, bytes)) => pending.push(Reverse((at.into(), addr, bytes))),
                        None => return Ok(()),
                    }
                }
            }
        });
        Ok(Self {
            driver,
            reader: Some(reader),
            writer,
            observations,
        })
    }

    pub fn reset(&self) {
        *self.observations.lock().expect("segment counters") = Observations::default();
    }

    pub fn report(&self) -> Result<Segments> {
        ensure!(
            !self.reader.as_ref().unwrap().is_finished() && !self.writer.is_finished(),
            "packet relay stopped"
        );
        let o = self.observations.lock().expect("segment counters");
        ensure!(o.packets > 0, "no kernel TCP segments intercepted");
        Ok(Segments {
            packets: o.packets,
            drops: o.drops,
            ack_only: o.acks,
            outstanding_drops: o.lost.len(),
            recovery_us: (!o.recovered_us.is_empty())
                .then(|| LatencySummary::from_samples(&o.recovered_us)),
        })
    }
}

impl Drop for Shim {
    fn drop(&mut self) {
        unsafe {
            (self.driver.shutdown)(self.driver.handle, 3);
        }
        let _ = self.reader.take().unwrap().join();
        self.writer.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retransmitted_range_covers_first_missing_bytes_in_its_direction() {
        let mut o = Observations::default();
        let now = Instant::now();
        let later = now + std::time::Duration::from_millis(12);
        o.record(0, u32::MAX - 3, 4, 0x18, true, now);
        o.record(0, 0, 4, 0x18, true, now);
        o.record(0, 0, 4, 0x18, true, later);
        o.record(1, u32::MAX - 3, 8, 0x18, false, later);
        o.record(0, 0, 0, 0x10, false, later);
        assert_eq!((o.lost.len(), o.acks, o.drops), (2, 1, 3));
        o.record(0, u32::MAX - 3, 8, 0x18, false, later);
        assert!(o.lost.is_empty());
        assert_eq!(o.recovered_us, [12_000, 12_000]);
    }
}

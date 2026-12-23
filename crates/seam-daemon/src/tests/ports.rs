//! Test endpoints share a port across transports. Windows may reserve a range for UDP alone.
use std::net::{Ipv4Addr, TcpListener, UdpSocket};

pub(super) fn faces(net: u8) -> (Ipv4Addr, Ipv4Addr) {
    (
        Ipv4Addr::new(127, 77, net, 1),
        Ipv4Addr::new(127, 77, net, 2),
    )
}

pub(super) fn relay_ports(ips: &[Ipv4Addr], routes: &[(usize, usize, u8)]) -> Vec<u16> {
    let mut aliases = vec![Vec::new(); ips.len()];
    for &(a, b, net) in routes {
        // Each face impersonates the opposite host, including its port.
        let (face_a, face_b) = faces(net);
        aliases[a].push(face_b);
        aliases[b].push(face_a);
    }
    ips.iter()
        .zip(aliases)
        .map(|(&ip, faces)| free_port(ip, &faces))
        .collect()
}

pub(super) fn free_port(ip: Ipv4Addr, aliases: &[Ipv4Addr]) -> u16 {
    let first = TcpListener::bind((ip, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    // Spread retries across the dynamic range so a contiguous exclusion cannot consume them all.
    let retries = (1u32..64).map(|i| 49152 + ((u32::from(first) + i * 257) % 16384) as u16);
    choose(ip, aliases, std::iter::once(first).chain(retries))
}

fn choose(ip: Ipv4Addr, aliases: &[Ipv4Addr], candidates: impl Iterator<Item = u16>) -> u16 {
    let mut last = None;
    for port in candidates {
        let result = std::iter::once(ip)
            .chain(aliases.iter().copied())
            .try_for_each(|addr| probe(addr, port).map_err(|error| (addr, port, error)));
        match result {
            Ok(()) => return port,
            Err(failure) => last = Some(failure),
        }
    }
    let (addr, port, error) = last.expect("no port candidates");
    panic!("no shared TCP/UDP test port available, last bind at {addr}:{port} failed: {error}");
}

pub(super) fn probe(ip: Ipv4Addr, port: u16) -> std::io::Result<()> {
    let _tcp = TcpListener::bind((ip, port))?;
    let _udp = UdpSocket::bind((ip, port))?;
    Ok(())
}

#[test]
fn skips_tcp_free_port_with_udp_in_use() {
    check_busy_udp(&[], Ipv4Addr::LOCALHOST);
}

#[cfg(windows)]
#[test]
fn skips_port_with_udp_in_use_only_on_relay_face() {
    let (_, face_b) = faces(250);
    check_busy_udp(&[face_b], face_b);
}

fn check_busy_udp(aliases: &[Ipv4Addr], busy_ip: Ipv4Addr) {
    let ip = Ipv4Addr::LOCALHOST;
    let blocked = free_port(ip, aliases);
    let _busy = UdpSocket::bind((busy_ip, blocked)).unwrap();
    drop(TcpListener::bind((ip, blocked)).unwrap());
    let available = free_port(ip, aliases);
    assert_ne!(blocked, available);
    assert_eq!(choose(ip, aliases, [blocked, available].into_iter()), available);
}

//! RFC 8489 IPv4 Binding responses. No relay, forwarding or alternate source.

use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::{Duration, Instant},
};

use anyhow::Result;
use tokio::{net::UdpSocket, sync::watch};

const COOKIE: [u8; 4] = 0x2112_A442_u32.to_be_bytes();
const MAX_REPLIES_PER_SECOND: u32 = 600;
const MAX_REPLIES_PER_IP: u32 = 30;
const MAX_TRACKED_IPS: usize = 2048;

pub async fn bind(address: &str) -> Result<UdpSocket> {
    let address: SocketAddrV4 = address.parse()?;
    Ok(UdpSocket::bind(address).await?)
}

fn binding_reply(request: &[u8], peer: SocketAddrV4) -> Option<[u8; 32]> {
    let header = request.get(..20)?;
    let length = u16::from_be_bytes([header[2], header[3]]) as usize;
    if header[..2] != [0, 1]
        || header[4..8] != COOKIE
        || length != request.len() - 20
        || !length.is_multiple_of(4)
    {
        return None;
    }
    let mut reply = [0; 32];
    reply[..4].copy_from_slice(&[1, 1, 0, 12]);
    reply[4..20].copy_from_slice(&header[4..20]);
    reply[20..26].copy_from_slice(&[0, 0x20, 0, 8, 0, 1]);
    reply[26..28].copy_from_slice(&(peer.port() ^ 0x2112).to_be_bytes());
    for (encoded, (ip, cookie)) in reply[28..]
        .iter_mut()
        .zip(peer.ip().octets().into_iter().zip(COOKIE))
    {
        *encoded = ip ^ cookie;
    }
    Some(reply)
}

fn valid_peer(peer: SocketAddrV4, allow_loopback: bool) -> bool {
    let ip = *peer.ip();
    peer.port() != 0
        && !ip.is_unspecified()
        && !ip.is_broadcast()
        && !ip.is_multicast()
        && (allow_loopback || !ip.is_loopback())
}

pub async fn serve(socket: UdpSocket, mut shutdown: watch::Receiver<bool>) -> Result<()> {
    let allow_loopback = socket.local_addr().is_ok_and(|addr| addr.ip().is_loopback());
    let mut buffer = [0; 1500];
    let mut window = Instant::now();
    let mut replies = 0u32;
    let mut per_ip: HashMap<Ipv4Addr, u32> = HashMap::new();
    let mut last_error_log = Instant::now() - Duration::from_secs(60);

    loop {
        let received = tokio::select! {
            res = socket.recv_from(&mut buffer) => res,
            _ = shutdown.changed() => return Ok(()),
        };
        let (len, peer) = match received {
            Ok((len, SocketAddr::V4(peer))) => (len, peer),
            Ok(_) => continue,
            Err(error) => {
                // Never bring down the whole server on a transient UDP socket error.
                if last_error_log.elapsed() >= Duration::from_secs(10) {
                    eprintln!("STUN recv_from error: {error}");
                    last_error_log = Instant::now();
                }
                continue;
            }
        };
        if window.elapsed() >= Duration::from_secs(1) {
            window = Instant::now();
            replies = 0;
            per_ip.clear();
        }
        if replies >= MAX_REPLIES_PER_SECOND || !valid_peer(peer, allow_loopback) {
            continue;
        }
        if !peer.ip().is_loopback() {
            let count = if let Some(entry) = per_ip.get_mut(peer.ip()) {
                *entry += 1;
                *entry
            } else if per_ip.len() < MAX_TRACKED_IPS {
                per_ip.insert(*peer.ip(), 1);
                1
            } else {
                MAX_REPLIES_PER_IP + 1
            };
            if count > MAX_REPLIES_PER_IP {
                continue;
            }
        }
        if let Some(reply) = binding_reply(&buffer[..len], peer) {
            replies += 1;
            match socket.send_to(&reply, peer).await {
                Ok(sent) if sent == reply.len() => {}
                Ok(sent) => {
                    if last_error_log.elapsed() >= Duration::from_secs(10) {
                        eprintln!("STUN partial datagram: {sent}/{}", reply.len());
                        last_error_log = Instant::now();
                    }
                }
                Err(error) => {
                    if last_error_log.elapsed() >= Duration::from_secs(10) {
                        eprintln!("STUN send_to error ({peer}): {error}");
                        last_error_log = Instant::now();
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binding_matches_transaction_and_mapped_address() {
        let request = [
            0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
        ];
        let peer = SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 5), 54321);
        let response = binding_reply(&request, peer).unwrap();
        assert_eq!(&response[..4], &[1, 1, 0, 12]);
        assert_eq!(&response[4..20], &request[4..20]);
        assert_eq!(
            &response[20..],
            &[0, 32, 0, 8, 0, 1, 0xf5, 0x23, 0xea, 0x12, 0xd5, 0x47]
        );
        assert!(binding_reply(&request[..19], peer).is_none());
        assert!(binding_reply(&response, peer).is_none());
    }
}

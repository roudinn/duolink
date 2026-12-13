//! Peer-to-peer media and input. The signaling server only exchanges addresses.
//!
//! The host's Sunshine listens on 127.0.0.1 only. One QUIC connection between
//! the two DuoLink processes carries everything: Sunshine's TCP ports as QUIC
//! streams and its UDP media ports as unreliable QUIC datagrams. On the guest,
//! Moonlight talks to 127.0.0.2, where DuoLink mirrors the same ports.
//!
//! The guest compares the media RTT of the invite's LAN addresses, a
//! UPnP-forwarded port and a STUN-reflexive public address.
//! For the last one both NATs must be opened at once, so the guest publishes
//! its own candidates (encrypted with the invite token) through the VPS and
//! both sides fire punch packets at each other while QUIC retries its handshake.

#[cfg(test)]
#[path = "network_qa.rs"]
mod network_qa;

use std::{
    cell::Cell,
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, ToSocketAddrs, UdpSocket as StdUdpSocket},
    sync::{
        Arc, Mutex, mpsc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use quinn::{
    AckFrequencyConfig, ClientConfig, Connection, Endpoint, EndpointConfig, MtuDiscoveryConfig,
    ServerConfig, TokioRuntime, TransportConfig, VarInt,
    congestion::{Controller, ControllerFactory},
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
};
use rand::{RngCore, rngs::OsRng};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream, UdpSocket},
    runtime::Runtime,
};
use crate::{
    datagram::{DatagramSender, LOCAL_PACKET, PacketPool},
    infra::{self, Subscription},
    platform::prioritize_thread,
    protocol::{CONTROL_PORT, Candidate, Identity, MEDIA_PORT, PathKind, Pin},
};

pub const TUNNEL_PORT: u16 = 48170;
/// Where the guest mirrors the host's ports, so a host on the same PC (127.0.0.1) never collides.
/// A second guest on the same PC (tests) takes the next address.
pub const GUEST_LOOPBACK: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
const HOST_LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;
pub const TCP_PORTS: [u16; 4] = [CONTROL_PORT, MEDIA_PORT - 5, MEDIA_PORT, MEDIA_PORT + 21];
const VIDEO_PORT: u16 = MEDIA_PORT + 9;
pub const UDP_PORTS: [u16; 4] = [VIDEO_PORT, MEDIA_PORT + 10, MEDIA_PORT + 11, crate::audio::AUDIO_PORT];
const ALPN: &[u8] = b"duolink/2";
/// Public STUN servers, so external address and NAT type are always discovered
/// without depending on any private server.
const STUN_SERVERS: [&str; 4] = [
    "stun.l.google.com:19302",
    "stun1.l.google.com:19302",
    "stun.cloudflare.com:3478",
    "stun.stunprotocol.org:3478",
];
/// Upper bound for one STUN round trip when the server is unreachable; lets the
/// whole discovery finish in well under a second even when our VPS is down.
const STUN_TIMEOUT: Duration = Duration::from_millis(900);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const ROUTE_WINDOW: Duration = Duration::from_millis(500);
const ROUTE_PINGS: usize = 3;
/// When the relay is unreachable, keep hammering the invite's addresses with
/// QUIC Initial and punch packets before giving up.
const LAST_RESORT: Duration = Duration::from_secs(6);
const MAX_QUIC_UDP_PAYLOAD: u16 = 1232;
/// Datagram "port" reserved for the bandwidth probe; Sunshine never uses 0.
const PROBE_PORT: u16 = 0;
/// The capacity probe sends at this rate; reaching most of it means the
/// path is not the bottleneck.
pub const PROBE_MBPS: u32 = 300;

/// Datagrams the tunnel could not send (too large or no connection).
static DROPPED: AtomicU64 = AtomicU64::new(0);
#[cfg(test)]
static LOCAL_VIDEO_SENT: AtomicU64 = AtomicU64::new(0);

pub fn dropped() -> u64 {
    DROPPED.load(Ordering::Relaxed)
}

pub(crate) fn record_drop() {
    DROPPED.fetch_add(1, Ordering::Relaxed);
}

#[cfg(test)]
fn forward(conn: &Connection, port: u16, payload: &[u8]) {
    if conn.send_datagram(tag(port, payload)).is_err() {
        record_drop();
    }
}

/* ------------------------------------------------------------------ STUN */

const STUN_MAGIC: u32 = 0x2112_A442;

fn stun_request(txid: &[u8; 12]) -> [u8; 20] {
    let mut request = [0u8; 20];
    request[..2].copy_from_slice(&0x0001u16.to_be_bytes());
    request[4..8].copy_from_slice(&STUN_MAGIC.to_be_bytes());
    request[8..].copy_from_slice(txid);
    request
}

fn parse_stun(message: &[u8], txid: &[u8; 12]) -> Option<SocketAddrV4> {
    if message.len() < 20 || message[..2] != [0x01, 0x01] || &message[8..20] != txid {
        return None;
    }
    let mut at = 20;
    let mut mapped = None;
    while at + 4 <= message.len() {
        let kind = u16::from_be_bytes([message[at], message[at + 1]]);
        let len = u16::from_be_bytes([message[at + 2], message[at + 3]]) as usize;
        let value = message.get(at + 4..at + 4 + len)?;
        if len >= 8 && value[1] == 0x01 {
            let port = u16::from_be_bytes([value[2], value[3]]);
            let ip = u32::from_be_bytes([value[4], value[5], value[6], value[7]]);
            match kind {
                0x0020 => {
                    return Some(SocketAddrV4::new(
                        Ipv4Addr::from(ip ^ STUN_MAGIC),
                        port ^ (STUN_MAGIC >> 16) as u16,
                    ));
                }
                0x0001 => mapped = Some(SocketAddrV4::new(Ipv4Addr::from(ip), port)),
                _ => {}
            }
        }
        at += 4 + len.div_ceil(4) * 4;
    }
    mapped
}

fn stun_servers() -> Vec<SocketAddr> {
    // Resolve all STUN hostnames in parallel with a tight budget so a slow DNS
    // lookup cannot stall lobby creation or guest connect.
    let (tx, rx) = mpsc::channel();
    for &host in &STUN_SERVERS {
        let tx = tx.clone();
        thread::spawn(move || {
            if let Ok(mut addrs) = host.to_socket_addrs()
                && let Some(addr) = addrs.find(SocketAddr::is_ipv4)
            {
                let _ = tx.send(addr);
            }
        });
    }
    drop(tx);
    let deadline = Instant::now() + Duration::from_millis(400);
    let mut resolved = Vec::with_capacity(STUN_SERVERS.len());
    while resolved.len() < STUN_SERVERS.len() {
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        match rx.recv_timeout(left) {
            Ok(addr) => resolved.push(addr),
            Err(_) => break,
        }
    }
    resolved
}

/// All STUN origins in polling order, deduplicated so duplicate IPs never
/// stall `stun_batch` until its full timeout.
fn stun_origins() -> Vec<SocketAddr> {
    let mut servers = Vec::with_capacity(STUN_SERVERS.len() + infra::STUN.len());
    for addr in stun_servers().into_iter().chain(infra::STUN.map(SocketAddr::V4)) {
        if !servers.contains(&addr) {
            servers.push(addr);
        }
    }
    servers
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Mapping {
    #[default]
    Unknown,
    Public,
    SamePort,
    ChangesWithDestination,
}

impl Mapping {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "Не удалось определить",
            Self::Public => "Публичный IPv4",
            Self::SamePort => "Внешний порт совпал",
            Self::ChangesWithDestination => "Внешний порт меняется",
        }
    }
}

/// What the STUN servers observed from this socket.
#[derive(Clone, Copy, Debug, Default)]
pub struct Reflexive {
    pub addr: Option<SocketAddrV4>,
    server: Option<SocketAddr>,
    pub mapping: Mapping,
}

fn stun_batch(socket: &StdUdpSocket, servers: &[SocketAddr], wait: Duration) -> Vec<(SocketAddr, SocketAddrV4)> {
    let mut requests: Vec<_> = servers.iter().map(|&server| {
        let mut transaction = [0; 12];
        OsRng.fill_bytes(&mut transaction);
        (server, transaction, None::<SocketAddrV4>)
    }).collect();
    if requests.is_empty() {
        return Vec::new();
    }
    let mut buffer = [0; 512];
    let enough = requests.len().min(2);
    let per_attempt = (wait / 2).max(Duration::from_millis(100));
    let overall_deadline = Instant::now() + wait;
    for _ in 0..2 {
        for (server, transaction, answer) in &requests {
            if answer.is_none() {
                let _ = socket.send_to(&stun_request(transaction), server);
            }
        }
        let attempt_deadline = (Instant::now() + per_attempt).min(overall_deadline);
        while requests.iter().filter(|r| r.2.is_some()).count() < enough
            && let Some(left) = attempt_deadline.checked_duration_since(Instant::now())
        {
            if socket.set_read_timeout(Some(left.max(Duration::from_millis(1)))).is_err() {
                break;
            }
            match socket.recv_from(&mut buffer) {
                Ok((count, from)) => {
                    for (server, transaction, answer) in &mut requests {
                        if *server == from
                            && answer.is_none()
                            && let Some(mapped) = parse_stun(&buffer[..count], transaction)
                        {
                            *answer = Some(mapped);
                            break;
                        }
                    }
                }
                Err(error) if reset(&error) => {}
                Err(_) => break,
            }
        }
        if requests.iter().filter(|r| r.2.is_some()).count() >= enough
            || Instant::now() >= overall_deadline
        {
            break;
        }
    }
    requests.into_iter().filter_map(|(server, _, answer)| Some((server, answer?))).collect()
}

fn discover(socket: &StdUdpSocket) -> Reflexive {
    // Ask everyone at once with a short budget. When the VPS is down, the
    // public servers still answer within the window; when everything is up,
    // answers from distinct origins let us distinguish Full Cone from
    // Symmetric NAT. Keep the VPS mapping in the result so peers that reach it
    // can still rendezvous through it.
    let servers = stun_origins();
    let answers = stun_batch(socket, &servers, STUN_TIMEOUT);
    let Some(&(server, addr)) = answers.first() else { return Reflexive::default() };
    let mapping = if answers.iter().any(|(_, other)| *other != addr) {
        Mapping::ChangesWithDestination
    } else if socket.local_addr().is_ok_and(|local| local.port() == addr.port())
        && local_addresses().contains(addr.ip())
    {
        Mapping::Public
    } else if answers.len() > 1 {
        Mapping::SamePort
    } else {
        Mapping::Unknown
    };
    Reflexive { addr: Some(addr), server: Some(server), mapping }
}

pub(crate) fn diagnose_network() -> Mapping {
    bind_direct_udp(0).map_or(Mapping::Unknown, |socket| discover(&socket).mapping)
}

/// Discovers public (STUN) and LAN IPv4 UDP candidates for the given bound socket.
pub(crate) fn discover_mesh_candidates(socket: &StdUdpSocket) -> Vec<SocketAddrV4> {
    let mut addrs = Vec::new();
    if let Some(reflexive) = discover(socket).addr {
        addrs.push(reflexive);
    }
    if let Ok(SocketAddr::V4(local)) = socket.local_addr() {
        let port = local.port();
        for ip in lan_addresses() {
            let candidate = SocketAddrV4::new(ip, port);
            if !addrs.contains(&candidate) {
                addrs.push(candidate);
            }
        }
        let loopback = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        if !addrs.contains(&loopback) {
            addrs.push(loopback);
        }
    }
    addrs
}

/* ------------------------------------------------------------------ UPnP */

/// An open port mapping, closed again when the session ends.
pub struct PortMapping {
    kind: PortMappingKind,
    internal_port: u16,
    port: u16,
}

enum PortMappingKind {
    Upnp(igd_next::Gateway),
    NatPmp,
}

impl PortMapping {
    fn remove(&mut self) {
        match &mut self.kind {
            PortMappingKind::Upnp(gateway) => {
                let _ = gateway.remove_port(igd_next::PortMappingProtocol::UDP, self.port);
            }
            PortMappingKind::NatPmp => {
                // RFC 6886 §3.4: delete mapping with internal_port, suggested external port 0, lifetime 0.
                if let Ok(gateway) = natpmp::get_default_gateway()
                    && let Ok(mut client) = natpmp::Natpmp::new_with(gateway)
                {
                    let _ = client.send_port_mapping_request(
                        natpmp::Protocol::UDP,
                        self.internal_port,
                        0,
                        0,
                    );
                }
            }
        }
    }
}

impl Drop for PortMapping {
    fn drop(&mut self) {
        // Avoid blocking session teardown on a slow UPnP SOAP response.
        let kind = std::mem::replace(&mut self.kind, PortMappingKind::NatPmp);
        let internal_port = self.internal_port;
        let port = self.port;
        thread::spawn(move || {
            let mut mapping = PortMapping { kind, internal_port, port };
            mapping.remove();
            // Do not re-run Drop recursively.
            std::mem::forget(mapping);
        });
    }
}

fn shared_address(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    a == 100 && (64..128).contains(&b)
}

/// Tries NAT-PMP (RFC 6886) on the default gateway. Returns the public endpoint.
fn forward_natpmp(port: u16) -> Option<(SocketAddrV4, PortMapping)> {
    let gateway = natpmp::get_default_gateway().ok()?;
    let mut client = natpmp::Natpmp::new_with(gateway).ok()?;

    // Read a reply, sleeping between attempts as the non-blocking client expects.
    fn await_reply(client: &mut natpmp::Natpmp, want: fn(&natpmp::Response) -> bool) -> Option<natpmp::Response> {
        for _ in 0..12 {
            if let Ok(reply) = client.read_response_or_retry()
                && want(&reply)
            {
                return Some(reply);
            }
            thread::sleep(Duration::from_millis(100));
        }
        None
    }

    // The public address comes from a separate request.
    let external = {
        client.send_public_address_request().ok()?;
        match await_reply(&mut client, |r| matches!(r, natpmp::Response::Gateway(_)))? {
            natpmp::Response::Gateway(reply) => *reply.public_address(),
            _ => return None,
        }
    };
    if external.is_private() || shared_address(external) || external.is_unspecified() {
        return None;
    }

    // Now open the UDP mapping.
    client
        .send_port_mapping_request(natpmp::Protocol::UDP, port, port, 6 * 3600)
        .ok()?;
    let external_port = match await_reply(&mut client, |r| matches!(r, natpmp::Response::UDP(_)))? {
        natpmp::Response::UDP(mapping) => mapping.public_port(),
        _ => return None,
    };
    Some((
        SocketAddrV4::new(external, external_port),
        PortMapping {
            kind: PortMappingKind::NatPmp,
            internal_port: port,
            port: external_port,
        },
    ))
}

/// Asks the router to forward `port`. Returns the public endpoint, unless the
/// router itself sits behind another NAT (then forwarding would not help).
fn forward_port(port: u16) -> Option<(SocketAddrV4, PortMapping)> {
    forward_upnp(port).or_else(|| forward_natpmp(port))
}

fn forward_upnp(port: u16) -> Option<(SocketAddrV4, PortMapping)> {
    let gateway = igd_next::search_gateway(igd_next::SearchOptions {
        timeout: Some(Duration::from_millis(2500)),
        single_search_timeout: Some(Duration::from_millis(2500)),
        ..Default::default()
    })
    .ok()?;
    let IpAddr::V4(external) = gateway.get_external_ip().ok()? else {
        return None;
    };
    if external.is_private() || shared_address(external) || external.is_unspecified() {
        return None;
    }
    // The LAN address that routes to the gateway.
    let probe = StdUdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    probe.connect(gateway.addr).ok()?;
    let IpAddr::V4(local) = probe.local_addr().ok()?.ip() else {
        return None;
    };
    let target = SocketAddr::from((local, port));
    let protocol = igd_next::PortMappingProtocol::UDP;
    let lease = 6 * 3600;
    let external_port = match gateway.add_port(protocol, port, target, lease, "DuoLink") {
        Ok(()) => port,
        Err(_) => gateway.add_any_port(protocol, target, lease, "DuoLink").ok()?,
    };
    Some((
        SocketAddrV4::new(external, external_port),
        PortMapping {
            kind: PortMappingKind::Upnp(gateway),
            internal_port: port,
            port: external_port,
        },
    ))
}

/// Opens a UPnP or NAT-PMP UDP port mapping for the P2P voice/chat/screen mesh.
pub(crate) fn map_mesh_port(port: u16) -> Option<(SocketAddrV4, PortMapping)> {
    forward_upnp(port).or_else(|| forward_natpmp(port))
}

/* ------------------------------------------------------------ signalling */

fn derive(token: &[u8; 16], label: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(label);
    hash.update(token);
    hash.finalize().into()
}

fn topic(token: &[u8; 16], network: bool) -> String {
    let digest = derive(token, if network { b"duolink/network/topic" } else { b"duolink/topic" });
    let hex: String = digest[..16].iter().map(|b| format!("{b:02x}")).collect();
    let prefix = if network { "duolink-n-" } else { "duolink-" };
    format!("{prefix}{hex}")
}

fn cipher(token: &[u8; 16], network: bool) -> LessSafeKey {
    let label: &[u8] = if network { b"duolink/network/key" } else { b"duolink/key" };
    LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &derive(token, label)).unwrap())
}

fn seal(token: &[u8; 16], addrs: &[SocketAddrV4]) -> String {
    let plain: Vec<u8> = addrs
        .iter()
        .flat_map(|addr| {
            let mut bytes = addr.ip().octets().to_vec();
            bytes.extend_from_slice(&addr.port().to_be_bytes());
            bytes
        })
        .collect();
    seal_message(token, false, plain)
}

fn seal_message(token: &[u8; 16], network: bool, mut plain: Vec<u8>) -> String {
    let mut nonce = [0u8; 12];
    OsRng.fill_bytes(&mut nonce);
    cipher(token, network)
        .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut plain)
        .unwrap();
    let mut message = nonce.to_vec();
    message.extend_from_slice(&plain);
    URL_SAFE_NO_PAD.encode(message)
}

fn unseal(token: &[u8; 16], text: &str) -> Option<Vec<SocketAddrV4>> {
    let plain = open_message(token, false, text)?;
    if plain.len() % 6 != 0 || plain.len() > 6 * 16 {
        return None;
    }
    Some(
        plain
            .as_chunks::<6>()
            .0
            .iter()
            .map(|c| SocketAddrV4::new(Ipv4Addr::new(c[0], c[1], c[2], c[3]), u16::from_be_bytes([c[4], c[5]])))
            .collect(),
    )
}

fn open_message(token: &[u8; 16], network: bool, text: &str) -> Option<Vec<u8>> {
    let mut bytes = URL_SAFE_NO_PAD.decode(text.trim()).ok()?;
    if bytes.len() < 12 + 16 {
        return None;
    }
    let nonce = Nonce::try_assume_unique_for_key(&bytes[..12]).ok()?;
    let plain = cipher(token, network)
        .open_in_place(nonce, Aad::empty(), &mut bytes[12..])
        .ok()?;
    Some(plain.to_vec())
}

fn publish(topic: String, body: String) {
    thread::spawn(move || {
        for _ in 0..2 {
            if infra::post(&topic, &body, "4").is_ok_and(|status| (200..300).contains(&status)) {
                break;
            }
        }
    });
}

#[derive(Clone, Copy)]
struct HostNetwork {
    mapping: Mapping,
    forwarded: bool,
}

impl HostNetwork {
    fn publish(self, token: [u8; 16]) {
        let body = seal_message(&token, true, vec![self.mapping as u8, u8::from(self.forwarded)]);
        publish(topic(&token, true), body);
    }

    fn read(token: [u8; 16]) -> Option<Self> {
        let topic = topic(&token, true);
        let message = infra::history(&topic, "3").ok()?.pop()?;
        let plain = open_message(&token, true, &message.message)?;
        let [mapping, forwarded] = plain[..] else { return None };
        let mapping = match mapping {
            1 => Mapping::Public,
            2 => Mapping::SamePort,
            3 => Mapping::ChangesWithDestination,
            _ => Mapping::Unknown,
        };
        Some(Self { mapping, forwarded: forwarded == 1 })
    }
}

/// Sends throwaway datagrams so our NAT opens a mapping towards each target.
/// QUIC ignores them on arrival.
fn punch(socket: &StdUdpSocket, targets: Vec<SocketAddrV4>, for_how_long: Duration, active: Arc<AtomicBool>) {
    let Ok(socket) = socket.try_clone() else { return };
    thread::spawn(move || {
        let until = Instant::now() + for_how_long;
        while active.load(Ordering::Relaxed) && Instant::now() < until {
            for target in &targets {
                let _ = socket.send_to(&[0], target);
            }
            thread::sleep(Duration::from_millis(80));
        }
    });
}

/* ------------------------------------------------------------------ QUIC */

/// Video is paced by the encoder's bitrate, not by loss: a congestion window
/// would only queue frames and add latency. FEC in Sunshine covers loss.
/// Exceed `u32::MAX` so `quinn-proto`'s pacer takes its unpaced fast path
/// instead of pausing large (>308 KiB) keyframes on a timer.
#[derive(Clone)]
struct Unthrottled;

const WINDOW: u64 = (u32::MAX as u64) + 1;

impl Controller for Unthrottled {
    fn on_congestion_event(&mut self, _: Instant, _: Instant, _: bool, _: u64) {}
    fn on_mtu_update(&mut self, _: u16) {}
    fn window(&self) -> u64 {
        WINDOW
    }
    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }
    fn initial_window(&self) -> u64 {
        WINDOW
    }
    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any> {
        self
    }
}

impl ControllerFactory for Unthrottled {
    fn build(self: Arc<Self>, _: Instant, _: u16) -> Box<dyn Controller> {
        Box::new(Unthrottled)
    }
}

fn transport(host: bool) -> Arc<TransportConfig> {
    let mut config = TransportConfig::default();
    let mut discovery = MtuDiscoveryConfig::default();
    discovery.upper_bound(MAX_QUIC_UDP_PAYLOAD);
    let mut ack = AckFrequencyConfig::default();
    // Cut reverse-path ACK PPS ~4x during high-rate video while keeping
    // low-rate control/ENet ACK delay bounded to 5 ms.
    ack.ack_eliciting_threshold(VarInt::from_u32(8));
    ack.max_ack_delay(Some(Duration::from_millis(5)));
    config
        // Rides out a short Wi-Fi dropout; a clean disconnect is still instant.
        .max_idle_timeout(Some(Duration::from_secs(10).try_into().unwrap()))
        .keep_alive_interval(Some(Duration::from_millis(500)))
        // Faster Initial PTO (~120-180 ms) so NAT hole-punching retries land
        // well inside ROUTE_WINDOW (500 ms).
        .initial_rtt(Duration::from_millis(60))
        .initial_mtu(1200)
        .mtu_discovery_config(Some(discovery))
        .ack_frequency_config(Some(ack))
        // Bound stale receive backlog: 2 MiB on guest (~1s at 16 Mbps),
        // 256 KiB on host (tiny input/control traffic).
        .datagram_receive_buffer_size(Some(if host { 256 << 10 } else { 2 << 20 }))
        // Keep Quinn's FIFO shallow so DatagramSender can prioritize audio and
        // input without 192 KiB of queued video ahead of them.
        .datagram_send_buffer_size(64 << 10)
        .max_concurrent_bidi_streams(VarInt::from_u32(64))
        .congestion_controller_factory(Arc::new(Unthrottled));
    Arc::new(config)
}

fn endpoint_config() -> EndpointConfig {
    let mut config = EndpointConfig::default();
    config.max_udp_payload_size(MAX_QUIC_UDP_PAYLOAD).expect("valid QUIC payload limit");
    config
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn server_config(identity: &Identity) -> Result<ServerConfig> {
    let mut tls = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![identity.cert_der.clone()], identity.key_der().into())?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    config.transport_config(transport(true));
    Ok(config)
}

fn client_config(fingerprint: [u8; 32]) -> Result<ClientConfig> {
    let mut tls = rustls::ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pin(fingerprint)))
        .with_no_client_auth();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    config.transport_config(transport(false));
    Ok(config)
}

/// A video frame at high bitrate arrives as a burst far larger than Windows'
/// default 64 KB socket buffer; without room for it the burst is dropped.
const RECEIVE_BUFFER: usize = 4 << 20;
const SEND_BUFFER: usize = 4 << 20;

fn enlarge(socket: socket2::SockRef<'_>) {
    let _ = socket.set_recv_buffer_size(RECEIVE_BUFFER);
    let _ = socket.set_send_buffer_size(SEND_BUFFER);
}

#[derive(Default)]
struct ProbeGate {
    streaming: AtomicBool,
    running: tokio::sync::Mutex<()>,
}

/// Host side of the bandwidth probe. A zero count means it was skipped.
async fn probe_send(conn: Connection, mut reply: quinn::SendStream, mut recv: quinn::RecvStream, probes: &ProbeGate) {
    let mut request = [0u8; 8];
    if recv.read_exact(&mut request).await.is_err() {
        return;
    }
    let mbps = u32::from_be_bytes(request[..4].try_into().unwrap()).clamp(1, PROBE_MBPS);
    let time = Duration::from_millis(u32::from_be_bytes(request[4..].try_into().unwrap()).clamp(100, 1500) as u64);
    let size = conn.max_datagram_size().unwrap_or(1100).clamp(64, 1100);
    let payload = tag(PROBE_PORT, &[0u8; 1100][..size - 2]);
    let rate = mbps as f64 * 1e6 / 8.0;
    let start = Instant::now();
    let mut sent: u64 = 0;
    if !probes.streaming.load(Ordering::Acquire)
        && let Ok(_guard) = probes.running.try_lock()
    {
        // Cap per-tick bursts so a coarse timer tick cannot dump hundreds of
        // KiB into a home router FIFO and artificially inflate FEC.
        let max_burst = (24 * 1024).max(size as u64 * 4);
        while !probes.streaming.load(Ordering::Acquire) && start.elapsed() < time {
            let due = (start.elapsed().as_secs_f64() * rate) as u64;
            let tick_cap = sent.saturating_add(max_burst);
            let target = due.min(tick_cap);
            while sent < target && !probes.streaming.load(Ordering::Acquire) {
                if conn.datagram_send_buffer_space() < payload.len() + 8 * 1024 || conn.send_datagram(payload.clone()).is_err() {
                    break;
                }
                sent += size as u64;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        if probes.streaming.load(Ordering::Acquire) {
            sent = 0;
        }
    }
    let _ = reply.write_all(&sent.to_be_bytes()).await;
    let _ = reply.finish();
}

/// Datagram ports 1 and 2 carry an echo over the media path itself, so the
/// latency shown is what a video packet experiences: no ACK delays, no timers.
const PING_PORT: u16 = 1;
const PONG_PORT: u16 = 2;

pub struct Pinger {
    origin: Instant,
    rtt_us: AtomicU64,
    last_pong_us: AtomicU64,
    idle_min_us: AtomicU64,
}

impl Pinger {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            origin: Instant::now(),
            rtt_us: AtomicU64::new(0),
            last_pong_us: AtomicU64::new(0),
            idle_min_us: AtomicU64::new(u64::MAX),
        })
    }

    fn stamp(&self) -> [u8; 8] {
        (self.origin.elapsed().as_micros() as u64).to_be_bytes()
    }

    fn record(&self, payload: &[u8]) {
        let Ok(sent) = <[u8; 8]>::try_from(payload) else { return };
        let now = self.origin.elapsed().as_micros() as u64;
        let Some(sample) = now.checked_sub(u64::from_be_bytes(sent)).filter(|age| *age < 5_000_000) else { return };
        let sample = sample.max(1);
        if now <= 2_000_000 {
            self.idle_min_us.fetch_min(sample, Ordering::Relaxed);
        }
        let previous = self.rtt_us.load(Ordering::Relaxed);
        let smoothed = if previous == 0 { sample } else { (previous * 3 + sample) / 4 };
        self.rtt_us.store(smoothed, Ordering::Relaxed);
        self.last_pong_us.store(now, Ordering::Relaxed);
    }

    pub fn rtt(&self) -> Option<Duration> {
        match self.rtt_us.load(Ordering::Relaxed) {
            0 => None,
            us => Some(Duration::from_micros(us)),
        }
    }

    fn idle_min(&self) -> Option<Duration> {
        let us = self.idle_min_us.load(Ordering::Relaxed);
        (us != u64::MAX).then(|| Duration::from_micros(us))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct UploadSample {
    pub sent: u64,
    pub lost: u64,
    pub bytes: u64,
    pub rtt: Option<Duration>,
    pub idle_rtt: Option<Duration>,
}

impl UploadSample {
    fn read(conn: &Connection, pinger: &Pinger) -> Self {
        let stats = conn.stats();
        let now = pinger.origin.elapsed().as_micros() as u64;
        let last = pinger.last_pong_us.load(Ordering::Relaxed);
        Self {
            sent: stats.path.sent_packets,
            lost: stats.path.lost_packets,
            bytes: stats.udp_tx.bytes,
            rtt: pinger.rtt().filter(|_| now.saturating_sub(last) < 1_000_000),
            idle_rtt: pinger.idle_min(),
        }
    }
}

/// Answers and times pings; true when the datagram was one.
fn ping_datagram(conn: &Connection, pinger: &Pinger, port: u16, payload: &[u8]) -> bool {
    match port {
        PING_PORT => {
            if payload.len() == 8 {
                let _ = conn.send_datagram(tag(PONG_PORT, payload));
            }
            true
        }
        PONG_PORT => {
            pinger.record(payload);
            true
        }
        _ => false,
    }
}

async fn ping_loop(conn: Connection, pinger: Arc<Pinger>) {
    // Keep RTT probes out of the media forwarding queue.
    while conn.close_reason().is_none() {
        let _ = conn.send_datagram(tag(PING_PORT, &pinger.stamp()));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[derive(Default)]
struct ProbeStats {
    bytes: u64,
    first: Option<Instant>,
    last: Option<Instant>,
}

/// Measured host→guest throughput.
#[derive(Clone, Copy, Debug)]
pub struct Bandwidth {
    pub mbps: f64,
    /// The path, not the probe, set the rate.
    pub limited: bool,
    /// Share of the offered bytes that never arrived.
    pub loss: f64,
}

fn runtime() -> Result<Runtime> {
    let workers = thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4));
    Ok(tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .on_thread_start(prioritize_thread)
        .thread_name("duolink-net")
        .enable_all()
        .build()?)
}

/// Joins a QUIC stream pair and a TCP socket until either side closes or resets.
async fn pipe(tcp: TcpStream, mut send: quinn::SendStream, mut recv: quinn::RecvStream) {
    let _ = tcp.set_nodelay(true);
    let (mut tcp_read, mut tcp_write) = tcp.into_split();
    let upstream = async {
        let res = tokio::io::copy(&mut tcp_read, &mut send).await;
        let _ = send.finish();
        res
    };
    let downstream = async {
        let res = tokio::io::copy(&mut recv, &mut tcp_write).await;
        let _ = tcp_write.shutdown().await;
        res
    };
    tokio::pin!(upstream);
    tokio::pin!(downstream);
    tokio::select! {
        res = &mut upstream => {
            if res.is_ok() {
                let _ = downstream.await;
            }
        }
        res = &mut downstream => {
            if res.is_ok() {
                let _ = upstream.await;
            }
        }
    }
}

fn tag(port: u16, payload: &[u8]) -> Bytes {
    let mut datagram = Vec::with_capacity(payload.len() + 2);
    datagram.extend_from_slice(&port.to_be_bytes());
    datagram.extend_from_slice(payload);
    Bytes::from(datagram)
}

fn reset(error: &std::io::Error) -> bool {
    // Windows reports a previous ICMP "port unreachable" on the next recv.
    error.kind() == std::io::ErrorKind::ConnectionReset
}

fn transient_udp(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::ConnectionAborted
    ) || matches!(
        error.raw_os_error(),
        Some(
            windows_sys::Win32::Networking::WinSock::WSAENETRESET
                | windows_sys::Win32::Networking::WinSock::WSAECONNABORTED
        )
    )
}

fn oversized(error: &std::io::Error) -> bool {
    error.raw_os_error() == Some(windows_sys::Win32::Networking::WinSock::WSAEMSGSIZE)
}

fn pack_addr(addr: SocketAddr) -> u64 {
    match addr {
        SocketAddr::V4(v4) => ((u32::from(*v4.ip()) as u64) << 16) | u64::from(v4.port()) | (1 << 48),
        SocketAddr::V6(_) => 0,
    }
}

fn unpack_addr(packed: u64) -> Option<SocketAddr> {
    if packed == 0 {
        return None;
    }
    let ip = Ipv4Addr::from(((packed >> 16) & 0xffff_ffff) as u32);
    let port = (packed & 0xffff) as u16;
    Some(SocketAddr::V4(SocketAddrV4::new(ip, port)))
}

/// Host side: Sunshine's ports reached through 127.0.0.1.
async fn serve_host(conn: Connection, pinger: Arc<Pinger>, ports: Arc<Mutex<LinkPorts>>, probes: Arc<ProbeGate>) {
    let mut tasks = tokio::task::JoinSet::new();
    let sender = DatagramSender::new(conn.clone());
    let sending = sender.clone();
    tasks.spawn(async move { sending.run().await });
    tasks.spawn(ping_loop(conn.clone(), pinger.clone()));
    let mut sockets = HashMap::new();
    for port in UDP_PORTS {
        let Ok(socket) = UdpSocket::bind((HOST_LOOPBACK, 0)).await else { return };
        enlarge(socket2::SockRef::from(&socket));
        if socket.connect((HOST_LOOPBACK, port)).await.is_err() {
            return;
        }
        if port == crate::audio::AUDIO_PORT {
            ports.lock().unwrap().audio = socket.local_addr().ok();
        }
        let socket = Arc::new(socket);
        sockets.insert(port, socket.clone());
        let sender = sender.clone();
        let conn = conn.clone();
        tasks.spawn(async move {
            let mut buffer = [0; LOCAL_PACKET];
            let mut pool = PacketPool::new(port == VIDEO_PORT);
            if port == VIDEO_PORT {
                // Drain ready loopback video bursts in small batches so Quinn
                // can coalesce UDP GSO segments instead of waking per packet.
                loop {
                    if socket.readable().await.is_err() {
                        conn.close(VarInt::from_u32(4), b"udp-closed");
                        break;
                    }
                    for _ in 0..16 {
                        match socket.try_recv(&mut buffer) {
                            Ok(count) => sender.enqueue(&mut pool, port, &buffer[..count], false),
                            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(error) if transient_udp(&error) => {}
                            Err(error) if oversized(&error) => record_drop(),
                            Err(_) => {
                                conn.close(VarInt::from_u32(4), b"udp-closed");
                                return;
                            }
                        }
                    }
                }
            } else {
                loop {
                    match socket.recv(&mut buffer).await {
                        Ok(count) => sender.enqueue(&mut pool, port, &buffer[..count], true),
                        Err(error) if transient_udp(&error) => {}
                        Err(error) if oversized(&error) => record_drop(),
                        Err(_) => {
                            conn.close(VarInt::from_u32(4), b"udp-closed");
                            break;
                        }
                    }
                }
            }
        });
    }
    {
        let conn = conn.clone();
        tasks.spawn(async move {
            while let Ok(datagram) = conn.read_datagram().await {
                if datagram.len() < 2 {
                    continue;
                }
                let port = u16::from_be_bytes([datagram[0], datagram[1]]);
                if ping_datagram(&conn, &pinger, port, &datagram[2..]) {
                    continue;
                }
                // The guest's audio hello registers its local playback socket.
                // The host selects recipients using the approved control sockets.
                if port == crate::audio::AUDIO_PORT {
                    continue;
                }
                if let Some(socket) = sockets.get(&port) {
                    let payload = &datagram[2..];
                    if let Err(error) = socket.try_send(payload)
                        && error.kind() == std::io::ErrorKind::WouldBlock
                    {
                        let _ = socket.send(payload).await;
                    }
                }
            }
        });
    }
    while let Ok((send, mut recv)) = conn.accept_bi().await {
        let conn = conn.clone();
        let ports = ports.clone();
        let probes = probes.clone();
        tokio::spawn(async move {
            let mut header = [0u8; 2];
            if recv.read_exact(&mut header).await.is_err() {
                return;
            }
            let port = u16::from_be_bytes(header);
            if port == PROBE_PORT {
                probe_send(conn, send, recv, &probes).await;
                return;
            }
            if !TCP_PORTS.contains(&port) {
                return;
            }
            if let Ok(tcp) = TcpStream::connect((HOST_LOOPBACK, port)).await {
                // The session sees this socket's port and so knows which guest it is.
                let control = if port == CONTROL_PORT {
                    tcp.local_addr().ok().map(|local| local.port())
                } else {
                    None
                };
                if let Some(control) = control {
                    ports.lock().unwrap().control.push(control);
                }
                tokio::select! {
                    _ = pipe(tcp, send, recv) => {}
                    _ = conn.closed() => {}
                }
                if let Some(control) = control {
                    ports.lock().unwrap().control.retain(|&port| port != control);
                }
            }
        });
    }
}

/// Guest side: the same ports mirrored on 127.0.0.2.
async fn serve_guest(
    conn: Connection,
    listeners: Vec<(u16, TcpListener)>,
    sockets: Vec<(u16, UdpSocket)>,
    probe: Arc<Mutex<ProbeStats>>,
    pinger: Arc<Pinger>,
) {
    let mut tasks = tokio::task::JoinSet::new();
    let sender = DatagramSender::new(conn.clone());
    let sending = sender.clone();
    tasks.spawn(async move { sending.run().await });
    tasks.spawn(ping_loop(conn.clone(), pinger.clone()));
    for (port, listener) in listeners {
        let conn = conn.clone();
        tasks.spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let conn = conn.clone();
                tokio::spawn(async move {
                    let Ok((mut send, recv)) = conn.open_bi().await else { return };
                    if send.write_all(&port.to_be_bytes()).await.is_ok() {
                        tokio::select! {
                            _ = pipe(tcp, send, recv) => {}
                            _ = conn.closed() => {}
                        }
                    }
                });
            }
        });
    }
    let mut routes = HashMap::new();
    for (port, socket) in sockets {
        let socket = Arc::new(socket);
        let client = Arc::new(AtomicU64::new(0));
        routes.insert(port, (socket.clone(), client.clone()));
        let sender = sender.clone();
        let conn = conn.clone();
        tasks.spawn(async move {
            let mut buffer = [0; LOCAL_PACKET];
            let mut pool = PacketPool::new(false);
            loop {
                match socket.recv_from(&mut buffer).await {
                    Ok((count, from)) => {
                        let packed = pack_addr(from);
                        if client.load(Ordering::Relaxed) != packed {
                            client.store(packed, Ordering::Relaxed);
                        }
                        // Guest-to-host packets on the video port are keepalives.
                        sender.enqueue(&mut pool, port, &buffer[..count], true);
                    }
                    Err(error) if transient_udp(&error) => {}
                    Err(error) if oversized(&error) => record_drop(),
                    Err(_) => {
                        conn.close(VarInt::from_u32(4), b"udp-closed");
                        break;
                    }
                }
            }
        });
    }
    let mut video_batch = 0;
    while let Ok(datagram) = conn.read_datagram().await {
        if datagram.len() < 2 {
            continue;
        }
        let port = u16::from_be_bytes([datagram[0], datagram[1]]);
        if ping_datagram(&conn, &pinger, port, &datagram[2..]) {
            continue;
        }
        if port == PROBE_PORT {
            let now = Instant::now();
            let mut stats = probe.lock().unwrap();
            stats.bytes += datagram.len() as u64;
            stats.first.get_or_insert(now);
            stats.last = Some(now);
            continue;
        }
        if let Some((socket, client)) = routes.get(&port)
            && let Some(target) = unpack_addr(client.load(Ordering::Relaxed))
        {
            let payload = &datagram[2..];
            // Never block the shared QUIC receive loop on a full Moonlight
            // video loopback buffer: dropping overflow video keeps audio,
            // gamepad input and RTT echoes responsive.
            let result = if port == VIDEO_PORT {
                video_batch += 1;
                if video_batch == 64 {
                    video_batch = 0;
                    tokio::task::consume_budget().await;
                }
                socket.try_send_to(payload, target)
            } else {
                match socket.try_send_to(payload, target) {
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        socket.send_to(payload, target).await
                    }
                    result => result,
                }
            };
            match result {
                Ok(_) => {
                    #[cfg(test)]
                    if port == VIDEO_PORT {
                        LOCAL_VIDEO_SENT.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Err(error) if !reset(&error) => record_drop(),
                Err(_) => {}
            }
        }
    }
}

/* ------------------------------------------------------------- addresses */

fn local_addresses() -> Vec<Ipv4Addr> {
    let mut list: Vec<Ipv4Addr> = local_ip_address::list_afinet_netifas()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, ip)| match ip {
            IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() => Some(ip),
            _ => None,
        })
        .collect();
    // Private LANs first: they are the most likely shortcut.
    list.sort_by_key(|ip| !ip.is_private());
    list.dedup();
    list
}

/// Adapter names that belong to VPNs, proxies, tunnels and virtual machines.
/// Traffic sent to their addresses detours through user-space software (or
/// never leaves the PC), so they must never be offered as a path to a friend.
fn virtual_adapter(name: &str) -> bool {
    const MARKERS: [&str; 39] = [
        "virtual", "vpn", "tap-", "tap ", "wintun", "wireguard", "hyper-v", "vethernet", "vmware",
        "virtualbox", "tunnel", "xray", "v2ray", "sing-box", "singbox", "clash", "hiddify", "amnezia",
        "outline", "zerotier", "radmin", "hamachi", "tailscale", "npcap", "warp", "cloudflare",
        "nordlynx", "proton", "mullvad", "adguard", "kaspersky", "nekobox", "nekoray", "mihomo",
        "flclash", "windscribe", "surfshark", "expressvpn", "v2rayn",
    ];
    let name = name.to_lowercase();
    MARKERS.iter().any(|marker| name.contains(marker))
        || name
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| word.strip_prefix("tun").is_some_and(|rest| rest.chars().all(|c| c.is_ascii_digit())))
}

fn wide_string(text: *const u16) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut length = 0;
    // SAFETY: Windows hands out NUL-terminated adapter strings.
    unsafe {
        while *text.add(length) != 0 {
            length += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
    }
}

/// Inspects active IPv4 adapters via Win32 `GetAdaptersAddresses`.
/// Returns `(physical_interfaces: Vec<(if_index, ipv4)>, vpn_detected: bool)`.
fn inspect_adapters() -> (Vec<(u32, Ipv4Addr)>, bool) {
    use windows_sys::Win32::{
        Foundation::ERROR_BUFFER_OVERFLOW,
        NetworkManagement::{
            IpHelper::{
                GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
                GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
            },
            Ndis::IfOperStatusUp,
        },
        Networking::WinSock::{AF_INET, SOCKADDR_IN},
    };
    const ETHERNET: u32 = 6;
    const PROP_VIRTUAL: u32 = 53;
    const WIFI: u32 = 71;
    const TUNNEL: u32 = 131;
    let flags = GAA_FLAG_INCLUDE_GATEWAYS | GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 32 * 1024;
    let mut buffer: Vec<u64> = Vec::new();
    let mut ok = false;
    for _ in 0..3 {
        buffer.resize(size as usize / 8 + 1, 0);
        let status = unsafe {
            GetAdaptersAddresses(AF_INET as u32, flags, std::ptr::null(), buffer.as_mut_ptr().cast(), &mut size)
        };
        match status {
            0 => {
                ok = true;
                break;
            }
            ERROR_BUFFER_OVERFLOW => continue,
            _ => return (Vec::new(), false),
        }
    }
    if !ok || size == 0 {
        return (Vec::new(), false);
    }
    let mut physical = Vec::new();
    let mut vpn_detected = false;
    let mut adapter = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    // SAFETY: the buffer holds the linked list GetAdaptersAddresses wrote.
    unsafe {
        while !adapter.is_null() {
            let info = &*adapter;
            if info.OperStatus == IfOperStatusUp {
                let names = format!("{} {}", wide_string(info.FriendlyName), wide_string(info.Description));
                let is_virt = virtual_adapter(&names) || info.IfType == TUNNEL || info.IfType == PROP_VIRTUAL;
                if is_virt {
                    // Any active virtual/TUN adapter with an IPv4 address or gateway means a VPN is running.
                    if !info.FirstUnicastAddress.is_null() {
                        vpn_detected = true;
                    }
                } else if (info.IfType == ETHERNET || info.IfType == WIFI)
                    && !info.FirstGatewayAddress.is_null()
                {
                    let if_index = info.Anonymous1.Anonymous.IfIndex;
                    let mut unicast = info.FirstUnicastAddress;
                    while !unicast.is_null() {
                        let socket = (*unicast).Address.lpSockaddr;
                        if !socket.is_null() && (*socket).sa_family == AF_INET {
                            let v4 = &*socket.cast::<SOCKADDR_IN>();
                            let ip = Ipv4Addr::from(u32::from_be(v4.sin_addr.S_un.S_addr));
                            if !ip.is_link_local()
                                && !ip.is_loopback()
                                && !physical.iter().any(|&(_, existing)| existing == ip)
                            {
                                physical.push((if_index, ip));
                            }
                        }
                        unicast = (*unicast).Next;
                    }
                }
            }
            adapter = info.Next;
        }
    }
    (physical, vpn_detected)
}

/// Pins a Windows IPv4 UDP socket to a specific physical network interface via
/// `IP_UNICAST_IF`, bypassing VPN default routes (`0.0.0.0/0`) without needing admin rights.
fn pin_udp_to_interface(socket: &StdUdpSocket, if_index: u32) -> bool {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{IP_UNICAST_IF, IPPROTO_IP, setsockopt};
    // MSDN: IP_UNICAST_IF for IPv4 expects the interface index in network byte order (big-endian).
    let index_be = if_index.to_be();
    let rc = unsafe {
        setsockopt(
            socket.as_raw_socket() as usize,
            IPPROTO_IP,
            IP_UNICAST_IF,
            (&index_be as *const u32).cast(),
            std::mem::size_of::<u32>() as i32,
        )
    };
    rc == 0
}

static VERIFIED_DIRECT_IP: Mutex<Option<Ipv4Addr>> = Mutex::new(None);

/// Returns a verified physical LAN IPv4 when a VPN is active and direct bypass is reachable.
pub(crate) fn direct_bypass_ip() -> Option<Ipv4Addr> {
    *VERIFIED_DIRECT_IP.lock().unwrap_or_else(|e| e.into_inner())
}

/// Binds a UDP socket that automatically bypasses active VPN tunnels via `IP_UNICAST_IF`
/// on the real Ethernet/Wi-Fi adapter whenever direct internet is reachable, and falls back
/// transparently to `0.0.0.0` if no VPN is active or a strict WFP kill-switch blocks bypass.
pub(crate) fn bind_direct_udp(preferred_port: u16) -> Result<StdUdpSocket> {
    let (physical, vpn_up) = inspect_adapters();
    if vpn_up && !physical.is_empty() {
        let probe_servers: Vec<SocketAddr> = infra::STUN.map(SocketAddr::V4).into();
        for (if_index, phys_ip) in physical {
            let bound = StdUdpSocket::bind((phys_ip, preferred_port))
                .or_else(|_| StdUdpSocket::bind((phys_ip, 0)));
            let Ok(sock) = bound else { continue };
            if if_index != 0 && !pin_udp_to_interface(&sock, if_index) {
                continue;
            }
            if !stun_batch(&sock, &probe_servers, Duration::from_millis(550)).is_empty() {
                let _ = sock.set_read_timeout(None);
                *VERIFIED_DIRECT_IP.lock().unwrap_or_else(|e| e.into_inner()) = Some(phys_ip);
                return Ok(sock);
            }
        }
    }
    *VERIFIED_DIRECT_IP.lock().unwrap_or_else(|e| e.into_inner()) = None;
    StdUdpSocket::bind((Ipv4Addr::UNSPECIFIED, preferred_port))
        .or_else(|_| StdUdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)))
        .context("Не удалось открыть UDP-сокет.")
}

/// IPv4 addresses of real, connected network cards (Ethernet or Wi-Fi with a
/// default gateway). These are the only local paths worth offering.
fn lan_addresses() -> Vec<Ipv4Addr> {
    inspect_adapters().0.into_iter().map(|(_, ip)| ip).collect()
}

/// The remote end is this very computer (loopback or one of our own addresses).
fn is_self(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback() || local_addresses().contains(&ip),
        IpAddr::V6(ip) => ip.is_loopback(),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum PeerNetwork {
    ThisPc,
    Lan,
    Internet,
}

impl PeerNetwork {
    pub fn from_address(addr: SocketAddr) -> Self {
        match addr.ip() {
            IpAddr::V4(ip) if ip == crate::relay::HOST_BRIDGE => Self::Internet,
            ip if is_self(ip) => Self::ThisPc,
            IpAddr::V4(ip) if ip.is_private() || ip.is_link_local() => Self::Lan,
            _ => Self::Internet,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ThisPc => "Этот ПК",
            Self::Lan => "Локальная сеть",
            Self::Internet => "Интернет",
        }
    }
}

/// Human-readable description of the path a connection took.
pub fn describe(kind: PathKind, addr: SocketAddr) -> &'static str {
    match (kind, addr.ip()) {
        (PathKind::Relay, _) => "Интернет · ретрансляция",
        (_, ip) if is_self(ip) => "Этот ПК",
        (PathKind::Local, IpAddr::V4(ip)) if ip.is_private() => "Локальная сеть",
        (PathKind::Local, _) => "Прямое",
        (PathKind::Forwarded, _) => "Интернет · UPnP",
        (PathKind::Public, _) => "Интернет",
    }
}

/* ------------------------------------------------------------------ host */

type MappingReceiver = mpsc::Receiver<Option<(SocketAddrV4, PortMapping)>>;

pub struct HostTunnel {
    runtime: Option<Runtime>,
    endpoint: Endpoint,
    token: [u8; 16],
    pub candidates: Vec<Candidate>,
    pub reflexive: Reflexive,
    forwarded: AtomicBool,
    mapping: Mutex<Option<PortMapping>>,
    mapping_rx: Mutex<Option<MappingReceiver>>,
    links: Arc<Mutex<Vec<Link>>>,
    probes: Arc<ProbeGate>,
    alive: Arc<AtomicBool>,
    keepalive: Option<thread::JoinHandle<()>>,
    _signal: Option<Subscription>,
}

impl HostTunnel {
    pub fn open(identity: &Identity, token: [u8; 16]) -> Result<Self> {
        let socket = bind_direct_udp(TUNNEL_PORT)
            .context("Сетевой порт занят.")?;
        let port = socket.local_addr()?.port();

        // Ask the router for a forward concurrently with STUN discovery, but
        // never block lobby creation on it: if the router is slow or silent the
        // code is still generated instantly from the STUN and LAN candidates.
        let (mapping_tx, mapping_rx) = mpsc::channel::<Option<(SocketAddrV4, PortMapping)>>();
        thread::spawn(move || {
            let _ = mapping_tx.send(forward_port(port));
        });
        let reflexive = discover(&socket);
        // Give UPnP/NAT-PMP a moment that overlaps the STUN wait, then move on.
        let mapping = mapping_rx.recv_timeout(Duration::from_millis(1200)).ok().flatten();

        let mut candidates = Vec::new();
        if let Some((addr, _)) = &mapping {
            candidates.push(Candidate { kind: PathKind::Forwarded, addr: *addr });
        }
        if let Some(addr) = reflexive.addr
            && !candidates.iter().any(|c| c.addr == addr)
        {
            candidates.push(Candidate { kind: PathKind::Public, addr });
        }
        for ip in lan_addresses().into_iter().take(8) {
            candidates.push(Candidate { kind: PathKind::Local, addr: SocketAddrV4::new(ip, port) });
        }
        candidates.push(Candidate {
            kind: PathKind::Local,
            addr: SocketAddrV4::new(HOST_LOOPBACK, port),
        });

        let punch_socket = socket.try_clone()?;
        socket.set_read_timeout(None)?;
        socket.set_nonblocking(true)?;
        enlarge(socket2::SockRef::from(&socket));
        let runtime = runtime()?;
        let endpoint = {
            let _guard = runtime.enter();
            Endpoint::new(
                endpoint_config(),
                Some(server_config(identity)?),
                socket,
                Arc::new(TokioRuntime),
            )?
        };

        let links = Arc::new(Mutex::new(Vec::<Link>::new()));
        let probes = Arc::new(ProbeGate::default());
        runtime.spawn(accept(endpoint.clone(), token, links.clone(), probes.clone()));
        let url = crate::infra::relay_url();
        if !url.is_empty() {
            runtime.spawn(crate::relay::host(url, token, port));
        }
        #[cfg(test)]
        if let Ok(url) = std::env::var("DUOLINK_TEST_SESSION_RELAY") {
            runtime.spawn(crate::relay::host(url, token, port));
        }

        let alive = Arc::new(AtomicBool::new(true));
        // Keep our NAT mapping (and so the reflexive candidate) open while we wait.
        let keepalive = if let Some(server) = reflexive.server {
            let socket = punch_socket.try_clone()?;
            let alive = alive.clone();
            Some(thread::spawn(move || {
                while alive.load(Ordering::Relaxed) {
                    thread::park_timeout(Duration::from_secs(15));
                    if !alive.load(Ordering::Relaxed) {
                        return;
                    }
                    let _ = socket.send_to(&stun_request(&[7; 12]), server);
                }
            }))
        } else {
            None
        };
        let signal = if reflexive.addr.is_some() {
            HostNetwork { mapping: reflexive.mapping, forwarded: mapping.is_some() }.publish(token);
            let active = alive.clone();
            let punch_workers = Arc::new(AtomicUsize::new(0));
            Some(Subscription::start(topic(&token, false), 0, move |event| {
                if let Some(guest) = unseal(&token, &event.message)
                    && punch_workers.load(Ordering::Relaxed) < 8
                    && let Ok(socket) = punch_socket.try_clone()
                {
                    let workers = punch_workers.clone();
                    let active = active.clone();
                    workers.fetch_add(1, Ordering::Relaxed);
                    thread::spawn(move || {
                        let until = Instant::now() + Duration::from_secs(12);
                        while active.load(Ordering::Relaxed) && Instant::now() < until {
                            for target in &guest {
                                let _ = socket.send_to(&[0], target);
                            }
                            thread::sleep(Duration::from_millis(80));
                        }
                        workers.fetch_sub(1, Ordering::Relaxed);
                    });
                }
            }))
        } else {
            None
        };

        let forwarded = mapping.is_some();
        Ok(Self {
            runtime: Some(runtime),
            endpoint,
            token,
            candidates,
            reflexive,
            forwarded: AtomicBool::new(forwarded),
            mapping: Mutex::new(mapping.map(|(_, mapping)| mapping)),
            mapping_rx: Mutex::new(Some(mapping_rx)),
            links,
            probes,
            alive,
            keepalive,
            _signal: signal,
        })
    }

    /// Whether the router currently forwards the tunnel port (UPnP or NAT-PMP).
    pub fn forwarded(&self) -> bool {
        self.forwarded.load(Ordering::Relaxed)
    }

    /// Picks up a port mapping that finished after the invite was already shown.
    /// Returns true when the router just became reachable through a forwarded port.
    pub fn refresh(&mut self) -> bool {
        let mut slot = self.mapping_rx.lock().unwrap();
        let received = match slot.as_ref().map(|rx| rx.try_recv()) {
            Some(Ok(value)) => {
                *slot = None;
                value
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                *slot = None;
                None
            }
            _ => None,
        };
        drop(slot);
        let Some((addr, mapping)) = received else {
            return false;
        };
        *self.mapping.lock().unwrap() = Some(mapping);
        self.forwarded.store(true, Ordering::Relaxed);
        if self.reflexive.addr.is_some() {
            HostNetwork { mapping: self.reflexive.mapping, forwarded: true }.publish(self.token);
        }
        // The code is already in the guest's hands, but keeping the candidate
        // here lets any later reconnect in the same session try the forwarded port.
        if !self.candidates.iter().any(|c| c.addr == addr) {
            self.candidates.push(Candidate { kind: PathKind::Forwarded, addr });
        }
        true
    }

    /// Keep test traffic off the uplink once the lobby starts streaming.
    pub fn stop_probes(&self) {
        self.probes.streaming.store(true, Ordering::Release);
    }

    pub fn resume_probes(&self) {
        self.probes.streaming.store(false, Ordering::Release);
    }

    pub fn manage_guest(&self, control_port: u16) {
        for link in self.links.lock().unwrap().iter() {
            let mut ports = link.ports.lock().unwrap();
            if ports.control.contains(&control_port) {
                ports.managed = true;
            }
        }
    }

    pub fn retain_guests(&self, live_ports: &[u16]) {
        for link in self.links.lock().unwrap().iter() {
            let mut ports = link.ports.lock().unwrap();
            if ports.managed && !ports.closing && !ports.control.iter().any(|port| live_ports.contains(port)) {
                ports.closing = true;
                let conn = link.conn.clone();
                // Give the final control reply enough time to reach the guest
                // even across high-RTT links or during initial bandwidth probing.
                let close = async move {
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    conn.close(VarInt::from_u32(0), b"removed");
                };
                if let Some(runtime) = &self.runtime { runtime.spawn(close); }
                else { tokio::spawn(close); }
            }
        }
    }

    /// The guest whose control connection reached the session from `control_port`,
    /// while its tunnel is up.
    pub fn link(&self, control_port: u16) -> Option<GuestLink> {
        let links = self.links.lock().unwrap();
        links.iter().filter(|link| link.conn.close_reason().is_none()).find_map(|link| {
            let ports = link.ports.lock().unwrap();
            ports.control.contains(&control_port).then(|| GuestLink {
                address: link.conn.remote_address(),
                rtt: link.pinger.rtt().unwrap_or_else(|| link.conn.rtt()),
                audio: ports.audio,
            })
        })
    }

    pub fn upload(&self, control_port: u16) -> Option<UploadSample> {
        self.links.lock().unwrap().iter().find_map(|link| {
            let matches = link.ports.lock().unwrap().control.contains(&control_port);
            (matches && link.conn.close_reason().is_none())
                .then(|| UploadSample::read(&link.conn, &link.pinger))
        })
    }

    fn anyone(&self) -> bool {
        self.links.lock().unwrap().iter().any(|l| l.conn.close_reason().is_none())
    }
}

#[derive(Clone, Copy)]
pub struct GuestLink {
    pub address: SocketAddr,
    pub rtt: Duration,
    pub audio: Option<SocketAddr>,
}

#[derive(Default)]
struct LinkPorts {
    control: Vec<u16>,
    audio: Option<SocketAddr>,
    managed: bool,
    closing: bool,
}

struct Link {
    conn: Connection,
    pinger: Arc<Pinger>,
    ports: Arc<Mutex<LinkPorts>>,
}

impl Drop for HostTunnel {
    fn drop(&mut self) {
        // Let the last control message (e.g. «rejected») reach the guest first.
        if self.anyone() {
            thread::sleep(Duration::from_millis(300));
        }
        let _guard = self.runtime.as_ref().map(Runtime::enter);
        self.alive.store(false, Ordering::Relaxed);
        if let Some(keepalive) = self.keepalive.take() {
            keepalive.thread().unpark();
        }
        self.endpoint.close(VarInt::from_u32(0), b"closed");
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(Duration::from_millis(300));
        }
    }
}

async fn accept(endpoint: Endpoint, token: [u8; 16], links: Arc<Mutex<Vec<Link>>>, probes: Arc<ProbeGate>) {
    // Bound concurrent unauthenticated handshakes to prevent task/memory floods.
    let pending = Arc::new(tokio::sync::Semaphore::new(16));
    while let Some(incoming) = endpoint.accept().await {
        let Ok(permit) = pending.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let links = links.clone();
        let probes = probes.clone();
        tokio::spawn(async move {
            let Ok(conn) = incoming.await else { return };
            let handshake = tokio::time::timeout(Duration::from_secs(5), async {
                let (send, mut recv) = conn.accept_bi().await.ok()?;
                let mut presented = [0u8; 16];
                recv.read_exact(&mut presented).await.ok()?;
                Some((send, presented))
            })
            .await;
            drop(permit);
            let Ok(Some((mut send, presented))) = handshake else {
                conn.close(VarInt::from_u32(2), b"timeout");
                return;
            };
            if !bool::from(presented.ct_eq(&token)) {
                conn.close(VarInt::from_u32(3), b"denied");
                return;
            }
            let pinger = Pinger::new();
            let ports = Arc::new(Mutex::new(LinkPorts::default()));
            let id = conn.stable_id();
            links.lock().unwrap().push(Link { conn: conn.clone(), pinger: pinger.clone(), ports: ports.clone() });
            let _ = send.write_all(&[1]).await;
            let _ = send.finish();
            serve_host(conn, pinger, ports, probes).await;
            links.lock().unwrap().retain(|link| link.conn.stable_id() != id);
        });
    }
}

/* ----------------------------------------------------------------- guest */

struct MeasuredRoute {
    kind: PathKind,
    conn: Connection,
    echo_count: usize,
    rtt: Duration,
}

impl MeasuredRoute {
    fn rank(&self) -> (u8, Duration) {
        let quality = match self.echo_count {
            0 => 2,
            1 => 1,
            _ => 0,
        };
        (quality, self.rtt)
    }
}

/// Time the same datagrams that carry the live ping, before any stream traffic.
async fn measure_route(conn: &Connection) -> (usize, Duration) {
    let wait = (conn.rtt() * 2).clamp(Duration::from_millis(60), Duration::from_millis(500));
    let mut rtts = [Duration::ZERO; ROUTE_PINGS];
    let mut count = 0;
    for sequence in 0..ROUTE_PINGS as u8 {
        let payload = [sequence; 8];
        let expected = tag(PONG_PORT, &payload);
        let sent = Instant::now();
        if conn.send_datagram(tag(PING_PORT, &payload)).is_err() {
            break;
        }
        let echoed = tokio::time::timeout(wait, async {
            while let Ok(datagram) = conn.read_datagram().await {
                if datagram == expected {
                    return true;
                }
                if let Some(ping) = datagram.strip_prefix(&PING_PORT.to_be_bytes()) {
                    let _ = conn.send_datagram(tag(PONG_PORT, ping));
                }
            }
            false
        }).await;
        match echoed {
            Ok(true) => {
                rtts[count] = sent.elapsed();
                count += 1;
            }
            Ok(false) => break,
            Err(_) => {}
        }
    }
    let rtts = &mut rtts[..count];
    rtts.sort_unstable();
    (count, rtts.get(count / 2).copied().unwrap_or_else(|| conn.rtt()))
}

enum RouteAttempt {
    Measured(MeasuredRoute),
    Refused,
    Unavailable,
}

#[derive(Debug)]
struct InviteRefused;

impl std::fmt::Display for InviteRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Хост отклонил код: он устарел или уже использован.")
    }
}

impl std::error::Error for InviteRefused {}

async fn choose_route(
    endpoint: &Endpoint,
    config: ClientConfig,
    token: [u8; 16],
    candidates: &[Candidate],
    timeout: Duration,
    failure: impl FnOnce() -> String,
    check: impl Fn() -> Result<()>,
) -> Result<MeasuredRoute> {
    check()?;
    let mut attempts = tokio::task::JoinSet::new();
    for &Candidate { kind, addr } in candidates {
        let Ok(connecting) = endpoint.connect_with(config.clone(), addr.into(), "duolink") else {
            continue;
        };
        attempts.spawn(async move {
            let Ok(Ok(conn)) = tokio::time::timeout(timeout, connecting).await else {
                return RouteAttempt::Unavailable;
            };
            match authenticate(&conn, token).await {
                Ok(()) => {
                    let (echo_count, rtt) = measure_route(&conn).await;
                    RouteAttempt::Measured(MeasuredRoute { kind, conn, echo_count, rtt })
                }
                Err(AuthError::Refused) => RouteAttempt::Refused,
                Err(AuthError::Unavailable) => RouteAttempt::Unavailable,
            }
        });
    }

    let deadline = tokio::time::Instant::now() + timeout + Duration::from_secs(1);
    let mut compare_by = deadline;
    let mut poll = tokio::time::interval(Duration::from_millis(100));
    let mut routes = Vec::<MeasuredRoute>::new();
    while !attempts.is_empty() {
        tokio::select! {
            _ = poll.tick() => check()?,
            _ = tokio::time::sleep_until(compare_by) => {
                if compare_by == deadline || routes.iter().any(|route| route.conn.close_reason().is_none()) {
                    break;
                }
                compare_by = deadline;
                routes.clear();
            }
            next = attempts.join_next() => match next {
                Some(Ok(RouteAttempt::Measured(route))) if route.conn.close_reason().is_none() => {
                    let fast_lan = route.kind == PathKind::Local
                        && route.echo_count == ROUTE_PINGS
                        && route.rtt < Duration::from_millis(5);
                    if routes.is_empty() {
                        compare_by = deadline.min(tokio::time::Instant::now() + ROUTE_WINDOW);
                    }
                    routes.push(route);
                    if fast_lan {
                        break;
                    }
                }
                Some(Ok(RouteAttempt::Refused)) => return Err(InviteRefused.into()),
                _ => {}
            }
        }
    }
    // Dropping the other connections and pending attempts closes them.
    routes.into_iter()
        .filter(|route| route.conn.close_reason().is_none())
        .min_by_key(MeasuredRoute::rank)
        .ok_or_else(|| anyhow::anyhow!(failure()))
}

async fn connect_relay(
    endpoint: &Endpoint,
    config: ClientConfig,
    token: [u8; 16],
    port: u16,
    url: &str,
    check: impl Fn() -> Result<()>,
) -> Result<MeasuredRoute> {
    let bridge = crate::relay::guest(url, token, port);
    tokio::pin!(bridge);
    let mut poll = tokio::time::interval(Duration::from_millis(100));
    let (addr, bridge) = loop {
        tokio::select! {
            result = &mut bridge => match result {
                Err(error) if error.is::<crate::relay::RelayFull>() => return Err(error),
                result => break result.context("Резервное подключение недоступно.")?,
            },
            _ = poll.tick() => check()?,
        }
    };
    let route = choose_route(
        endpoint, config, token, &[Candidate { kind: PathKind::Relay, addr }], CONNECT_TIMEOUT,
        || "Не удалось подключиться через ретрансляцию.".to_owned(), check,
    ).await;
    if route.is_err() {
        bridge.abort();
    }
    route
}

pub struct GuestTunnel {
    runtime: Option<Runtime>,
    endpoint: Endpoint,
    conn: Connection,
    probe: Arc<Mutex<ProbeStats>>,
    pinger: Arc<Pinger>,
    idle_rtt: Duration,
    pub mapping: Mapping,
    pub kind: PathKind,
    pub same_machine: bool,
    /// Where this guest mirrors the host's ports.
    pub loopback: Ipv4Addr,
}

impl GuestTunnel {
    pub fn connect(
        token: [u8; 16],
        fingerprint: [u8; 32],
        candidates: &[Candidate],
        show_hint: impl Fn(&'static str),
        check: impl Fn() -> Result<()>,
    ) -> Result<Self> {
        let url = crate::infra::relay_url();
        #[cfg(test)]
        let url = std::env::var("DUOLINK_TEST_SESSION_RELAY").unwrap_or(url);
        Self::connect_at(token, fingerprint, candidates, show_hint, check, &url)
    }

    fn connect_at(
        token: [u8; 16],
        fingerprint: [u8; 32],
        candidates: &[Candidate],
        show_hint: impl Fn(&'static str),
        check: impl Fn() -> Result<()>,
        relay_url: &str,
    ) -> Result<Self> {
        ensure!(!candidates.is_empty(), "В коде приглашения нет адресов хоста.");
        let socket = bind_direct_udp(0)?;
        let port = socket.local_addr()?.port();
        let internet = candidates.iter().any(|candidate| candidate.kind != PathKind::Local);
        let (diagnosed, diagnosis) = mpsc::channel();
        if internet {
            thread::spawn(move || {
                let _ = diagnosed.send(HostNetwork::read(token));
            });
        }
        let reflexive = if internet { discover(&socket) } else { Reflexive::default() };
        let punching = Arc::new(AtomicBool::new(true));
        if internet {
            let mut mine: Vec<SocketAddrV4> = reflexive.addr.into_iter().collect();
            mine.extend(lan_addresses().into_iter().take(8).map(|ip| SocketAddrV4::new(ip, port)));
            publish(topic(&token, false), seal(&token, &mine));
            punch(&socket, candidates.iter().map(|c| c.addr).collect(), CONNECT_TIMEOUT, punching.clone());
        }

        socket.set_read_timeout(None)?;
        socket.set_nonblocking(true)?;
        enlarge(socket2::SockRef::from(&socket));
        // Держим отдельный дескриптор сокета, чтобы при недоступности ретранслятора
        // сделать агрессивный P2P-дозвон с того же порта, который публикуется в коде.
        let punch_socket = socket.try_clone()?;
        let runtime = runtime()?;
        let endpoint = {
            let _guard = runtime.enter();
            Endpoint::new(endpoint_config(), None, socket, Arc::new(TokioRuntime))?
        };
        let config = client_config(fingerprint)?;
        let host_network = Cell::new(None);
        let check = || {
            check()?;
            if let Ok(Some(host)) = diagnosis.try_recv() {
                host_network.set(Some(host));
                if let Some(hint) = connecting_hint(reflexive.mapping, host) {
                    show_hint(hint);
                }
            }
            Ok(())
        };
        let route = runtime.block_on(choose_route(
            &endpoint, config.clone(), token, candidates, CONNECT_TIMEOUT,
            || failure_hint(reflexive.mapping, host_network.get()), &check,
        ));
        punching.store(false, Ordering::Relaxed);
        let MeasuredRoute { kind, conn, rtt: idle_rtt, .. } = match route {
            Ok(route) => route,
            Err(error) if error.is::<InviteRefused>() => return Err(error),
            Err(direct_error) => {
                check()?;
                if relay_url.is_empty() {
                    // No relay configured: return the actionable NAT diagnosis
                    // immediately instead of hanging another 20 s.
                    return Err(direct_error);
                }
                show_hint("Напрямую подключиться не удалось. Пробуем через сервер…");
                match runtime.block_on(connect_relay(&endpoint, config.clone(), token, port, relay_url, &check)) {
                    Ok(route) => route,
                    Err(error) if error.is::<crate::relay::RelayFull>() => return Err(error),
                    Err(_) => {
                        // Relay unreachable: re-publish guest candidates and try
                        // one short bounded direct punch before failing.
                        check()?;
                        show_hint("Сервер ретрансляции недоступен. Пробуем пробиться напрямую…");
                        if internet {
                            let mut mine: Vec<SocketAddrV4> = reflexive.addr.into_iter().collect();
                            mine.extend(lan_addresses().into_iter().take(8).map(|ip| SocketAddrV4::new(ip, port)));
                            publish(topic(&token, false), seal(&token, &mine));
                        }
                        let punching = Arc::new(AtomicBool::new(true));
                        punch(&punch_socket, candidates.iter().map(|c| c.addr).collect(), LAST_RESORT, punching.clone());
                        let route = runtime.block_on(choose_route(
                            &endpoint, config, token, candidates, LAST_RESORT,
                            || failure_hint(reflexive.mapping, host_network.get()), &check,
                        ));
                        punching.store(false, Ordering::Relaxed);
                        route.map_err(|_| anyhow::anyhow!(
                            "Прямое подключение не прошло (закрыт порт 48170 у хоста или строгий NAT), а сервер ретрансляции сейчас недоступен."
                        ))?
                    }
                }
            }
        };
        ensure!(conn.max_datagram_size().is_some_and(|size| size >= crate::media::LEGACY_PACKET_SIZE + crate::media::VIDEO_PACKET_OVERHEAD),
            "Маршрут не пропускает видеопакеты DuoLink.");

        let bind = |loopback: Ipv4Addr| runtime.block_on(async move {
            let mut listeners = Vec::new();
            for port in TCP_PORTS {
                let listener = TcpListener::bind((loopback, port))
                    .await
                    .with_context(|| format!("Порт {port} занят другой программой."))?;
                listeners.push((port, listener));
            }
            let mut sockets = Vec::new();
            for port in UDP_PORTS {
                let socket = UdpSocket::bind((loopback, port))
                    .await
                    .with_context(|| format!("Порт {port} занят другой программой."))?;
                enlarge(socket2::SockRef::from(&socket));
                sockets.push((port, socket));
            }
            anyhow::Ok((listeners, sockets))
        });
        let [a, b, c, d] = GUEST_LOOPBACK.octets();
        let mut bound = bind(GUEST_LOOPBACK);
        let mut loopback = GUEST_LOOPBACK;
        for next in 1..8u8 {
            if bound.is_ok() {
                break;
            }
            loopback = Ipv4Addr::new(a, b, c, d + next);
            bound = bind(loopback);
        }
        let (listeners, sockets) = bound?;
        let probe = Arc::new(Mutex::new(ProbeStats::default()));
        let pinger = Pinger::new();
        runtime.spawn(serve_guest(conn.clone(), listeners, sockets, probe.clone(), pinger.clone()));

        let same_machine = kind != PathKind::Relay && is_self(conn.remote_address().ip());
        Ok(Self {
            runtime: Some(runtime),
            endpoint,
            conn,
            probe,
            pinger,
            idle_rtt,
            mapping: reflexive.mapping,
            kind,
            same_machine,
            loopback,
        })
    }

    /// Asks the host for a short burst and measures what actually arrives.
    pub fn measure(&self, mbps: u32, time: Duration) -> Option<Bandwidth> {
        let runtime = self.runtime.as_ref()?;
        *self.probe.lock().unwrap() = ProbeStats::default();
        let conn = self.conn.clone();
        let mut request = PROBE_PORT.to_be_bytes().to_vec();
        request.extend_from_slice(&mbps.to_be_bytes());
        request.extend_from_slice(&(time.as_millis() as u32).to_be_bytes());
        let offered = runtime.block_on(async move {
            tokio::time::timeout(time + Duration::from_secs(3), async {
                let (mut send, mut recv) = conn.open_bi().await.ok()?;
                send.write_all(&request).await.ok()?;
                let _ = send.finish();
                let mut total = [0u8; 8];
                recv.read_exact(&mut total).await.ok()?;
                Some(u64::from_be_bytes(total))
            })
            .await
            .ok()
            .flatten()
        })?;
        if offered == 0 {
            return None;
        }
        // Stragglers still in flight.
        thread::sleep(Duration::from_millis(150));
        let stats = self.probe.lock().unwrap();
        let span = stats.last?.duration_since(stats.first?);
        if span < Duration::from_millis(100) {
            return None;
        }
        let measured = stats.bytes as f64 * 8.0 / span.as_secs_f64() / 1e6;
        Some(Bandwidth {
            mbps: measured,
            limited: measured < mbps as f64 * 0.85,
            loss: (1.0 - stats.bytes as f64 / offered as f64).clamp(0.0, 1.0),
        })
    }

    pub fn alive(&self) -> bool {
        self.conn.close_reason().is_none()
    }

    pub fn rtt(&self) -> Duration {
        self.pinger.rtt().unwrap_or(self.idle_rtt)
    }

    pub fn idle_rtt(&self) -> Duration {
        self.idle_rtt
    }

    pub fn video_payload(&self) -> usize {
        // The RTP header and the tunnel's port tag share this QUIC datagram.
        self.conn.max_datagram_size().unwrap_or_default().saturating_sub(crate::media::VIDEO_PACKET_OVERHEAD)
    }

    pub fn describe(&self) -> &'static str {
        describe(self.kind, self.conn.remote_address())
    }

    pub fn network(&self) -> PeerNetwork {
        if self.same_machine {
            PeerNetwork::ThisPc
        } else if self.kind == PathKind::Local {
            PeerNetwork::from_address(self.conn.remote_address())
        } else {
            PeerNetwork::Internet
        }
    }
}

impl Drop for GuestTunnel {
    fn drop(&mut self) {
        let _guard = self.runtime.as_ref().map(Runtime::enter);
        self.conn.close(VarInt::from_u32(0), b"bye");
        self.endpoint.close(VarInt::from_u32(0), b"bye");
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(Duration::from_millis(300));
        }
    }
}

#[derive(Debug)]
enum AuthError {
    Refused,
    Unavailable,
}

async fn authenticate(conn: &Connection, token: [u8; 16]) -> Result<(), AuthError> {
    let reply = tokio::time::timeout(Duration::from_secs(5), async {
        let (mut send, mut recv) = conn.open_bi().await.ok()?;
        send.write_all(&token).await.ok()?;
        let _ = send.finish();
        let mut ack = [0u8; 1];
        recv.read_exact(&mut ack).await.ok()?;
        Some(ack[0])
    }).await;
    match reply {
        Ok(Some(1)) => Ok(()),
        _ if matches!(conn.close_reason(), Some(quinn::ConnectionError::ApplicationClosed(close))
            if close.error_code == VarInt::from_u32(3)) => Err(AuthError::Refused),
        _ => Err(AuthError::Unavailable),
    }
}

fn connecting_hint(guest: Mapping, host: HostNetwork) -> Option<&'static str> {
    if host.forwarded || host.mapping != Mapping::ChangesWithDestination {
        return None;
    }
    match guest {
        Mapping::Public => Some("У вас публичный IPv4. Если подключение не удастся, создайте сессию у себя."),
        Mapping::ChangesWithDestination => Some("У обоих меняется внешний порт. Проверяем прямое подключение…"),
        _ => None,
    }
}

fn failure_hint(guest: Mapping, host: Option<HostNetwork>) -> String {
    match (guest, host) {
        (guest, Some(HostNetwork { mapping: Mapping::ChangesWithDestination, forwarded: false })) => {
            match guest {
                Mapping::Public => "У вас публичный IPv4. Создайте сессию у себя и отправьте код другу.",
                Mapping::ChangesWithDestination => "У обоих внешний порт меняется. Прямое соединение не удалось. Включите UPnP на роутере хоста или смените хоста.",
                _ => "Внешний порт хоста меняется. Попробуйте создать сессию у себя или включить UPnP на роутере хоста.",
            }
        }
        (Mapping::ChangesWithDestination, None) =>
            "У вас меняется внешний порт. Попробуйте подключиться к хосту с публичным IPv4 или UPnP.",
        _ => "Хост не отвечает. Проверьте, что сессия ещё открыта.",
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "binds the host control and audio ports on loopback"]
    fn seven_guests_keep_independent_tunnels() {
        use crate::{audio::AUDIO_PORT, protocol::new_token};
        use tokio::io::AsyncReadExt;

        let identity = Identity::generate("DuoLink Test").unwrap();
        let token = new_token();
        runtime().unwrap().block_on(async {
            let localhost = SocketAddr::from((HOST_LOOPBACK, 0));
            let control = TcpListener::bind((HOST_LOOPBACK, CONTROL_PORT)).await.unwrap();
            let audio = UdpSocket::bind((HOST_LOOPBACK, AUDIO_PORT)).await.unwrap();
            let endpoint = Endpoint::server(server_config(&identity).unwrap(), localhost).unwrap();
            let address = endpoint.local_addr().unwrap();
            let client = Endpoint::client(localhost).unwrap();
            let config = client_config(identity.fingerprint()).unwrap();
            let links = Arc::new(Mutex::new(Vec::new()));
            let probes = Arc::new(ProbeGate::default());
            tokio::spawn(accept(endpoint.clone(), token, links.clone(), probes.clone()));
            let host = HostTunnel {
                runtime: None,
                endpoint,
                token,
                candidates: Vec::new(),
                reflexive: Reflexive::default(),
                forwarded: AtomicBool::new(false),
                mapping: Mutex::new(None),
                mapping_rx: Mutex::new(None),
                links,
                probes,
                alive: Arc::new(AtomicBool::new(true)),
                keepalive: None,
                _signal: None,
            };
            let join = async || {
                let guest = client.connect_with(config.clone(), address, "duolink").unwrap().await.unwrap();
                authenticate(&guest, token).await.unwrap();
                let (mut send, recv) = guest.open_bi().await.unwrap();
                send.write_all(&CONTROL_PORT.to_be_bytes()).await.unwrap();
                send.write_all(b"hi").await.unwrap();
                let (mut tcp, from) = control.accept().await.unwrap();
                let mut marker = [0; 2];
                tcp.read_exact(&mut marker).await.unwrap();
                assert_eq!(&marker, b"hi");
                (guest, send, recv, tcp, from.port())
            };
            let receive_audio = async |guest: &Connection| {
                loop {
                    let datagram = guest.read_datagram().await.unwrap();
                    if datagram.starts_with(&AUDIO_PORT.to_be_bytes()) {
                        return datagram.slice(2..);
                    }
                }
            };
            let probe = async |guest: &Connection, time_ms: u32| {
                let (mut send, recv) = guest.open_bi().await.unwrap();
                let mut request = PROBE_PORT.to_be_bytes().to_vec();
                request.extend_from_slice(&20u32.to_be_bytes());
                request.extend_from_slice(&time_ms.to_be_bytes());
                send.write_all(&request).await.unwrap();
                send.finish().unwrap();
                recv
            };
            let offered = async |mut recv: quinn::RecvStream| {
                let mut total = [0; 8];
                recv.read_exact(&mut total).await.unwrap();
                u64::from_be_bytes(total)
            };

            tokio::time::timeout(Duration::from_secs(5), async {
                let (first, _first_send, _first_recv, mut first_tcp, first_port) = join().await;
                let (second, _second_send, _second_recv, _second_tcp, second_port) = join().await;
                let mut others = Vec::new();
                for _ in 0..5 {
                    others.push(join().await);
                }
                let first_route = host.link(first_port).unwrap().audio.unwrap();
                let second_route = host.link(second_port).unwrap().audio.unwrap();
                assert_ne!(first_route, second_route);

                audio.send_to(b"first", first_route).await.unwrap();
                audio.send_to(b"second", second_route).await.unwrap();
                assert_eq!(&receive_audio(&first).await[..], b"first");
                assert_eq!(&receive_audio(&second).await[..], b"second");

                assert!(offered(probe(&others[0].0, 120).await).await > 0);
                let ongoing = probe(&first, 1500).await;
                loop {
                    let datagram = first.read_datagram().await.unwrap();
                    if datagram.starts_with(&PROBE_PORT.to_be_bytes()) {
                        break;
                    }
                }
                assert_eq!(offered(probe(&second, 700).await).await, 0);
                host.stop_probes();
                assert_eq!(offered(ongoing).await, 0);
                assert_eq!(offered(probe(&second, 700).await).await, 0);

                let mut round_trips = Vec::new();
                for index in 0..200u64 {
                    let started = Instant::now();
                    second.send_datagram(tag(PING_PORT, &index.to_be_bytes())).unwrap();
                    loop {
                        let reply = second.read_datagram().await.unwrap();
                        if reply == tag(PONG_PORT, &index.to_be_bytes()) {
                            break;
                        }
                    }
                    round_trips.push(started.elapsed());
                }
                let (median, p99, _) = percentiles(round_trips);
                eprintln!("local QUIC RTT with seven guests: median {median:.0} µs, p99 {p99:.0} µs");

                host.manage_guest(first_port);
                host.manage_guest(second_port);
                host.retain_guests(&[second_port]);
                assert_eq!(first_tcp.read(&mut [0; 1]).await.unwrap(), 0);
                assert!(host.link(first_port).is_none());
                assert_eq!(host.link(second_port).unwrap().audio, Some(second_route));
                audio.send_to(b"still here", second_route).await.unwrap();
                assert_eq!(&receive_audio(&second).await[..], b"still here");
                let (replacement, _, _, _, replacement_port) = join().await;
                assert!(host.link(replacement_port).is_some());
                replacement.close(VarInt::from_u32(0), b"bye");
                host.resume_probes();
                assert!(offered(probe(&second, 120).await).await > 0);
                second.close(VarInt::from_u32(0), b"bye");
            }).await.expect("loopback audio routing timed out");
        });
    }

    #[test]
    fn stun_xor_mapped_address_parses() {
        let txid = [9u8; 12];
        let mut message = vec![0x01, 0x01, 0x00, 0x0c];
        message.extend_from_slice(&STUN_MAGIC.to_be_bytes());
        message.extend_from_slice(&txid);
        message.extend_from_slice(&[0x00, 0x20, 0x00, 0x08, 0x00, 0x01]);
        message.extend_from_slice(&(41641u16 ^ 0x2112).to_be_bytes());
        message.extend_from_slice(&(u32::from(Ipv4Addr::new(203, 0, 113, 7)) ^ STUN_MAGIC).to_be_bytes());
        assert_eq!(
            parse_stun(&message, &txid),
            Some(SocketAddrV4::new(Ipv4Addr::new(203, 0, 113, 7), 41641))
        );
        assert_eq!(parse_stun(&message, &[0; 12]), None);
    }

    fn percentiles(mut samples: Vec<Duration>) -> (f64, f64, f64) {
        samples.sort();
        let at = |q: f64| samples[((samples.len() - 1) as f64 * q) as usize].as_secs_f64() * 1e6;
        (at(0.5), at(0.99), at(1.0))
    }

    fn round_trips(socket: &StdUdpSocket, target: SocketAddr, count: usize) -> Vec<Duration> {
        let payload = vec![7u8; 1100];
        let mut reply = [0u8; 2048];
        let mut samples = Vec::with_capacity(count);
        for _ in 0..count {
            let start = Instant::now();
            socket.send_to(&payload, target).unwrap();
            let (got, _) = socket.recv_from(&mut reply).unwrap();
            assert_eq!(got, payload.len());
            samples.push(start.elapsed());
        }
        samples
    }

    /// Measures what the tunnel adds to a packet's round trip on one PC:
    /// loopback → DuoLink host → QUIC → DuoLink guest → loopback and back.
    #[test]
    #[ignore = "binds stream ports and contacts STUN/UPnP"]
    fn tunnel_round_trip_overhead() {
        let echo = StdUdpSocket::bind((HOST_LOOPBACK, UDP_PORTS[2])).unwrap();
        thread::spawn(move || {
            let mut buffer = [0u8; 2048];
            while let Ok((count, from)) = echo.recv_from(&mut buffer) {
                let _ = echo.send_to(&buffer[..count], from);
            }
        });
        let identity = Identity::generate("bench").unwrap();
        let token = [5u8; 16];
        let host = HostTunnel::open(&identity, token).unwrap();
        let loopback: Vec<Candidate> = host
            .candidates
            .iter()
            .filter(|c| c.addr.ip().is_loopback())
            .copied()
            .collect();
        let guest = GuestTunnel::connect(token, identity.fingerprint(), &loopback, |_| {}, || Ok(())).unwrap();

        let client = StdUdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let direct = SocketAddr::from((HOST_LOOPBACK, UDP_PORTS[2]));
        let tunneled = SocketAddr::from((GUEST_LOOPBACK, UDP_PORTS[2]));
        round_trips(&client, tunneled, 200); // warm up
        round_trips(&client, direct, 200);
        let (d50, d99, dmax) = percentiles(round_trips(&client, direct, 5000));
        let (t50, t99, tmax) = percentiles(round_trips(&client, tunneled, 5000));
        eprintln!("direct   RTT µs: p50 {d50:7.1}  p99 {d99:7.1}  max {dmax:8.1}");
        eprintln!("tunneled RTT µs: p50 {t50:7.1}  p99 {t99:7.1}  max {tmax:8.1}");
        eprintln!("one-way overhead ≈ {:.0} µs (p50)", (t50 - d50) / 2.0);
        drop(guest);
        drop(host);
    }

    /// Sends video-sized packets from the Sunshine socket to the Moonlight socket.
    #[test]
    #[ignore = "binds stream ports and contacts STUN/UPnP"]
    fn tunnel_throughput() {
        let video = StdUdpSocket::bind((HOST_LOOPBACK, VIDEO_PORT)).unwrap();
        video.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let sink = StdUdpSocket::bind((HOST_LOOPBACK, 0)).unwrap();
        socket2::SockRef::from(&sink).set_recv_buffer_size(RECEIVE_BUFFER).unwrap();
        sink.set_read_timeout(Some(Duration::from_secs(4))).unwrap();
        let received = Arc::new(AtomicU64::new(0));
        let identity = Identity::generate("bench").unwrap();
        let token = [6u8; 16];
        let host = HostTunnel::open(&identity, token).unwrap();
        let loopback: Vec<Candidate> = host.candidates.iter().filter(|c| c.addr.ip().is_loopback()).copied().collect();
        let guest = GuestTunnel::connect(token, identity.fingerprint(), &loopback, |_| {}, || Ok(())).unwrap();

        sink.send_to(b"PING", (GUEST_LOOPBACK, VIDEO_PORT)).unwrap();
        let (count, target) = video.recv_from(&mut [0u8; 32]).unwrap();
        assert_eq!(count, 4);
        let reader = received.clone();
        thread::spawn(move || {
            let mut buffer = [0u8; 2048];
            while let Ok(count) = sink.recv(&mut buffer) {
                reader.fetch_add(count as u64, Ordering::Relaxed);
            }
        });
        let payload = [1u8; crate::media::PACKET_SIZE + crate::media::VIDEO_PACKET_OVERHEAD - 2];
        let host_conn = host.links.lock().unwrap()[0].conn.clone();
        for mbps in [100.0, 300.0, 500.0] {
            received.store(0, Ordering::Relaxed);
            let before = dropped();
            let transmitted = host_conn.stats().frame_tx.datagram;
            let decrypted = guest.conn.stats().frame_rx.datagram;
            let forwarded = LOCAL_VIDEO_SENT.load(Ordering::Relaxed);
            let rate = mbps * 1e6 / 8.0;
            let start = Instant::now();
            let mut sent = 0u64;
            while start.elapsed() < Duration::from_secs(1) {
                let due = (start.elapsed().as_secs_f64() * rate) as u64;
                while sent < due {
                    video.send_to(&payload, target).unwrap();
                    sent += payload.len() as u64;
                }
                std::hint::spin_loop();
            }
            thread::sleep(Duration::from_millis(300));
            let got = received.load(Ordering::Relaxed);
            eprintln!(
                "{mbps:>4.0} Мбит/с: доставлено {:.2} % ({} из {} пакетов), QUIC отправил {}, принял {}, переслано локально {}, сброшено DuoLink {}",
                got as f64 * 100.0 / sent as f64,
                got / payload.len() as u64,
                sent / payload.len() as u64,
                host_conn.stats().frame_tx.datagram - transmitted,
                guest.conn.stats().frame_rx.datagram - decrypted,
                LOCAL_VIDEO_SENT.load(Ordering::Relaxed) - forwarded,
                dropped() - before,
            );
        }
        drop(guest);
        drop(host);
    }

    #[test]
    #[ignore = "requires a running relay specified by DUOLINK_TEST_RELAY"]
    fn strict_nat_falls_back_to_relay() {
        let url = std::env::var("DUOLINK_TEST_RELAY").unwrap();
        let identity = Identity::generate("relay-test").unwrap();
        let token = rand::random();
        let host = HostTunnel::open(&identity, token).unwrap();
        let host_port = host.endpoint.local_addr().unwrap().port();
        host.runtime.as_ref().unwrap().spawn(crate::relay::host(url.clone(), token, host_port));

        // Keep the only direct candidate bound without answering any UDP.
        let blocked = StdUdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let SocketAddr::V4(addr) = blocked.local_addr().unwrap() else { unreachable!() };
        let guest = GuestTunnel::connect_at(
            token, identity.fingerprint(), &[Candidate { kind: PathKind::Local, addr }],
            |_| {}, || Ok(()), &url,
        ).unwrap();
        assert_eq!(guest.kind, PathKind::Relay);
        assert!(!guest.same_machine);
        assert!(matches!(guest.network(), PeerNetwork::Internet));

        let video = StdUdpSocket::bind((HOST_LOOPBACK, VIDEO_PORT)).unwrap();
        let client = StdUdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        video.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let target = (guest.loopback, VIDEO_PORT);
        client.send_to(b"input", target).unwrap();
        let mut payload = [0u8; 1200];
        let (len, peer) = video.recv_from(&mut payload).unwrap();
        assert_eq!(&payload[..len], b"input");

        let frame = [7u8; crate::media::PACKET_SIZE + crate::media::VIDEO_PACKET_OVERHEAD - 2];
        video.send_to(&frame, peer).unwrap();
        let (len, _) = client.recv_from(&mut payload).unwrap();
        assert_eq!(&payload[..len], frame.as_slice());
    }

    #[test]
    fn vpn_and_virtual_adapters_are_not_paths() {
        for name in [
            "happ-xray", "Tailscale Tailscale Tunnel", "vEthernet (WSL) Hyper-V Virtual Ethernet Adapter",
            "Ethernet 3 TAP-Windows Adapter V9", "wg0 WireGuard Tunnel", "AmneziaVPN", "sing-tun Wintun",
            "Radmin VPN", "tun0",
        ] {
            assert!(virtual_adapter(name), "{name}");
        }
        for name in [
            "Ethernet Realtek PCIe 2.5GbE Family Controller",
            "Беспроводная сеть Intel(R) Wi-Fi 6E AX211 160MHz",
            "Ethernet Intel(R) Ethernet Controller I225-V",
        ] {
            assert!(!virtual_adapter(name), "{name}");
        }
        let lan = lan_addresses();
        eprintln!("LAN paths on this PC: {lan:?}");
        assert!(lan.iter().all(|ip| !ip.is_loopback()));
    }

    #[test]
    fn signal_round_trips_only_with_the_right_token() {
        let addrs = vec![SocketAddrV4::new(Ipv4Addr::new(198, 51, 100, 4), 51000)];
        let sealed = seal(&[1; 16], &addrs);
        assert_eq!(unseal(&[1; 16], &sealed), Some(addrs));
        assert_eq!(unseal(&[2; 16], &sealed), None);
        assert_ne!(topic(&[1; 16], false), topic(&[2; 16], false));
        assert_ne!(topic(&[1; 16], false), topic(&[1; 16], true));
    }

    #[test]
    fn nat_hint_uses_both_peers_and_respects_upnp() {
        let strict_host = HostNetwork { mapping: Mapping::ChangesWithDestination, forwarded: false };
        assert!(failure_hint(Mapping::Public, Some(strict_host)).contains("публичный IPv4"));
        assert!(failure_hint(Mapping::ChangesWithDestination, Some(strict_host)).contains("У обоих"));
        assert!(connecting_hint(Mapping::Public, strict_host).is_some());
        assert!(connecting_hint(Mapping::ChangesWithDestination, strict_host).is_some());
        let forwarded = HostNetwork { forwarded: true, ..strict_host };
        assert!(failure_hint(Mapping::ChangesWithDestination, Some(forwarded)).contains("Хост не отвечает"));
        assert!(connecting_hint(Mapping::ChangesWithDestination, forwarded).is_none());
        assert!(connecting_hint(Mapping::Unknown, strict_host).is_none());
        assert!(!failure_hint(Mapping::ChangesWithDestination, None).contains("У обоих"));
    }

    #[test]
    #[ignore = "contacts both DuoLink STUN ports over the internet"]
    fn live_stun_ports() {
        let socket = StdUdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap();
        let started = Instant::now();
        let replies = stun_batch(&socket, &infra::STUN.map(SocketAddr::V4), Duration::from_millis(700));
        assert_eq!(replies.len(), 2);
        eprintln!("two STUN replies in {:.1} ms", started.elapsed().as_secs_f64() * 1_000.0);
    }
}

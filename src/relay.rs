//! Bridges the existing encrypted QUIC link through a bounded TLS relay.
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddrV4},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use tokio::{
    net::{TcpStream, UdpSocket},
    sync::mpsc,
    task::JoinHandle,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async_with_config,
    tungstenite::{Message, protocol::WebSocketConfig},
};

#[derive(Debug)]
pub(crate) struct RelayFull;

impl std::fmt::Display for RelayFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Ретранслятор занят. Для прямого подключения попробуйте сделать хостом игрока с публичным IPv4 или включённым UPnP.")
    }
}

impl std::error::Error for RelayFull {}

pub const HOST_BRIDGE: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 254);
const MAX_DATAGRAM: usize = 1232;
const RELAY_QUEUE: usize = 256;
const LOOPBACK_BUFFER: usize = 4 << 20;
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn enlarge_loopback(socket: &UdpSocket) {
    let sock = socket2::SockRef::from(socket);
    let _ = sock.set_recv_buffer_size(LOOPBACK_BUFFER);
    let _ = sock.set_send_buffer_size(LOOPBACK_BUFFER);
}

fn ignore_udp_error(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::ConnectionReset
        || error.kind() == std::io::ErrorKind::Interrupted
        || error.raw_os_error() == Some(windows_sys::Win32::Networking::WinSock::WSAEMSGSIZE)
}

async fn connect(url: &str, token: [u8; 16], guest: bool) -> Result<Socket> {
    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_DATAGRAM + 4))
        .max_frame_size(Some(MAX_DATAGRAM + 4))
        .write_buffer_size(0)
        .max_write_buffer_size(256 * 1024);
    tokio::time::timeout(Duration::from_secs(5), async {
        let (mut socket, _) = connect_async_with_config(url, Some(config), true).await?;
        let mut hash = Sha256::new();
        hash.update(b"duolink/relay/v1");
        hash.update(token);
        let mut hello = vec![u8::from(guest)];
        hello.extend_from_slice(&hash.finalize());
        socket.send(Message::Binary(hello.into())).await?;
        loop {
            match socket.next().await {
                Some(Ok(Message::Binary(data))) if data.as_ref() == b"ready" => return Ok(socket),
                Some(Ok(Message::Binary(data))) if data.as_ref() == b"RelayFull" => {
                    return Err(RelayFull.into());
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                _ => anyhow::bail!("Сервер ретрансляции недоступен."),
            }
        }
    })
    .await
    .context("Сервер ретрансляции не ответил.")?
}

/// Runs the write half independently so TCP backpressure never stalls reads,
/// batching queued frames before flushing.
async fn run_writer(
    mut sink: futures_util::stream::SplitSink<Socket, Message>,
    mut rx: mpsc::Receiver<Message>,
) -> Result<()> {
    while let Some(first) = rx.recv().await {
        let batch_fut = async {
            sink.feed(first).await?;
            for _ in 0..31 {
                let Ok(next) = rx.try_recv() else { break };
                sink.feed(next).await?;
            }
            sink.flush().await
        };
        tokio::time::timeout(Duration::from_secs(4), batch_fut).await??;
    }
    Ok(())
}

pub async fn host(url: String, token: [u8; 16], port: u16) {
    // Back off with jitter so a relay that is down or unreachable does not
    // get hammered every 5 seconds from every host in the world.
    let mut delay = Duration::from_secs(2);
    loop {
        if let Ok(socket) = connect(&url, token, false).await {
            delay = Duration::from_secs(2);
            let _ = serve_host(socket, SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)).await;
        }
        let jitter = Duration::from_millis(u64::from(rand::random::<u16>()) % 1500);
        tokio::time::sleep(delay + jitter).await;
        delay = (delay * 2).min(Duration::from_secs(60));
    }
}

struct Peer {
    incoming: mpsc::Sender<bytes::Bytes>,
    task: JoinHandle<()>,
    last_seen: Instant,
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve_host(socket: Socket, target: SocketAddrV4) -> Result<()> {
    let (sink, mut stream) = socket.split();
    let (tx, rx) = mpsc::channel::<Message>(RELAY_QUEUE);
    let mut writer = tokio::spawn(run_writer(sink, rx));
    let mut peers = HashMap::<u32, Peer>::new();
    let mut sweep = tokio::time::interval(Duration::from_secs(5));
    let result = loop {
        tokio::select! {
            _ = &mut writer => break Ok(()),
            _ = sweep.tick() => {
                let now = Instant::now();
                peers.retain(|_, peer| now.duration_since(peer.last_seen) < Duration::from_secs(15));
            }
            incoming = stream.next() => match incoming {
                Some(Ok(Message::Binary(packet))) => {
                    if packet.len() < 4 {
                        continue;
                    }
                    let id = u32::from_be_bytes(packet[..4].try_into().unwrap());
                    if packet.len() == 4 {
                        peers.remove(&id);
                        continue;
                    }
                    let now = Instant::now();
                    if !peers.contains_key(&id) {
                        peers.retain(|_, peer| now.duration_since(peer.last_seen) < Duration::from_secs(10));
                    }
                    if !peers.contains_key(&id) && peers.len() < 4 {
                        let (incoming, input) = mpsc::channel(RELAY_QUEUE);
                        let task = tokio::spawn(host_peer(target, id, input, tx.clone()));
                        peers.insert(id, Peer { incoming, task, last_seen: now });
                    }
                    if let Some(peer) = peers.get_mut(&id) {
                        peer.last_seen = now;
                        let _ = peer.incoming.try_send(packet.slice(4..));
                    }
                }
                Some(Ok(Message::Ping(payload))) => {
                    let _ = tx.try_send(Message::Pong(payload));
                }
                Some(Ok(Message::Pong(_))) => {}
                _ => break Ok(()),
            }
        }
    };
    writer.abort();
    result
}

async fn host_peer(
    target: SocketAddrV4,
    id: u32,
    mut input: mpsc::Receiver<bytes::Bytes>,
    output: mpsc::Sender<Message>,
) {
    let Ok(socket) = UdpSocket::bind((HOST_BRIDGE, 0)).await else {
        return;
    };
    enlarge_loopback(&socket);
    if socket.connect(target).await.is_err() {
        return;
    }
    let mut buffer = [0u8; MAX_DATAGRAM + 1];
    loop {
        tokio::select! {
            next = input.recv() => {
                let Some(next) = next else { break };
                let _ = socket.send(&next).await;
            }
            received = socket.recv(&mut buffer) => match received {
                Ok(n) if n <= MAX_DATAGRAM => {
                    let mut packet = Vec::with_capacity(n + 4);
                    packet.extend_from_slice(&id.to_be_bytes());
                    packet.extend_from_slice(&buffer[..n]);
                    let _ = output.try_send(Message::Binary(packet.into()));
                }
                Ok(_) => {}
                Err(error) if ignore_udp_error(&error) => {}
                Err(_) => break,
            }
        }
    }
}

pub async fn guest(
    url: &str,
    token: [u8; 16],
    port: u16,
) -> Result<(SocketAddrV4, JoinHandle<()>)> {
    let socket = connect(url, token, true).await?;
    let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    enlarge_loopback(&udp);
    udp.connect((Ipv4Addr::LOCALHOST, port)).await?;
    let std::net::SocketAddr::V4(address) = udp.local_addr()? else {
        unreachable!()
    };
    Ok((
        address,
        tokio::spawn(async move {
            let _ = serve_guest(socket, udp).await;
        }),
    ))
}

async fn serve_guest(socket: Socket, udp: UdpSocket) -> Result<()> {
    let (sink, mut stream) = socket.split();
    let (tx, rx) = mpsc::channel::<Message>(RELAY_QUEUE);
    let mut writer = tokio::spawn(run_writer(sink, rx));
    let mut buffer = [0u8; MAX_DATAGRAM + 1];
    let result = loop {
        tokio::select! {
            _ = &mut writer => break Ok(()),
            received = udp.recv(&mut buffer) => match received {
                Ok(n) if n <= MAX_DATAGRAM => {
                    let _ = tx.try_send(Message::Binary(buffer[..n].to_vec().into()));
                }
                Ok(_) => {}
                Err(error) if ignore_udp_error(&error) => {}
                Err(error) => break Err(error.into()),
            },
            incoming = stream.next() => match incoming {
                Some(Ok(Message::Binary(payload))) => {
                    ensure!(payload.len() <= MAX_DATAGRAM, "Invalid relay datagram");
                    let _ = udp.send(&payload).await;
                }
                Some(Ok(Message::Ping(payload))) => {
                    let _ = tx.try_send(Message::Pong(payload));
                }
                Some(Ok(Message::Pong(_))) => {}
                _ => break Ok(()),
            }
        }
    };
    writer.abort();
    result
}

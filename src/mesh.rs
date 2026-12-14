//! Unified P2P QUIC mesh for direct chats, gossip sync, file transfers,
//! voice datagrams, 1080p60 screen-share frames, and 1-hop Peer-Relay.

use std::{
    collections::{HashMap, HashSet},
    net::{SocketAddr, SocketAddrV4, UdpSocket as StdUdpSocket},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use quinn::{
    ClientConfig, Connection, Endpoint, EndpointConfig, ServerConfig, TransportConfig, VarInt,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use x25519_dalek::{PublicKey, StaticSecret};

use crate::protocol::Pin;

const MAX_CONTROL_FRAME: usize = 24 * 1024 * 1024;
const MAX_VIDEO_FRAME: usize = 4 * 1024 * 1024;
/// Per-peer video queue: absorbs large 3D-motion I-frames & camera pans without false drops
/// while still bounding latency tightly (< 260 ms at 60 FPS).
const VIDEO_QUEUE_CAP: usize = 16;

const TAG_VOICE: u8 = 0x01;
const TAG_SCREEN_AUDIO: u8 = 0x02;
const TAG_VIDEO_STREAM: u8 = 0x10;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncMessage {
    pub id: String,
    pub sender: String,
    pub sender_name: String,
    pub ts: u64,
    pub kind: String,
    pub body: String,
    #[serde(default)]
    pub meta: Option<String>,
    #[serde(default)]
    pub reply_to: Option<String>,
    #[serde(default)]
    pub edited: bool,
    /// `(sender_short_id, emoji)` pairs attached to this message.
    #[serde(default)]
    pub reactions: Vec<(String, String)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum MeshPacket {
    Chat {
        id: String,
        chat_id: String,
        body: String,
        ts: u64,
        #[serde(default)]
        reply_to: Option<String>,
    },
    ChatEdit {
        id: String,
        chat_id: String,
        body: String,
    },
    ChatDelete {
        id: String,
        chat_id: String,
    },
    ChatReact {
        id: String,
        chat_id: String,
        emoji: String,
        on: bool,
    },
    Avatar {
        data_b64: String,
    },
    Typing {
        chat_id: String,
    },
    SyncReq {
        chat_id: String,
        after_ts: u64,
    },
    SyncBatch {
        chat_id: String,
        messages: Vec<SyncMessage>,
    },
    File {
        id: String,
        chat_id: String,
        name: String,
        mime: String,
        ts: u64,
        data_b64: String,
    },
    CallJoin {
        call_id: String,
        chat_id: String,
    },
    CallLeave {
        call_id: String,
    },
    CallState {
        call_id: String,
        muted: bool,
        deafened: bool,
        sharing: bool,
    },
    ScreenStart {
        call_id: String,
        width: u32,
        height: u32,
        fps: u32,
    },
    ScreenStop {
        call_id: String,
    },
    ScreenKeyframeReq {
        call_id: String,
    },
    /// Announces (or clears with `code: None`) a co-op host lobby directly inside a voice channel / call.
    LobbyAnnounce {
        call_id: String,
        chat_id: String,
        code: Option<String>,
        host_name: String,
    },
    /// Full structural sync for a P2P Discord-style server (name, icon, channels, members, rev).
    ServerSync {
        server_id: String,
        name: String,
        owner: String,
        key: String,
        rev: u64,
        #[serde(default)]
        icon_b64: Option<String>,
        channels: Vec<crate::chat::ServerChannel>,
        members: Vec<crate::chat::ServerMember>,
    },
    /// Live presence of which voice channel on `server_id` the sender is currently sitting in.
    VoicePresence {
        server_id: String,
        channel_id: Option<String>,
        muted: bool,
        deafened: bool,
        sharing: bool,
        joined_at: u64,
    },
    /// 1-hop E2E encrypted relay for two peers in a group with dual strict NAT.
    Relay {
        to: String,
        from: String,
        payload: String,
    },
}

pub enum MeshEvent {
    PeerConnected([u8; 32]),
    PeerDisconnected([u8; 32]),
    Packet { from: [u8; 32], packet: MeshPacket },
}

pub type VoiceSink = Arc<dyn Fn([u8; 32], bool, u32, u32, &[u8]) + Send + Sync>;
pub type VideoSink = Arc<dyn Fn([u8; 32], u32, u32, bool, u64, Bytes) + Send + Sync>;

struct VideoOutFrame {
    call_hash: u32,
    frame_id: u32,
    keyframe: bool,
    ts_ms: u64,
    data: Bytes,
}

struct PeerEntry {
    conn: Connection,
    is_client: bool,
    connected_at: Instant,
    peer_fp: Option<[u8; 32]>,
    video_tx: tokio::sync::mpsc::Sender<VideoOutFrame>,
    video_need_kf: Arc<AtomicBool>,
}

struct DialSlot {
    seq: u64,
    peer_fp: [u8; 32],
    addrs: Vec<SocketAddr>,
    abort: tokio::task::AbortHandle,
}

struct Shared {
    my_secret: [u8; 32],
    my_public: [u8; 32],
    cert_fp: [u8; 32],
    peers: Mutex<HashMap<[u8; 32], PeerEntry>>,
    allowed_peers: RwLock<HashSet<[u8; 32]>>,
    dialing: Mutex<HashMap<[u8; 32], DialSlot>>,
    dial_gen: AtomicU64,
    candidates: Mutex<Vec<String>>,
    upnp_mapping: Mutex<Option<crate::tunnel::PortMapping>>,
    punch_sock: Option<StdUdpSocket>,
    voice_sink: Mutex<Option<VoiceSink>>,
    video_sink: Mutex<Option<VideoSink>>,
    events_tx: Sender<MeshEvent>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl Shared {
    fn emit(&self, event: MeshEvent) {
        if self.events_tx.send(event).is_ok() {
            (self.wake)();
        }
    }

    fn auth_proof(&self, peer_pub: &[u8; 32], target_cert_fp: &[u8; 32]) -> Option<[u8; 32]> {
        let secret = StaticSecret::from(self.my_secret);
        let shared = secret.diffie_hellman(&PublicKey::from(*peer_pub));
        if !shared.was_contributory() {
            return None;
        }
        let mut h = Sha256::new();
        h.update(b"duolink/mesh-auth/v1");
        h.update(shared.as_bytes());
        h.update(target_cert_fp);
        Some(h.finalize().into())
    }
}

pub struct PeerMesh {
    events: Mutex<Receiver<MeshEvent>>,
    shared: Arc<Shared>,
    runtime: Option<tokio::runtime::Runtime>,
    endpoint: Endpoint,
}

impl PeerMesh {
    pub fn start(
        my_secret: [u8; 32],
        my_public: [u8; 32],
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        let cert = rcgen::generate_simple_self_signed(vec!["duolink".into()])?;
        let cert_der = rustls::pki_types::CertificateDer::from(cert.cert.der().to_vec());
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()),
        );
        let cert_fp: [u8; 32] = Sha256::digest(cert_der.as_ref()).into();
        let socket = crate::tunnel::bind_direct_udp(0)?;
        let local_port = socket.local_addr()?.port();
        // Discover LAN + real external STUN port directly on Quinn's UDP socket BEFORE
        // switching it to non-blocking mode and handing it to Quinn (keeps Windows FIONBIO
        // safe AND ensures the router's NAT mapping & external port match Quinn's socket!).
        let mut initial_candidates: Vec<String> = crate::tunnel::discover_mesh_candidates(&socket)
            .into_iter()
            .map(|a| a.to_string())
            .collect();
        let loopback = format!("127.0.0.1:{local_port}");
        if !initial_candidates.contains(&loopback) {
            initial_candidates.push(loopback);
        }
        initial_candidates.dedup();
        socket.set_read_timeout(None)?;
        socket.set_nonblocking(true)?;
        // Non-blocking clone on the exact same UDP port: used strictly for send_to()
        // NAT keepalives & UDP hole-punching (never mutates FIONBIO).
        let punch_sock = socket.try_clone().ok();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("duolink-mesh")
            .enable_all()
            .build()?;

        let server_cfg = build_server_config(cert_der, key_der)?;
        let endpoint = {
            let _guard = runtime.enter();
            Endpoint::new(
                EndpointConfig::default(),
                Some(server_cfg),
                socket,
                Arc::new(quinn::TokioRuntime),
            )?
        };

        let (events_tx, events) = mpsc::channel();
        let shared = Arc::new(Shared {
            my_secret,
            my_public,
            cert_fp,
            peers: Mutex::new(HashMap::new()),
            allowed_peers: RwLock::new(HashSet::new()),
            dialing: Mutex::new(HashMap::new()),
            dial_gen: AtomicU64::new(0),
            candidates: Mutex::new(initial_candidates),
            upnp_mapping: Mutex::new(None),
            punch_sock,
            voice_sink: Mutex::new(None),
            video_sink: Mutex::new(None),
            events_tx,
            wake,
        });

        // Open a UPnP / NAT-PMP UDP mapping in the background so strict NAT routers accept
        // incoming P2P calls & screen shares directly without any relay server.
        let upnp_shared = shared.clone();
        std::thread::Builder::new()
            .name("duolink-mesh-upnp".into())
            .spawn(move || {
                if let Some((ext_addr, mapping)) = crate::tunnel::map_mesh_port(local_port) {
                    let s = ext_addr.to_string();
                    {
                        let mut cands = upnp_shared.candidates.lock().unwrap_or_else(|e| e.into_inner());
                        if !cands.contains(&s) {
                            cands.insert(0, s);
                        }
                    }
                    *upnp_shared.upnp_mapping.lock().unwrap_or_else(|e| e.into_inner()) = Some(mapping);
                }
            })
            .ok();

        // Keep the router's NAT port mapping alive forever by sending a 20-byte STUN ping
        // from the same UDP socket every 20 seconds (async DNS with lazy retry if offline at launch).
        if let Some(ka_sock) = shared.punch_sock.as_ref().and_then(|s| s.try_clone().ok()) {
            runtime.spawn(async move {
                let mut stun_targets: Vec<SocketAddr> = Vec::new();
                let mut pkt = [0u8; 20];
                pkt[..2].copy_from_slice(&0x0001u16.to_be_bytes());
                pkt[4..8].copy_from_slice(&0x2112_A442u32.to_be_bytes());
                let mut interval = tokio::time::interval(Duration::from_secs(20));
                interval.tick().await;
                loop {
                    interval.tick().await;
                    if stun_targets.is_empty() {
                        for host in ["stun.l.google.com:19302", "stun.cloudflare.com:3478"] {
                            if let Ok(addrs) = tokio::net::lookup_host(host).await
                                && let Some(v4) = addrs.into_iter().find(|a| a.is_ipv4())
                            {
                                stun_targets.push(v4);
                            }
                        }
                    }
                    for &addr in &stun_targets {
                        let _ = ka_sock.send_to(&pkt, addr);
                    }
                }
            });
        }

        let accept_ep = endpoint.clone();
        let accept_shared = shared.clone();
        let accept_sem = Arc::new(tokio::sync::Semaphore::new(64));
        runtime.spawn(async move {
            while let Some(incoming) = accept_ep.accept().await {
                let Ok(permit) = accept_sem.clone().acquire_owned().await else {
                    break;
                };
                let s = accept_shared.clone();
                tokio::spawn(async move {
                    let conn_res = tokio::time::timeout(Duration::from_secs(5), incoming).await;
                    if let Ok(Ok(conn)) = conn_res {
                        handle_server_connection(s, conn, permit).await;
                    }
                });
            }
        });

        Ok(Self {
            events: Mutex::new(events),
            shared,
            runtime: Some(runtime),
            endpoint,
        })
    }

    pub fn drain_events(&self) -> Vec<MeshEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_iter()
            .collect()
    }

    pub fn local_candidates(&self) -> (Vec<String>, String) {
        let addrs = self
            .shared
            .candidates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        (addrs, URL_SAFE_NO_PAD.encode(self.shared.cert_fp))
    }

    pub fn set_allowed_peers(&self, allowed: HashSet<[u8; 32]>) {
        *self
            .shared
            .allowed_peers
            .write()
            .unwrap_or_else(|e| e.into_inner()) = allowed;
    }

    pub fn set_voice_sink(&self, sink: Option<VoiceSink>) {
        *self
            .shared
            .voice_sink
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = sink;
    }

    pub fn set_video_sink(&self, sink: Option<VideoSink>) {
        *self
            .shared
            .video_sink
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = sink;
    }

    pub fn is_online(&self, peer: &[u8; 32]) -> bool {
        self.shared
            .peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(peer)
            .is_some_and(|entry| entry.conn.close_reason().is_none())
    }

    pub fn online_peers(&self) -> HashSet<[u8; 32]> {
        self.shared
            .peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, entry)| entry.conn.close_reason().is_none())
            .map(|(k, _)| *k)
            .collect()
    }

    pub fn peer_rtt_ms(&self, peer: &[u8; 32]) -> Option<f64> {
        self.shared
            .peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(peer)
            .filter(|e| e.conn.close_reason().is_none())
            .map(|e| e.conn.rtt().as_secs_f64() * 1000.0)
    }

    /// Closes and removes any active P2P connection to `peer` (e.g. when unfriended).
    pub fn disconnect(&self, peer: &[u8; 32]) {
        let removed = self
            .shared
            .peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(peer);
        if let Some(entry) = removed {
            entry.conn.close(VarInt::from_u32(0), b"removed");
        }
    }

    /// Initiates NAT hole punching + QUIC connection to a friend.
    pub fn connect(&self, peer: [u8; 32], addrs: Vec<String>, cert_fp_b64: String) {
        if peer == self.shared.my_public {
            return;
        }
        let Ok(fp_vec) = URL_SAFE_NO_PAD.decode(cert_fp_b64.trim()) else {
            return;
        };
        let Ok(peer_fp) = <[u8; 32]>::try_from(fp_vec.as_slice()) else {
            return;
        };
        // If we already hold a connection to `peer`, check whether the peer restarted
        // (fresh cert fingerprint). A different cert_fp proves the old link is dead/zombie,
        // so drop it immediately instead of skipping reconnect for 15 seconds.
        {
            let mut peers = self.shared.peers.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = peers.get(&peer)
                && entry.conn.close_reason().is_none()
            {
                if entry.peer_fp == Some(peer_fp) {
                    return;
                }
                if entry.peer_fp.is_some()
                    && let Some(old) = peers.remove(&peer)
                {
                    old.conn.close(VarInt::from_u32(0), b"peer-restarted");
                } else {
                    // Server-accepted connection (peer_fp unknown): already live with this peer.
                    return;
                }
            }
        }
        let parsed: Vec<SocketAddr> = addrs
            .iter()
            .filter_map(|s| s.parse::<SocketAddrV4>().ok().map(SocketAddr::V4))
            .take(8)
            .collect();
        if parsed.is_empty() {
            return;
        }
        let Some(rt) = &self.runtime else { return };
        // Race all candidates in parallel (Happy Eyeballs + simultaneous UDP hole punching)
        // with a quick retry so both peers' NAT mappings meet instead of blocking 3s per LAN IP.
        let Ok(client_cfg) = build_client_config(peer_fp) else {
            return;
        };
        {
            let mut allowed = self
                .shared
                .allowed_peers
                .write()
                .unwrap_or_else(|e| e.into_inner());
            allowed.insert(peer);
        }
        let my_gen = self.shared.dial_gen.fetch_add(1, Ordering::Relaxed) + 1;
        {
            let mut dialing = self
                .shared
                .dialing
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = dialing.get(&peer) {
                if existing.peer_fp == peer_fp && existing.addrs == parsed {
                    return;
                }
                existing.abort.abort();
            }
            let ep = self.endpoint.clone();
            let shared = self.shared.clone();
            let parsed_for_task = parsed.clone();
            let handle = rt.spawn(async move {
                struct DialGuard {
                    shared: Arc<Shared>,
                    peer: [u8; 32],
                    seq: u64,
                }
                impl Drop for DialGuard {
                    fn drop(&mut self) {
                        let mut map = self
                            .shared
                            .dialing
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if map.get(&self.peer).is_some_and(|s| s.seq == self.seq) {
                            map.remove(&self.peer);
                        }
                    }
                }
                let _guard = DialGuard {
                    shared: shared.clone(),
                    peer,
                    seq: my_gen,
                };
                let mut tasks = Vec::with_capacity(parsed_for_task.len());
                for addr in parsed_for_task {
                    let ep = ep.clone();
                    let shared = shared.clone();
                    let cfg = client_cfg.clone();
                    tasks.push(tokio::spawn(async move {
                        for attempt in 0..3 {
                            if shared
                                .peers
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(&peer)
                                .is_some_and(|e| e.conn.close_reason().is_none())
                            {
                                return;
                            }
                            if let Some(ref punch) = shared.punch_sock {
                                let _ = punch.send_to(b"DLP!", addr);
                                tokio::time::sleep(Duration::from_millis(60)).await;
                                let _ = punch.send_to(b"DLP!", addr);
                            }
                            if let Ok(connecting) = ep.connect_with(cfg.clone(), addr, "duolink")
                                && let Ok(Ok(conn)) =
                                    tokio::time::timeout(Duration::from_secs(3), connecting).await
                                && handle_client_connection(shared.clone(), conn, peer, peer_fp).await
                            {
                                return;
                            }
                            if attempt < 2 {
                                tokio::time::sleep(Duration::from_millis(500)).await;
                            }
                        }
                    }));
                }
                for task in tasks {
                    let _ = task.await;
                }
            });
            dialing.insert(
                peer,
                DialSlot {
                    seq: my_gen,
                    peer_fp,
                    addrs: parsed,
                    abort: handle.abort_handle(),
                },
            );
        }
    }

    /// Sends a control/chat/file/call packet over an active P2P QUIC link.
    /// Returns `true` if the peer is online and queued for delivery.
    pub fn send_packet(&self, peer: [u8; 32], packet: MeshPacket) -> bool {
        let conn = {
            let peers = self.shared.peers.lock().unwrap_or_else(|e| e.into_inner());
            peers
                .get(&peer)
                .filter(|e| e.conn.close_reason().is_none())
                .map(|e| e.conn.clone())
        };
        let Some(conn) = conn else { return false };
        let Some(rt) = &self.runtime else { return false };
        let Ok(payload) = serde_json::to_vec(&packet) else {
            return false;
        };
        if payload.len() > MAX_CONTROL_FRAME {
            return false;
        }
        rt.spawn(async move {
            let res: Result<(), ()> = async {
                let (mut send, _) = conn.open_bi().await.map_err(|_| ())?;
                let len = (payload.len() as u32).to_be_bytes();
                send.write_all(&len).await.map_err(|_| ())?;
                send.write_all(&payload).await.map_err(|_| ())?;
                let _ = send.finish();
                Ok(())
            }
            .await;
            if res.is_err() {
                conn.close(VarInt::from_u32(2), b"write-err");
            }
        });
        true
    }

    /// Sends a 20 ms Opus voice packet as an unreliable QUIC datagram to all call peers.
    pub fn send_voice(&self, peers: &[[u8; 32]], call_hash: u32, seq: u32, opus: &[u8]) {
        self.send_audio_datagram(TAG_VOICE, peers, call_hash, seq, opus);
    }

    /// Sends a screen-share app audio Opus packet as an unreliable QUIC datagram.
    #[allow(dead_code)]
    pub fn send_screen_audio(&self, peers: &[[u8; 32]], call_hash: u32, seq: u32, opus: &[u8]) {
        self.send_audio_datagram(TAG_SCREEN_AUDIO, peers, call_hash, seq, opus);
    }

    fn send_audio_datagram(
        &self,
        tag: u8,
        peers: &[[u8; 32]],
        call_hash: u32,
        seq: u32,
        opus: &[u8],
    ) {
        if peers.is_empty() || opus.len() > 1150 {
            return;
        }
        let mut buf = Vec::with_capacity(9 + opus.len());
        buf.push(tag);
        buf.extend_from_slice(&call_hash.to_be_bytes());
        buf.extend_from_slice(&seq.to_be_bytes());
        buf.extend_from_slice(opus);
        let bytes = Bytes::from(buf);

        let guard = self.shared.peers.lock().unwrap_or_else(|e| e.into_inner());
        for peer in peers {
            if let Some(entry) = guard.get(peer)
                && entry.conn.close_reason().is_none()
            {
                let _ = entry.conn.send_datagram(bytes.clone());
            }
        }
    }

    /// Sends an encoded H.264 Annex-B video frame to viewers over an ordered per-peer QUIC
    /// stream queue (one uni-stream per GOP: 0% out-of-order, 0% multi-second buffering).
    /// Returns `true` if any viewer dropped this frame due to congestion (caller should adapt/IDR).
    pub fn send_video_frame(
        &self,
        peers: &[[u8; 32]],
        call_hash: u32,
        frame_id: u32,
        keyframe: bool,
        ts_ms: u64,
        data: Bytes,
    ) -> bool {
        if peers.is_empty() || data.is_empty() || data.len() > MAX_VIDEO_FRAME {
            return false;
        }
        let targets: Vec<(tokio::sync::mpsc::Sender<VideoOutFrame>, Arc<AtomicBool>)> = {
            let guard = self.shared.peers.lock().unwrap_or_else(|e| e.into_inner());
            peers
                .iter()
                .filter_map(|p| {
                    let e = guard.get(p)?;
                    (e.conn.close_reason().is_none())
                        .then(|| (e.video_tx.clone(), e.video_need_kf.clone()))
                })
                .collect()
        };
        let mut dropped = false;
        for (tx, need_kf) in targets {
            // Once a P-frame was dropped, skip all remaining P-frames of the broken GOP so we
            // don't flood the link with undecodable frames before the next clean IDR.
            if !keyframe && need_kf.load(Ordering::Relaxed) {
                continue;
            }
            let frame = VideoOutFrame {
                call_hash,
                frame_id,
                keyframe,
                ts_ms,
                data: data.clone(),
            };
            match tx.try_send(frame) {
                Ok(()) => {
                    if keyframe {
                        need_kf.store(false, Ordering::Relaxed);
                    }
                }
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    need_kf.store(true, Ordering::Relaxed);
                    dropped = true;
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
            }
        }
        dropped
    }
}

impl Drop for PeerMesh {
    fn drop(&mut self) {
        self.endpoint.close(VarInt::from_u32(0), b"shutdown");
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_millis(200));
        }
    }
}

fn build_transport() -> TransportConfig {
    let mut transport = TransportConfig::default();
    transport.max_idle_timeout(Some(Duration::from_secs(15).try_into().unwrap()));
    // 1 s keepalive keeps NAT pinholes fresh and refreshes Quinn's live RTT even during silence.
    transport.keep_alive_interval(Some(Duration::from_secs(1)));
    transport.initial_rtt(Duration::from_millis(50));
    // BBR measures real link bandwidth instead of halving cwnd on every stray UDP loss
    // like Cubic does — eliminates bitrate collapse & macroblock soup during 3D motion.
    transport.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    transport.receive_window(VarInt::from_u32(16 * 1024 * 1024));
    transport.stream_receive_window(VarInt::from_u32(8 * 1024 * 1024));
    transport.send_window(16 * 1024 * 1024);
    transport.datagram_receive_buffer_size(Some(512 * 1024));
    transport.datagram_send_buffer_size(256 * 1024);
    transport
}

fn build_server_config(
    cert_der: rustls::pki_types::CertificateDer<'static>,
    key_der: rustls::pki_types::PrivateKeyDer<'static>,
) -> Result<ServerConfig> {
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .with_no_client_auth()
    .with_single_cert(vec![cert_der], key_der)?;
    tls.alpn_protocols = vec![b"duolink-mesh-1".to_vec()];
    let mut cfg = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    cfg.transport_config(Arc::new(build_transport()));
    Ok(cfg)
}

fn build_client_config(peer_fp: [u8; 32]) -> Result<ClientConfig> {
    let mut tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_protocol_versions(&[&rustls::version::TLS13])?
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(Pin(peer_fp)))
    .with_no_client_auth();
    tls.alpn_protocols = vec![b"duolink-mesh-1".to_vec()];
    let mut cfg = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
    cfg.transport_config(Arc::new(build_transport()));
    Ok(cfg)
}

/// Reads `len` bytes incrementally in <=64 KiB chunks so a spoofed 4-byte length
/// header cannot allocate megabytes of RAM before the peer actually sends data.
async fn read_bounded_exact(
    recv: &mut quinn::RecvStream,
    len: usize,
    max: usize,
) -> Option<Vec<u8>> {
    if len == 0 || len > max {
        return None;
    }
    let mut out = Vec::with_capacity(len.min(65536));
    let mut buf = [0u8; 65536];
    while out.len() < len {
        let need = (len - out.len()).min(buf.len());
        recv.read_exact(&mut buf[..need]).await.ok()?;
        out.extend_from_slice(&buf[..need]);
    }
    Some(out)
}

async fn handle_server_connection(
    shared: Arc<Shared>,
    conn: Connection,
    permit: tokio::sync::OwnedSemaphorePermit,
) {
    let hello_res = tokio::time::timeout(Duration::from_secs(4), async {
        let (send, mut recv) = conn.accept_bi().await.ok()?;
        let mut hello = [0u8; 64];
        recv.read_exact(&mut hello).await.ok()?;
        Some((send, hello))
    })
    .await;
    let Ok(Some((mut send, hello))) = hello_res else {
        conn.close(VarInt::from_u32(1), b"hello-timeout");
        return;
    };
    let peer_pub: [u8; 32] = hello[..32].try_into().unwrap();
    let proof: [u8; 32] = hello[32..64].try_into().unwrap();
    if peer_pub == shared.my_public {
        conn.close(VarInt::from_u32(1), b"self");
        return;
    }
    let allowed = shared
        .allowed_peers
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&peer_pub);
    if !allowed {
        conn.close(VarInt::from_u32(1), b"unauthorized");
        return;
    }
    let Some(expected) = shared.auth_proof(&peer_pub, &shared.cert_fp) else {
        conn.close(VarInt::from_u32(1), b"auth");
        return;
    };
    if !bool::from(expected.ct_eq(&proof)) {
        conn.close(VarInt::from_u32(1), b"auth");
        return;
    }
    let _ = send.write_all(&shared.my_public).await;
    let _ = send.finish();
    drop(permit);
    register_and_pump(shared, peer_pub, conn, false, None).await;
}

async fn handle_client_connection(
    shared: Arc<Shared>,
    conn: Connection,
    peer_pub: [u8; 32],
    peer_fp: [u8; 32],
) -> bool {
    let Some(proof) = shared.auth_proof(&peer_pub, &peer_fp) else {
        conn.close(VarInt::from_u32(1), b"auth");
        return false;
    };
    let Ok((mut send, mut recv)) = conn.open_bi().await else {
        conn.close(VarInt::from_u32(1), b"open-bi");
        return false;
    };
    let mut hello = [0u8; 64];
    hello[..32].copy_from_slice(&shared.my_public);
    hello[32..64].copy_from_slice(&proof);
    if send.write_all(&hello).await.is_err() {
        conn.close(VarInt::from_u32(1), b"hello-write");
        return false;
    }
    let _ = send.finish();
    let mut ack = [0u8; 32];
    if tokio::time::timeout(Duration::from_secs(4), recv.read_exact(&mut ack))
        .await
        .ok()
        .and_then(|r| r.ok())
        .is_none()
        || ack != peer_pub
    {
        conn.close(VarInt::from_u32(1), b"ack");
        return false;
    }
    tokio::spawn(register_and_pump(shared, peer_pub, conn, true, Some(peer_fp)));
    true
}

async fn register_and_pump(
    shared: Arc<Shared>,
    peer: [u8; 32],
    conn: Connection,
    is_client: bool,
    peer_fp: Option<[u8; 32]>,
) {
    let (video_tx, mut video_rx) = tokio::sync::mpsc::channel::<VideoOutFrame>(VIDEO_QUEUE_CAP);
    let video_need_kf = Arc::new(AtomicBool::new(false));
    let accepted = {
        let mut peers = shared.peers.lock().unwrap_or_else(|e| e.into_inner());
        let simultaneous_race = peers.get(&peer).is_some_and(|prev| {
            prev.conn.close_reason().is_none()
                && prev.conn.stable_id() != conn.stable_id()
                && prev.connected_at.elapsed() < Duration::from_secs(4)
                && prev.is_client != is_client
                && (prev.peer_fp.is_none() || peer_fp.is_none() || prev.peer_fp == peer_fp)
        });
        if simultaneous_race {
            // Deterministic tie-breaker ONLY for genuine simultaneous bidirectional connects:
            // the lexicographically larger public key's client connection wins.
            let prev = peers.get(&peer).unwrap();
            let new_wins = (shared.my_public > peer) == is_client;
            let prev_wins = (shared.my_public > peer) == prev.is_client;
            if prev_wins || !new_wins {
                conn.close(VarInt::from_u32(0), b"duplicate");
                false
            } else {
                let old = peers.insert(
                    peer,
                    PeerEntry {
                        conn: conn.clone(),
                        is_client,
                        connected_at: Instant::now(),
                        peer_fp,
                        video_tx,
                        video_need_kf: video_need_kf.clone(),
                    },
                );
                if let Some(prev) = old {
                    prev.conn.close(VarInt::from_u32(0), b"replaced");
                }
                true
            }
        } else {
            // Always accept a fresh reconnect (peer restarted or NAT port changed).
            let old = peers.insert(
                peer,
                PeerEntry {
                    conn: conn.clone(),
                    is_client,
                    connected_at: Instant::now(),
                    peer_fp,
                    video_tx,
                    video_need_kf: video_need_kf.clone(),
                },
            );
            if let Some(prev) = old
                && prev.conn.close_reason().is_none()
                && prev.conn.stable_id() != conn.stable_id()
            {
                prev.conn.close(VarInt::from_u32(0), b"replaced");
            }
            true
        }
    };
    if !accepted {
        return;
    }
    // Always notify upper layers when a new authenticated link becomes active so
    // an ongoing call immediately re-sends CallJoin on the fresh QUIC connection.
    shared.emit(MeshEvent::PeerConnected(peer));

    let s_bi = shared.clone();
    let c_bi = conn.clone();
    let bi_task = tokio::spawn(async move {
        while let Ok((_, mut recv)) = c_bi.accept_bi().await {
            let s = s_bi.clone();
            tokio::spawn(async move {
                let mut len_buf = [0u8; 4];
                if recv.read_exact(&mut len_buf).await.is_err() {
                    return;
                }
                let len = u32::from_be_bytes(len_buf) as usize;
                let Some(body) = read_bounded_exact(&mut recv, len, MAX_CONTROL_FRAME).await else {
                    return;
                };
                if let Ok(packet) = serde_json::from_slice::<MeshPacket>(&body) {
                    // Handle 1-hop Peer-Relay forwarding transparently (only between authenticated peers).
                    if let MeshPacket::Relay { ref to, .. } = packet
                        && let Ok(to_vec) = URL_SAFE_NO_PAD.decode(to)
                        && let Ok(to_key) = <[u8; 32]>::try_from(to_vec.as_slice())
                        && to_key != s.my_public
                    {
                        let target = s
                            .peers
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&to_key)
                            .filter(|e| e.conn.close_reason().is_none())
                            .map(|e| e.conn.clone());
                        if let Some(target_conn) = target
                            && let Ok((mut send, _)) = target_conn.open_bi().await
                        {
                            let _ = send.write_all(&len_buf).await;
                            let _ = send.write_all(&body).await;
                            let _ = send.finish();
                        }
                        return;
                    }
                    s.emit(MeshEvent::Packet { from: peer, packet });
                }
            });
        }
    });

    let s_dg = shared.clone();
    let c_dg = conn.clone();
    let dg_task = tokio::spawn(async move {
        while let Ok(datagram) = c_dg.read_datagram().await {
            if datagram.len() <= 9 {
                continue;
            }
            let tag = datagram[0];
            if tag != TAG_VOICE && tag != TAG_SCREEN_AUDIO {
                continue;
            }
            let call_hash = u32::from_be_bytes(datagram[1..5].try_into().unwrap());
            let seq = u32::from_be_bytes(datagram[5..9].try_into().unwrap());
            let sink = s_dg
                .voice_sink
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(sink) = sink {
                sink(peer, tag == TAG_SCREEN_AUDIO, call_hash, seq, &datagram[9..]);
            }
        }
    });

    let c_vid = conn.clone();
    let nk_vid = video_need_kf.clone();
    let vid_send_task = tokio::spawn(async move {
        let mut cur_stream: Option<quinn::SendStream> = None;
        while let Some(frame) = video_rx.recv().await {
            // Start each GOP on a fresh QUIC uni-stream: guarantees 100% strict in-order
            // delivery within a GOP while avoiding head-of-line blocking from stale GOPs.
            if frame.keyframe
                && let Some(mut old) = cur_stream.take()
            {
                let _ = old.finish();
            }
            if cur_stream.is_none() {
                if !frame.keyframe {
                    nk_vid.store(true, Ordering::Relaxed);
                    continue;
                }
                match tokio::time::timeout(Duration::from_millis(1200), c_vid.open_uni()).await {
                    Ok(Ok(s)) => cur_stream = Some(s),
                    _ => {
                        nk_vid.store(true, Ordering::Relaxed);
                        continue;
                    }
                }
            }
            let mut header = [0u8; 22];
            header[0] = TAG_VIDEO_STREAM;
            header[1..5].copy_from_slice(&frame.call_hash.to_be_bytes());
            header[5..9].copy_from_slice(&frame.frame_id.to_be_bytes());
            header[9] = if frame.keyframe { 1 } else { 0 };
            header[10..18].copy_from_slice(&frame.ts_ms.to_be_bytes());
            header[18..22].copy_from_slice(&(frame.data.len() as u32).to_be_bytes());

            let stream = cur_stream.as_mut().unwrap();
            let write_res = tokio::time::timeout(Duration::from_millis(1200), async {
                stream.write_all(&header).await?;
                stream.write_all(&frame.data).await
            })
            .await;
            if !matches!(write_res, Ok(Ok(()))) {
                if let Some(mut bad) = cur_stream.take() {
                    let _ = bad.reset(VarInt::from_u32(0));
                }
                nk_vid.store(true, Ordering::Relaxed);
            }
        }
        if let Some(mut old) = cur_stream.take() {
            let _ = old.finish();
        }
    });

    let s_uni = shared.clone();
    let c_uni = conn.clone();
    let latest_gop = Arc::new(AtomicU64::new(0));
    let uni_task = tokio::spawn(async move {
        while let Ok(mut recv) = c_uni.accept_uni().await {
            let s = s_uni.clone();
            let gop_counter = latest_gop.clone();
            tokio::spawn(async move {
                let mut stream_gop: Option<u64> = None;
                loop {
                    let mut hdr = [0u8; 22];
                    if recv.read_exact(&mut hdr).await.is_err() || hdr[0] != TAG_VIDEO_STREAM {
                        break;
                    }
                    let call_hash = u32::from_be_bytes(hdr[1..5].try_into().unwrap());
                    let frame_id = u32::from_be_bytes(hdr[5..9].try_into().unwrap());
                    let keyframe = (hdr[9] & 1) != 0;
                    let ts_ms = u64::from_be_bytes(hdr[10..18].try_into().unwrap());
                    let len = u32::from_be_bytes(hdr[18..22].try_into().unwrap()) as usize;
                    let Some(data) = read_bounded_exact(&mut recv, len, MAX_VIDEO_FRAME).await
                    else {
                        break;
                    };
                    if keyframe {
                        let g = gop_counter.fetch_add(1, Ordering::AcqRel) + 1;
                        stream_gop = Some(g);
                    } else if stream_gop.is_none() {
                        // Drop orphaned delta frames before an IDR on this stream.
                        continue;
                    }
                    if let Some(my_gop) = stream_gop
                        && my_gop < gop_counter.load(Ordering::Acquire)
                    {
                        // A newer GOP has already started; drop superseded frames.
                        break;
                    }
                    let sink = s
                        .video_sink
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    if let Some(sink) = sink {
                        sink(peer, call_hash, frame_id, keyframe, ts_ms, Bytes::from(data));
                    }
                }
            });
        }
    });

    conn.closed().await;
    bi_task.abort();
    dg_task.abort();
    vid_send_task.abort();
    uni_task.abort();

    let removed = {
        let mut peers = shared.peers.lock().unwrap_or_else(|e| e.into_inner());
        if peers
            .get(&peer)
            .is_some_and(|entry| entry.conn.stable_id() == conn.stable_id())
        {
            peers.remove(&peer);
            true
        } else {
            false
        }
    };
    if removed {
        shared.emit(MeshEvent::PeerDisconnected(peer));
    }
}

pub fn call_id_hash(call_id: &str) -> u32 {
    let h = Sha256::digest(call_id.as_bytes());
    u32::from_be_bytes(h[..4].try_into().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::OsRng;
    use std::thread;

    #[test]
    fn two_peers_authenticate_exchange_chat_voice_and_video() {
        let s1 = StaticSecret::random_from_rng(OsRng);
        let p1 = PublicKey::from(&s1).to_bytes();
        let s2 = StaticSecret::random_from_rng(OsRng);
        let p2 = PublicKey::from(&s2).to_bytes();

        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let m1 = PeerMesh::start(s1.to_bytes(), p1, wake.clone()).unwrap();
        let m2 = PeerMesh::start(s2.to_bytes(), p2, wake).unwrap();
        m1.set_allowed_peers([p2].into());
        m2.set_allowed_peers([p1].into());

        let voice_got = Arc::new(Mutex::new(Vec::<u8>::new()));
        let v_clone = voice_got.clone();
        m2.set_voice_sink(Some(Arc::new(move |from, is_screen, _hash, seq, data| {
            if from == p1 && !is_screen && seq == 7 {
                *v_clone.lock().unwrap() = data.to_vec();
            }
        })));

        let video_got = Arc::new(Mutex::new(Vec::<u8>::new()));
        let vid_clone = video_got.clone();
        m2.set_video_sink(Some(Arc::new(move |from, _hash, fid, kf, _ts, data| {
            if from == p1 && fid == 42 && kf {
                *vid_clone.lock().unwrap() = data.to_vec();
            }
        })));

        let (addrs2, fp2) = m2.local_candidates();
        m1.connect(p2, addrs2, fp2);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !m1.is_online(&p2) || !m2.is_online(&p1) {
            assert!(std::time::Instant::now() < deadline, "mesh peers did not connect");
            thread::sleep(Duration::from_millis(20));
        }

        assert!(m1.send_packet(
            p2,
            MeshPacket::Chat {
                id: "msg-1".into(),
                chat_id: "dm:test".into(),
                body: "привет".into(),
                ts: 123,
                reply_to: None,
            }
        ));
        m1.send_voice(&[p2], 99, 7, b"opus-frame");
        m1.send_video_frame(&[p2], 99, 42, true, 1000, Bytes::from_static(b"\x00\x00\x00\x01h264"));

        let mut got_chat = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while std::time::Instant::now() < deadline {
            for ev in m2.drain_events() {
                if let MeshEvent::Packet {
                    from,
                    packet: MeshPacket::Chat { body, .. },
                } = ev
                {
                    assert_eq!(from, p1);
                    assert_eq!(body, "привет");
                    got_chat = true;
                }
            }
            if got_chat
                && voice_got.lock().unwrap().as_slice() == b"opus-frame"
                && video_got.lock().unwrap().as_slice() == b"\x00\x00\x00\x01h264"
            {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(got_chat, "chat packet not delivered");
        assert_eq!(voice_got.lock().unwrap().as_slice(), b"opus-frame");
        assert_eq!(video_got.lock().unwrap().as_slice(), b"\x00\x00\x00\x01h264");
    }
}

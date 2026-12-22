//! Unified P2P QUIC mesh for direct chats, gossip sync, file transfers,
//! voice datagrams, 1080p60 screen-share frames, and 1-hop Peer-Relay.

use std::{
    collections::{HashMap, HashSet},
    net::{SocketAddr, SocketAddrV4, UdpSocket as StdUdpSocket},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    time::{Duration, Instant},
};

use anyhow::Result;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use quinn::{
    ClientConfig, Connection, Endpoint, EndpointConfig, ServerConfig, TransportConfig, VarInt,
    crypto::rustls::{QuicClientConfig, QuicServerConfig},
};
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use x25519_dalek::{PublicKey, StaticSecret};

use crate::protocol::Pin;

const MAX_CONTROL_FRAME: usize = 24 * 1024 * 1024;
const MAX_VIDEO_FRAME: usize = 4 * 1024 * 1024;
const MAX_PEER_RELAY_FRAME: usize = 512 * 1024;
const MAX_CLOUD_CTRL_FRAME: usize = 60 * 1024;
const CLOUD_VIDEO_CHUNK_MAX: usize = 44_000;
const CLOUD_VIDEO_MAX_CHUNKS: usize = 16;
const CLOUD_VIDEO_QUEUE_CAP: usize = 16;
const RELAY_PEER_TTL: Duration = Duration::from_secs(12);
const PEER_RELAY_HOLD: Duration = Duration::from_secs(6);
const MAX_RELAY_PROBE_HELPERS: usize = 4;
/// Tight per-peer video queue: enough headroom for 60 FPS IDR bursts while bounding latency.
const VIDEO_QUEUE_CAP: usize = 12;

/// Result of queueing a video frame across active viewers.
#[derive(Clone, Copy, Debug, Default)]
pub struct VideoSendStatus {
    /// True if at least one viewer dropped this frame due to a full queue.
    pub dropped: bool,
    /// True if at least one viewer's queue is under pressure (>= 50% full) or awaiting a keyframe.
    pub congested: bool,
    /// True if every active viewer currently relies on Tier-3 Cloud WSS fallback.
    pub cloud_only: bool,
}

const TAG_VOICE: u8 = 0x01;
const TAG_SCREEN_AUDIO: u8 = 0x02;
const TAG_RELAY_VOICE_OUT: u8 = 0x04;
const TAG_RELAY_VOICE_IN: u8 = 0x05;
const TAG_VIDEO_STREAM: u8 = 0x10;
const TAG_RELAY_VIDEO_OUT: u8 = 0x11;
const TAG_RELAY_VIDEO_IN: u8 = 0x12;
const TAG_CLOUD_VIDEO: u8 = 0x13;

const CLOUD_KIND_CTRL: u8 = 0x01;
const CLOUD_KIND_VOICE: u8 = 0x02;
const CLOUD_RTT_NONE: u32 = u32::MAX;

fn derive_relay_key(my_secret: &[u8; 32], peer_pub: &[u8; 32]) -> Option<LessSafeKey> {
    let secret = StaticSecret::from(*my_secret);
    let shared = secret.diffie_hellman(&PublicKey::from(*peer_pub));
    if !shared.was_contributory() {
        return None;
    }
    let mut h = Sha256::new();
    h.update(b"duolink/relay-aead/v1");
    h.update(shared.as_bytes());
    let key_bytes: [u8; 32] = h.finalize().into();
    let unbound = UnboundKey::new(&AES_256_GCM, &key_bytes).ok()?;
    Some(LessSafeKey::new(unbound))
}

/// Pairwise E2E encryption (`X25519 + AES-256-GCM`) for 1-hop Peer Relay and Cloud WSS Relay.
/// Neither intermediate peers nor the cloud relay can read control packets or Opus voice frames.
pub(crate) fn relay_seal(my_secret: &[u8; 32], peer_pub: &[u8; 32], plain: &[u8]) -> Option<Vec<u8>> {
    let key = derive_relay_key(my_secret, peer_pub)?;
    let nonce_bytes: [u8; 12] = rand::random();
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let mut out = Vec::with_capacity(12 + plain.len() + 16);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(plain);
    let tag = key.seal_in_place_separate_tag(nonce, Aad::empty(), &mut out[12..]).ok()?;
    out.extend_from_slice(tag.as_ref());
    Some(out)
}

pub(crate) fn relay_open(my_secret: &[u8; 32], peer_pub: &[u8; 32], sealed: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < 12 + 16 {
        return None;
    }
    let key = derive_relay_key(my_secret, peer_pub)?;
    let nonce_bytes: [u8; 12] = sealed[..12].try_into().ok()?;
    let nonce = Nonce::assume_unique_for_key(nonce_bytes);
    let mut buf = sealed[12..].to_vec();
    let plain_len = key.open_in_place(nonce, Aad::empty(), &mut buf).ok()?.len();
    buf.truncate(plain_len);
    Some(buf)
}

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
        #[serde(default)]
        seq: u64,
    },
    CallLeave {
        call_id: String,
        #[serde(default)]
        seq: u64,
    },
    CallState {
        call_id: String,
        muted: bool,
        deafened: bool,
        sharing: bool,
        #[serde(default)]
        seq: u64,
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
        #[serde(default)]
        seq: u64,
        #[serde(default)]
        elapsed_secs: Option<u64>,
    },
    /// Active pull query asking server members to immediately reply with their
    /// ground-truth `VoicePresence` (either current channel or `None`), eliminating
    /// empty-channel blind spots and stale ghosts on launch/reconnect/server switch.
    VoiceSyncReq {
        server_id: String,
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
    CloudEvent { topic: String, time: u64, message: String },
    CloudStatus(bool),
}

enum CloudOut {
    Binary(Vec<u8>),
    Text(String),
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

struct RelayVideoOutFrame {
    dest: [u8; 32],
    keyframe: bool,
    sealed: Bytes,
}

struct CloudVideoReasm {
    call_hash: u32,
    frame_id: u32,
    keyframe: bool,
    ts_ms: u64,
    total: u8,
    received: u8,
    chunks: Vec<Option<Vec<u8>>>,
}

struct PeerEntry {
    conn: Connection,
    is_client: bool,
    connected_at: Instant,
    peer_fp: Option<[u8; 32]>,
    video_tx: tokio::sync::mpsc::Sender<VideoOutFrame>,
    video_need_kf: Arc<AtomicBool>,
    relay_video_tx: tokio::sync::mpsc::Sender<RelayVideoOutFrame>,
    relay_video_need_kf: Arc<Mutex<HashMap<[u8; 32], bool>>>,
}

struct DialSlot {
    seq: u64,
    peer_fp: [u8; 32],
    addrs: Vec<SocketAddr>,
    abort: tokio::task::AbortHandle,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RelayRoute {
    Peer([u8; 32]),
    Cloud,
}

struct Shared {
    my_secret: [u8; 32],
    my_public: [u8; 32],
    cert_fp: [u8; 32],
    peers: Mutex<HashMap<[u8; 32], PeerEntry>>,
    allowed_peers: RwLock<HashSet<[u8; 32]>>,
    relay_helpers: Mutex<HashMap<[u8; 32], Vec<[u8; 32]>>>,
    relayed_peers: Mutex<HashMap<[u8; 32], (RelayRoute, Instant)>>,
    cloud_url: Mutex<Option<String>>,
    cloud_connected: AtomicBool,
    cloud_rtt_ms: AtomicU32,
    cloud_tx: Mutex<Option<tokio::sync::mpsc::Sender<CloudOut>>>,
    cloud_video_tx: Mutex<Option<tokio::sync::mpsc::Sender<Vec<u8>>>>,
    cloud_video_need_kf: Mutex<HashMap<[u8; 32], bool>>,
    cloud_video_rx: Mutex<HashMap<[u8; 32], CloudVideoReasm>>,
    cloud_topics: Mutex<Vec<String>>,
    cloud_task: Mutex<Option<tokio::task::AbortHandle>>,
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

    fn note_relayed(&self, peer: [u8; 32], route: RelayRoute) {
        let mut map = self
            .relayed_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if route == RelayRoute::Cloud
            && let Some((RelayRoute::Peer(h), ts)) = map.get(&peer).copied()
            && ts.elapsed() < PEER_RELAY_HOLD
            && self.direct_conn(&h).is_some()
        {
            // Never let a stray delayed Cloud WSS packet downgrade an active, proven 1-hop P2P relay.
            return;
        }
        map.insert(peer, (route, Instant::now()));
    }

    fn learned_relay_route(&self, peer: &[u8; 32]) -> Option<RelayRoute> {
        self.relayed_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(peer)
            .filter(|(_, ts)| ts.elapsed() < RELAY_PEER_TTL)
            .map(|(route, _)| *route)
    }

    fn direct_conn(&self, peer: &[u8; 32]) -> Option<Connection> {
        self.peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(peer)
            .filter(|e| e.conn.close_reason().is_none())
            .map(|e| e.conn.clone())
    }

    fn is_allowed(&self, peer: &[u8; 32]) -> bool {
        self.allowed_peers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .contains(peer)
    }

    fn pick_relay_helper_key(&self, target: &[u8; 32]) -> Option<[u8; 32]> {
        let helpers = self
            .relay_helpers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(target)
            .cloned()?;
        let peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        for h in helpers {
            if h == *target || h == self.my_public {
                continue;
            }
            if let Some(entry) = peers.get(&h)
                && entry.conn.close_reason().is_none()
            {
                return Some(h);
            }
        }
        None
    }

    fn pick_relay_helpers(&self, target: &[u8; 32], max: usize) -> Vec<Connection> {
        let Some(helpers) = self
            .relay_helpers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(target)
            .cloned()
        else {
            return Vec::new();
        };
        let peers = self.peers.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        for h in helpers {
            if h == *target || h == self.my_public {
                continue;
            }
            if let Some(entry) = peers.get(&h)
                && entry.conn.close_reason().is_none()
            {
                out.push(entry.conn.clone());
                if out.len() >= max {
                    break;
                }
            }
        }
        out
    }

    fn pick_relay_helper(&self, target: &[u8; 32]) -> Option<Connection> {
        let key = self.pick_relay_helper_key(target)?;
        self.direct_conn(&key)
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
            relay_helpers: Mutex::new(HashMap::new()),
            relayed_peers: Mutex::new(HashMap::new()),
            cloud_url: Mutex::new(None),
            cloud_connected: AtomicBool::new(false),
            cloud_rtt_ms: AtomicU32::new(CLOUD_RTT_NONE),
            cloud_tx: Mutex::new(None),
            cloud_video_tx: Mutex::new(None),
            cloud_video_need_kf: Mutex::new(HashMap::new()),
            cloud_video_rx: Mutex::new(HashMap::new()),
            cloud_topics: Mutex::new(Vec::new()),
            cloud_task: Mutex::new(None),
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

    /// Configures candidate 1-hop relay helpers per target peer (e.g. mutual members of
    /// shared groups/servers). Direct QUIC P2P is always tried first; helpers are only used
    /// when a direct UDP path to `target` is unavailable.
    pub fn set_relay_helpers(&self, helpers: HashMap<[u8; 32], Vec<[u8; 32]>>) {
        *self
            .shared
            .relay_helpers
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = helpers;
    }

    pub fn is_cloud_connected(&self) -> bool {
        self.shared.cloud_connected.load(Ordering::Relaxed)
    }

    pub fn has_relay_path(&self, peer: &[u8; 32]) -> bool {
        self.shared.pick_relay_helper(peer).is_some() || self.is_cloud_connected()
    }

    /// Connects (or disconnects if `None`) the persistent DuoLink Cloud WebSocket for
    /// 50ms push delivery + zero-knowledge E2E voice/control fallback relay.
    pub fn set_cloud_url(&self, url: Option<String>) {
        let clean = url
            .as_deref()
            .map(str::trim)
            .map(|s| s.trim_end_matches('/').to_owned())
            .filter(|s| s.starts_with("https://") || s.starts_with("http://"));
        {
            let mut cur = self.shared.cloud_url.lock().unwrap_or_else(|e| e.into_inner());
            if *cur == clean {
                return;
            }
            *cur = clean.clone();
        }
        if let Some(prev) = self
            .shared
            .cloud_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            prev.abort();
        }
        *self.shared.cloud_tx.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if self.shared.cloud_connected.swap(false, Ordering::Relaxed) {
            self.shared.emit(MeshEvent::CloudStatus(false));
        }

        let Some(base) = clean else { return };
        let my_b64 = URL_SAFE_NO_PAD.encode(self.shared.my_public);
        let Some(ws_url) = crate::infra::cloud_ws_url(&base, &my_b64) else {
            return;
        };
        let Some(rt) = &self.runtime else { return };
        let shared = self.shared.clone();
        let handle = rt.spawn(run_cloud_ws_loop(shared, ws_url));
        *self.shared.cloud_task.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(handle.abort_handle());
    }

    /// Subscribes the Cloud WebSocket to inbox & server topics for instant push notifications.
    pub fn set_cloud_topics(&self, mut topics: Vec<String>) {
        topics.sort();
        topics.dedup();
        topics.truncate(64);
        {
            let mut cur = self.shared.cloud_topics.lock().unwrap_or_else(|e| e.into_inner());
            if *cur == topics {
                return;
            }
            *cur = topics.clone();
        }
        if let Some(tx) = self
            .shared
            .cloud_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            && let Ok(txt) = serde_json::to_string(&serde_json::json!({ "t": "sub", "topics": topics }))
        {
            let _ = tx.try_send(CloudOut::Text(txt));
        }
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

    pub fn is_direct(&self, peer: &[u8; 32]) -> bool {
        self.shared
            .peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(peer)
            .is_some_and(|entry| entry.conn.close_reason().is_none())
    }

    pub fn is_relayed(&self, peer: &[u8; 32]) -> bool {
        if self.is_direct(peer) {
            return false;
        }
        self.shared
            .relayed_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(peer)
            .is_some_and(|(_, ts)| ts.elapsed() < RELAY_PEER_TTL)
    }

    pub fn is_online(&self, peer: &[u8; 32]) -> bool {
        self.is_direct(peer) || self.is_relayed(peer)
    }

    pub fn online_peers(&self) -> HashSet<[u8; 32]> {
        let mut set: HashSet<[u8; 32]> = self
            .shared
            .peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(_, entry)| entry.conn.close_reason().is_none())
            .map(|(k, _)| *k)
            .collect();
        let relayed = self.shared.relayed_peers.lock().unwrap_or_else(|e| e.into_inner());
        for (k, (_, ts)) in relayed.iter() {
            if ts.elapsed() < RELAY_PEER_TTL {
                set.insert(*k);
            }
        }
        set
    }

    pub fn cloud_rtt_ms(&self) -> Option<f64> {
        if !self.is_cloud_connected() {
            return None;
        }
        let ms = self.shared.cloud_rtt_ms.load(Ordering::Relaxed);
        (ms != CLOUD_RTT_NONE).then_some(ms as f64)
    }

    pub fn voice_delivery(&self, peer: &[u8; 32]) -> Option<(u64, u64)> {
        if let Some(conn) = self.shared.direct_conn(peer) {
            let path = conn.stats().path;
            return Some((path.sent_packets, path.lost_packets));
        }
        if let Some(RelayRoute::Peer(h)) = self.shared.learned_relay_route(peer)
            && let Some(conn) = self.shared.direct_conn(&h)
        {
            let path = conn.stats().path;
            return Some((path.sent_packets, path.lost_packets));
        }
        None
    }

    pub fn peer_rtt_ms(&self, peer: &[u8; 32]) -> Option<f64> {
        if let Some(conn) = self.shared.direct_conn(peer) {
            return Some(conn.rtt().as_secs_f64() * 1000.0);
        }
        match self.shared.learned_relay_route(peer) {
            Some(RelayRoute::Peer(h)) => {
                self.shared
                    .direct_conn(&h)
                    .map(|c| c.rtt().as_secs_f64() * 2000.0)
                    .or_else(|| self.cloud_rtt_ms())
            }
            Some(RelayRoute::Cloud) => self.cloud_rtt_ms(),
            None => None,
        }
    }

    /// Closes and removes any active P2P connection and relay state for `peer` (e.g. when unfriended).
    pub fn disconnect(&self, peer: &[u8; 32]) {
        self.shared
            .relayed_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(peer);
        self.shared
            .allowed_peers
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(peer);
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
                // Race network paths, but let just one of them complete the
                // application handshake. A second hello would replace the live
                // connection on the receiver and discard its in-flight messages.
                let connected = Arc::new(tokio::sync::Mutex::new(false));
                let mut tasks = tokio::task::JoinSet::new();
                for addr in parsed_for_task {
                    let ep = ep.clone();
                    let shared = shared.clone();
                    let cfg = client_cfg.clone();
                    let connected = connected.clone();
                    tasks.spawn(async move {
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
                            {
                                let mut won = connected.lock().await;
                                if *won || shared.direct_conn(&peer).is_some() {
                                    conn.close(VarInt::from_u32(0), b"duplicate");
                                    return;
                                }
                                if handle_client_connection(shared.clone(), conn, peer, peer_fp).await {
                                    *won = true;
                                    return;
                                }
                            }
                            if attempt < 2 {
                                tokio::time::sleep(Duration::from_millis(500)).await;
                            }
                        }
                    });
                }
                // Dropping the set cancels remaining candidates, including when
                // an updated list of addresses supersedes this dial.
                while tasks.join_next().await.is_some() {
                    if *connected.lock().await {
                        break;
                    }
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

    /// Sends a control/chat/file/call packet using the 3-tier hybrid transport:
    /// 1. Direct P2P QUIC link (Priority #1, always preferred).
    /// 2. 1-hop E2E Peer Relay through an online mutual peer (Fallback #1, 0 RUB).
    /// 3. Zero-knowledge E2E Cloud WebSocket Relay over HTTPS/443 (Fallback #2).
    ///
    /// Returns `true` if queued over any available transport.
    pub fn send_packet(&self, peer: [u8; 32], packet: MeshPacket) -> bool {
        let Some(rt) = &self.runtime else { return false };
        let Ok(payload) = serde_json::to_vec(&packet) else {
            return false;
        };
        if payload.len() > MAX_CONTROL_FRAME {
            return false;
        }

        // Tier 1: Direct P2P QUIC connection (Priority #1)
        let direct_conn = {
            let peers = self.shared.peers.lock().unwrap_or_else(|e| e.into_inner());
            peers
                .get(&peer)
                .filter(|e| e.conn.close_reason().is_none())
                .map(|e| e.conn.clone())
        };
        if let Some(conn) = direct_conn {
            spawn_bi_send(rt, conn, payload);
            return true;
        }

        if matches!(packet, MeshPacket::Relay { .. }) {
            return false;
        }
        let Some(sealed) = relay_seal(&self.shared.my_secret, &peer, &payload) else {
            return false;
        };

        let learned = self.shared.learned_relay_route(&peer);
        let send_via_helper = |helper_conn: Connection| -> bool {
            if payload.len() > MAX_PEER_RELAY_FRAME {
                return false;
            }
            let wrapped = MeshPacket::Relay {
                to: URL_SAFE_NO_PAD.encode(peer),
                from: URL_SAFE_NO_PAD.encode(self.shared.my_public),
                payload: URL_SAFE_NO_PAD.encode(&sealed),
            };
            if let Ok(wrapped_bytes) = serde_json::to_vec(&wrapped) {
                spawn_bi_send(rt, helper_conn, wrapped_bytes);
                return true;
            }
            false
        };
        let send_via_cloud = || -> bool {
            if payload.len() > MAX_CLOUD_CTRL_FRAME {
                return false;
            }
            if let Some(tx) = self
                .shared
                .cloud_tx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
            {
                let mut frame = Vec::with_capacity(1 + 32 + sealed.len());
                frame.push(CLOUD_KIND_CTRL);
                frame.extend_from_slice(&peer);
                frame.extend_from_slice(&sealed);
                return tx.try_send(CloudOut::Binary(frame)).is_ok();
            }
            false
        };

        // Route selection avoids 1-hop helper blackholes:
        // - Proven Peer(h): use proven helper h; if h went offline, probe remaining helpers + Cloud.
        // - Proven Cloud: send via Cloud WSS, and for call/voice/screen control packets ALSO probe
        //   all online mutual helpers (up to 4) so traffic automatically upgrades off Cloudflare
        //   onto a working 1-hop P2P relay without blackholing on a single disconnected helper.
        // - Unknown (cold start): probe up to 4 online helpers AND Cloud so the first reply
        //   locks onto whichever path actually reaches `peer`.
        let want_peer_upgrade = matches!(
            packet,
            MeshPacket::CallJoin { .. }
                | MeshPacket::CallState { .. }
                | MeshPacket::VoicePresence { .. }
                | MeshPacket::ScreenStart { .. }
                | MeshPacket::ScreenKeyframeReq { .. }
        );
        let probe_helpers = || -> bool {
            let mut sent = false;
            for conn in self.shared.pick_relay_helpers(&peer, MAX_RELAY_PROBE_HELPERS) {
                if send_via_helper(conn) {
                    sent = true;
                }
            }
            sent
        };
        match learned {
            Some(RelayRoute::Peer(h)) => {
                if let Some(conn) = self.shared.direct_conn(&h)
                    && send_via_helper(conn)
                {
                    return true;
                }
                let via_other = probe_helpers();
                let via_cloud = send_via_cloud();
                via_other || via_cloud
            }
            Some(RelayRoute::Cloud) => {
                let via_cloud = send_via_cloud();
                let via_helper = if want_peer_upgrade || !via_cloud {
                    probe_helpers()
                } else {
                    false
                };
                via_cloud || via_helper
            }
            None => {
                let via_helper = probe_helpers();
                let via_cloud = send_via_cloud();
                via_helper || via_cloud
            }
        }
    }

    /// Sends a 20 ms Opus voice packet as an unreliable QUIC datagram to all call peers,
    /// falling back transparently to 1-hop E2E Peer Relay or E2E Cloud WSS Relay when direct UDP is absent.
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

        let mut need_fallback: Vec<[u8; 32]> = Vec::new();
        {
            let guard = self.shared.peers.lock().unwrap_or_else(|e| e.into_inner());
            for peer in peers {
                if let Some(entry) = guard.get(peer)
                    && entry.conn.close_reason().is_none()
                {
                    let _ = entry.conn.send_datagram(bytes.clone());
                } else if tag == TAG_VOICE || tag == TAG_SCREEN_AUDIO {
                    need_fallback.push(*peer);
                }
            }
        }

        if need_fallback.is_empty() {
            return;
        }

        let cloud_tx = self
            .shared
            .cloud_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        for peer in need_fallback {
            let Some(sealed) = relay_seal(&self.shared.my_secret, &peer, &bytes) else {
                continue;
            };
            let send_peer_dg = |helper: Connection| {
                let mut dg = Vec::with_capacity(1 + 32 + sealed.len());
                dg.push(TAG_RELAY_VOICE_OUT);
                dg.extend_from_slice(&peer);
                dg.extend_from_slice(&sealed);
                let _ = helper.send_datagram(Bytes::from(dg));
            };
            let send_cloud_dg = || -> bool {
                if let Some(ref tx) = cloud_tx {
                    let mut frame = Vec::with_capacity(1 + 32 + sealed.len());
                    frame.push(CLOUD_KIND_VOICE);
                    frame.extend_from_slice(&peer);
                    frame.extend_from_slice(&sealed);
                    return tx.try_send(CloudOut::Binary(frame)).is_ok();
                }
                false
            };
            let probe_peer_dgs = || {
                for helper in self.shared.pick_relay_helpers(&peer, MAX_RELAY_PROBE_HELPERS) {
                    send_peer_dg(helper);
                }
            };
            match self.shared.learned_relay_route(&peer) {
                Some(RelayRoute::Peer(h)) => {
                    if let Some(helper) = self.shared.direct_conn(&h) {
                        send_peer_dg(helper);
                    } else {
                        probe_peer_dgs();
                        let _ = send_cloud_dg();
                    }
                }
                Some(RelayRoute::Cloud) => {
                    let cloud_ok = send_cloud_dg();
                    // Periodically probe all online mutual helpers (every 0.5 s = 25 frames, or
                    // immediately if Cloud is unavailable) so voice automatically escapes a
                    // TSPU-throttled Cloud WSS socket onto any working 1-hop P2P relay.
                    if !cloud_ok || (tag == TAG_VOICE && seq % 25 == 0) {
                        probe_peer_dgs();
                    }
                }
                None => {
                    // Cold start before first incoming relayed frame: send over Cloud WSS
                    // and all online mutual helpers (up to 4) so audio never blackholes on a
                    // single helper that lacks a direct link to `peer`.
                    probe_peer_dgs();
                    let _ = send_cloud_dg();
                }
            }
        }
    }

    /// Sends an encoded H.264 Annex-B video frame to viewers over an ordered per-peer QUIC
    /// stream queue (one uni-stream per GOP: 0% out-of-order, 0% multi-second buffering),
    /// transparently falling back to 1-hop E2E Peer Relay when two viewers lack direct QUIC.
    /// Returns congestion/drop signals so the encoder can adapt smoothly while keeping crispness.
    pub fn send_video_frame(
        &self,
        peers: &[[u8; 32]],
        call_hash: u32,
        frame_id: u32,
        keyframe: bool,
        ts_ms: u64,
        data: Bytes,
    ) -> VideoSendStatus {
        if peers.is_empty() || data.is_empty() || data.len() > MAX_VIDEO_FRAME {
            return VideoSendStatus::default();
        }
        let mut direct_targets: Vec<(tokio::sync::mpsc::Sender<VideoOutFrame>, Arc<AtomicBool>)> =
            Vec::new();
        let mut need_relay: Vec<[u8; 32]> = Vec::new();
        {
            let guard = self.shared.peers.lock().unwrap_or_else(|e| e.into_inner());
            for p in peers {
                if let Some(e) = guard.get(p)
                    && e.conn.close_reason().is_none()
                {
                    direct_targets.push((e.video_tx.clone(), e.video_need_kf.clone()));
                } else {
                    need_relay.push(*p);
                }
            }
        }
        let has_direct = !direct_targets.is_empty();
        let mut status = VideoSendStatus::default();
        for (tx, need_kf) in direct_targets {
            // Once a P-frame was dropped, skip all remaining P-frames of the broken GOP so we
            // don't flood the link with undecodable frames before the next clean IDR.
            if !keyframe && need_kf.load(Ordering::Relaxed) {
                status.congested = true;
                continue;
            }
            if tx.capacity() <= VIDEO_QUEUE_CAP / 2 {
                status.congested = true;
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
                    status.dropped = true;
                    status.congested = true;
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
            }
        }

        let mut sent_peer_relay = 0usize;
        let mut sent_cloud_relay = 0usize;
        if !need_relay.is_empty() {
            // Build plaintext frame once per video tick for 1-hop Peer Relay.
            let mut plain: Option<Vec<u8>> = None;
            let cloud_vtx = self
                .shared
                .cloud_video_tx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();

            for dest in need_relay {
                let helper_key = match self.shared.learned_relay_route(&dest) {
                    Some(RelayRoute::Peer(h)) if self.shared.direct_conn(&h).is_some() => Some(h),
                    Some(RelayRoute::Cloud) => None,
                    _ => self.shared.pick_relay_helper_key(&dest),
                };
                if let Some(helper_key) = helper_key {
                    let helper_entry = {
                        let guard = self.shared.peers.lock().unwrap_or_else(|e| e.into_inner());
                        guard
                            .get(&helper_key)
                            .filter(|e| e.conn.close_reason().is_none())
                            .map(|e| (e.relay_video_tx.clone(), e.relay_video_need_kf.clone()))
                    };
                    if let Some((tx, need_kf_map)) = helper_entry {
                        sent_peer_relay += 1;
                        if !keyframe
                            && need_kf_map
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(&dest)
                                .copied()
                                .unwrap_or(false)
                        {
                            status.congested = true;
                            continue;
                        }
                        if tx.capacity() <= VIDEO_QUEUE_CAP / 2 {
                            status.congested = true;
                        }
                        let plain_ref = plain.get_or_insert_with(|| {
                            let mut buf = Vec::with_capacity(17 + data.len());
                            buf.extend_from_slice(&call_hash.to_be_bytes());
                            buf.extend_from_slice(&frame_id.to_be_bytes());
                            buf.push(if keyframe { 1 } else { 0 });
                            buf.extend_from_slice(&ts_ms.to_be_bytes());
                            buf.extend_from_slice(&data);
                            buf
                        });
                        let Some(sealed) = relay_seal(&self.shared.my_secret, &dest, plain_ref) else {
                            continue;
                        };
                        let frame = RelayVideoOutFrame {
                            dest,
                            keyframe,
                            sealed: Bytes::from(sealed),
                        };
                        match tx.try_send(frame) {
                            Ok(()) => {
                                if keyframe {
                                    need_kf_map
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .insert(dest, false);
                                }
                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                                need_kf_map
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .insert(dest, true);
                                status.dropped = true;
                                status.congested = true;
                            }
                            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {}
                        }
                        continue;
                    }
                }

                // Tier 3: Last-resort E2E Cloud WSS Video Relay when neither direct QUIC
                // nor a 1-hop mutual helper is available (e.g. 2 peers talking 1-on-1 behind
                // dual strict NAT / VPN). Uses a dedicated low-priority bounded channel so
                // voice and control packets ALWAYS jump ahead of video frames.
                let Some(ref vtx) = cloud_vtx else { continue };
                sent_cloud_relay += 1;
                if !keyframe
                    && self
                        .shared
                        .cloud_video_need_kf
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .get(&dest)
                        .copied()
                        .unwrap_or(false)
                {
                    status.congested = true;
                    continue;
                }
                let chunks = build_cloud_video_frames(
                    &self.shared.my_secret,
                    &dest,
                    call_hash,
                    frame_id,
                    keyframe,
                    ts_ms,
                    &data,
                );
                let Some(chunks) = chunks else {
                    self.shared
                        .cloud_video_need_kf
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(dest, true);
                    status.dropped = true;
                    status.congested = true;
                    continue;
                };
                // Keep P-frame latency tight (leave 4 slots headroom for keyframes);
                // drop the whole frame atomically if all chunks won't fit.
                let min_cap = if keyframe {
                    chunks.len()
                } else {
                    chunks.len() + 4
                };
                if vtx.capacity() < min_cap {
                    self.shared
                        .cloud_video_need_kf
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(dest, true);
                    status.dropped = true;
                    status.congested = true;
                    continue;
                }
                if vtx.capacity() <= CLOUD_VIDEO_QUEUE_CAP / 2 {
                    status.congested = true;
                }
                let mut all_ok = true;
                for frame in chunks {
                    if vtx.try_send(frame).is_err() {
                        all_ok = false;
                        break;
                    }
                }
                if all_ok {
                    if keyframe {
                        self.shared
                            .cloud_video_need_kf
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(dest, false);
                    }
                } else {
                    self.shared
                        .cloud_video_need_kf
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(dest, true);
                    status.dropped = true;
                    status.congested = true;
                }
            }
        }
        status.cloud_only = !has_direct && sent_peer_relay == 0 && sent_cloud_relay > 0;
        status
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
    transport.max_idle_timeout(Some(Duration::from_secs(8).try_into().unwrap()));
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
    let (relay_video_tx, mut relay_video_rx) =
        tokio::sync::mpsc::channel::<RelayVideoOutFrame>(VIDEO_QUEUE_CAP);
    let relay_video_need_kf = Arc::new(Mutex::new(HashMap::<[u8; 32], bool>::new()));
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
                        relay_video_tx,
                        relay_video_need_kf: relay_video_need_kf.clone(),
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
                    relay_video_tx,
                    relay_video_need_kf: relay_video_need_kf.clone(),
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
                    // Handle 1-hop E2E Peer-Relay (both forwarding as helper & decrypting as recipient).
                    if let MeshPacket::Relay { ref to, ref from, ref payload } = packet {
                        let Ok(to_vec) = URL_SAFE_NO_PAD.decode(to) else { return };
                        let Ok(to_key) = <[u8; 32]>::try_from(to_vec.as_slice()) else { return };
                        if to_key != s.my_public {
                            // Forward to target peer, stamping the authenticated sender `peer` so `from` cannot be spoofed.
                            let target = s
                                .peers
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .get(&to_key)
                                .filter(|e| e.conn.close_reason().is_none())
                                .map(|e| e.conn.clone());
                            if let Some(target_conn) = target {
                                let stamped = MeshPacket::Relay {
                                    to: to.clone(),
                                    from: URL_SAFE_NO_PAD.encode(peer),
                                    payload: payload.clone(),
                                };
                                if let Ok(out_bytes) = serde_json::to_vec(&stamped)
                                    && out_bytes.len() <= MAX_PEER_RELAY_FRAME + 1024
                                    && let Ok((mut send, _)) = target_conn.open_bi().await
                                {
                                    let _ = send.write_all(&(out_bytes.len() as u32).to_be_bytes()).await;
                                    let _ = send.write_all(&out_bytes).await;
                                    let _ = send.finish();
                                }
                            }
                            return;
                        }
                        // Destined for us: decrypt pairwise E2E payload from `from`.
                        let Ok(from_vec) = URL_SAFE_NO_PAD.decode(from) else { return };
                        let Ok(from_key) = <[u8; 32]>::try_from(from_vec.as_slice()) else { return };
                        if from_key == s.my_public || !s.is_allowed(&from_key) {
                            return;
                        }
                        let Ok(sealed) = URL_SAFE_NO_PAD.decode(payload) else { return };
                        let Some(plain) = relay_open(&s.my_secret, &from_key, &sealed) else {
                            return;
                        };
                        if let Ok(inner) = serde_json::from_slice::<MeshPacket>(&plain)
                            && !matches!(inner, MeshPacket::Relay { .. })
                        {
                            s.note_relayed(from_key, RelayRoute::Peer(peer));
                            s.emit(MeshEvent::Packet { from: from_key, packet: inner });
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
            if datagram.is_empty() {
                continue;
            }
            let tag = datagram[0];
            if tag == TAG_VOICE || tag == TAG_SCREEN_AUDIO {
                if datagram.len() <= 9 {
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
            } else if tag == TAG_RELAY_VOICE_OUT && datagram.len() > 1 + 32 + 28 {
                // Helper forwards E2E voice datagram to target peer, stamping authenticated `peer` as source.
                let dest: [u8; 32] = datagram[1..33].try_into().unwrap();
                if dest == s_dg.my_public {
                    continue;
                }
                let target = s_dg
                    .peers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&dest)
                    .filter(|e| e.conn.close_reason().is_none())
                    .map(|e| e.conn.clone());
                if let Some(target_conn) = target {
                    let mut fwd = Vec::with_capacity(datagram.len());
                    fwd.push(TAG_RELAY_VOICE_IN);
                    fwd.extend_from_slice(&peer);
                    fwd.extend_from_slice(&datagram[33..]);
                    let _ = target_conn.send_datagram(Bytes::from(fwd));
                }
            } else if tag == TAG_RELAY_VOICE_IN && datagram.len() > 1 + 32 + 28 {
                // Recipient decrypts pairwise E2E voice datagram forwarded by a mutual peer.
                let src: [u8; 32] = datagram[1..33].try_into().unwrap();
                if src == s_dg.my_public || !s_dg.is_allowed(&src) {
                    continue;
                }
                let Some(plain) = relay_open(&s_dg.my_secret, &src, &datagram[33..]) else {
                    continue;
                };
                if plain.len() <= 9 || (plain[0] != TAG_VOICE && plain[0] != TAG_SCREEN_AUDIO) {
                    continue;
                }
                s_dg.note_relayed(src, RelayRoute::Peer(peer));
                let call_hash = u32::from_be_bytes(plain[1..5].try_into().unwrap());
                let seq = u32::from_be_bytes(plain[5..9].try_into().unwrap());
                let sink = s_dg
                    .voice_sink
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                if let Some(sink) = sink {
                    sink(src, plain[0] == TAG_SCREEN_AUDIO, call_hash, seq, &plain[9..]);
                }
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
                if nk_vid.load(Ordering::Relaxed) || !video_rx.is_empty() {
                    // Abort stalled/superseded GOP immediately so QUIC stops retransmitting
                    // stale frames and gives 100% bandwidth to the fresh keyframe.
                    let _ = old.reset(VarInt::from_u32(0));
                } else {
                    let _ = old.finish();
                }
            }
            if cur_stream.is_none() {
                if !frame.keyframe {
                    nk_vid.store(true, Ordering::Relaxed);
                    continue;
                }
                match tokio::time::timeout(Duration::from_millis(600), c_vid.open_uni()).await {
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
            let write_res = tokio::time::timeout(Duration::from_millis(450), async {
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

    let c_rvid = conn.clone();
    let rnk_vid = relay_video_need_kf.clone();
    let relay_vid_send_task = tokio::spawn(async move {
        let mut streams: HashMap<[u8; 32], quinn::SendStream> = HashMap::new();
        while let Some(frame) = relay_video_rx.recv().await {
            if frame.keyframe
                && let Some(mut old) = streams.remove(&frame.dest)
            {
                let stalled = rnk_vid
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&frame.dest)
                    .copied()
                    .unwrap_or(false);
                if stalled || !relay_video_rx.is_empty() {
                    let _ = old.reset(VarInt::from_u32(0));
                } else {
                    let _ = old.finish();
                }
            }
            if !streams.contains_key(&frame.dest) {
                if !frame.keyframe {
                    rnk_vid
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(frame.dest, true);
                    continue;
                }
                // Keep relayed-destination map bounded.
                if streams.len() >= 16 {
                    if let Some(evict) = streams.keys().next().copied()
                        && let Some(mut s) = streams.remove(&evict)
                    {
                        let _ = s.reset(VarInt::from_u32(0));
                    }
                }
                let mut open_hdr = [0u8; 33];
                open_hdr[0] = TAG_RELAY_VIDEO_OUT;
                open_hdr[1..33].copy_from_slice(&frame.dest);
                let opened = tokio::time::timeout(Duration::from_millis(600), async {
                    let mut s = c_rvid.open_uni().await?;
                    s.write_all(&open_hdr).await?;
                    Ok::<quinn::SendStream, anyhow::Error>(s)
                })
                .await;
                match opened {
                    Ok(Ok(s)) => {
                        streams.insert(frame.dest, s);
                    }
                    _ => {
                        rnk_vid
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(frame.dest, true);
                        continue;
                    }
                }
            }
            let len_bytes = (frame.sealed.len() as u32).to_be_bytes();
            let write_res = if let Some(stream) = streams.get_mut(&frame.dest) {
                tokio::time::timeout(Duration::from_millis(450), async {
                    stream.write_all(&len_bytes).await?;
                    stream.write_all(&frame.sealed).await
                })
                .await
            } else {
                continue;
            };
            if !matches!(write_res, Ok(Ok(()))) {
                if let Some(mut bad) = streams.remove(&frame.dest) {
                    let _ = bad.reset(VarInt::from_u32(0));
                }
                rnk_vid
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(frame.dest, true);
            }
        }
        for (_, mut old) in streams {
            let _ = old.finish();
        }
    });

    let s_uni = shared.clone();
    let c_uni = conn.clone();
    let latest_gop = Arc::new(AtomicU64::new(0));
    let relayed_gops: Arc<Mutex<HashMap<[u8; 32], Arc<AtomicU64>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let uni_task = tokio::spawn(async move {
        while let Ok(mut recv) = c_uni.accept_uni().await {
            let s = s_uni.clone();
            let gop_counter = latest_gop.clone();
            let relayed_gops = relayed_gops.clone();
            tokio::spawn(async move {
                // Stream IDs follow send order. A stalled, older IDR may finish
                // downloading after a newer one and must not supersede it.
                let stream_gop = recv.id().index() + 1;
                let mut first = [0u8; 1];
                if recv.read_exact(&mut first).await.is_err() {
                    return;
                }
                match first[0] {
                    TAG_VIDEO_STREAM => {
                        let mut synced = false;
                        let mut first_hdr = true;
                        loop {
                            let mut hdr = [0u8; 22];
                            if first_hdr {
                                hdr[0] = TAG_VIDEO_STREAM;
                                first_hdr = false;
                                if recv.read_exact(&mut hdr[1..]).await.is_err() {
                                    break;
                                }
                            } else if recv.read_exact(&mut hdr).await.is_err()
                                || hdr[0] != TAG_VIDEO_STREAM
                            {
                                break;
                            }
                            let call_hash = u32::from_be_bytes(hdr[1..5].try_into().unwrap());
                            let frame_id = u32::from_be_bytes(hdr[5..9].try_into().unwrap());
                            let keyframe = (hdr[9] & 1) != 0;
                            let ts_ms = u64::from_be_bytes(hdr[10..18].try_into().unwrap());
                            let len = u32::from_be_bytes(hdr[18..22].try_into().unwrap()) as usize;
                            let Some(data) =
                                read_bounded_exact(&mut recv, len, MAX_VIDEO_FRAME).await
                            else {
                                break;
                            };
                            if keyframe {
                                gop_counter.fetch_max(stream_gop, Ordering::AcqRel);
                                synced = true;
                            }
                            if stream_gop < gop_counter.load(Ordering::Acquire) {
                                break;
                            }
                            if !synced {
                                continue;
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
                    }
                    TAG_RELAY_VIDEO_OUT => {
                        // Helper pipes E2E encrypted GOP stream verbatim to `dest` without decrypting.
                        let mut dest = [0u8; 32];
                        if recv.read_exact(&mut dest).await.is_err()
                            || dest == s.my_public
                            || !s.is_allowed(&dest)
                        {
                            return;
                        }
                        let Some(target_conn) = s.direct_conn(&dest) else {
                            return;
                        };
                        let mut out_hdr = [0u8; 33];
                        out_hdr[0] = TAG_RELAY_VIDEO_IN;
                        out_hdr[1..33].copy_from_slice(&peer);
                        let Ok(Ok(mut out_stream)) =
                            tokio::time::timeout(Duration::from_millis(600), async {
                                let mut os = target_conn.open_uni().await?;
                                os.write_all(&out_hdr).await?;
                                Ok::<quinn::SendStream, anyhow::Error>(os)
                            })
                            .await
                        else {
                            return;
                        };
                        let max_sealed = MAX_VIDEO_FRAME + 128;
                        loop {
                            let mut len_buf = [0u8; 4];
                            if recv.read_exact(&mut len_buf).await.is_err() {
                                let _ = out_stream.finish();
                                break;
                            }
                            let len = u32::from_be_bytes(len_buf) as usize;
                            let Some(sealed) = read_bounded_exact(&mut recv, len, max_sealed).await
                            else {
                                let _ = out_stream.reset(VarInt::from_u32(0));
                                break;
                            };
                            let fwd = tokio::time::timeout(Duration::from_millis(450), async {
                                out_stream.write_all(&len_buf).await?;
                                out_stream.write_all(&sealed).await
                            })
                            .await;
                            if !matches!(fwd, Ok(Ok(()))) {
                                let _ = out_stream.reset(VarInt::from_u32(0));
                                break;
                            }
                        }
                    }
                    TAG_RELAY_VIDEO_IN => {
                        // Recipient decrypts pairwise E2E video GOP forwarded by a mutual helper.
                        let mut src = [0u8; 32];
                        if recv.read_exact(&mut src).await.is_err()
                            || src == s.my_public
                            || !s.is_allowed(&src)
                        {
                            return;
                        }
                        let src_gop = {
                            let mut map = relayed_gops.lock().unwrap_or_else(|e| e.into_inner());
                            map.entry(src)
                                .or_insert_with(|| Arc::new(AtomicU64::new(0)))
                                .clone()
                        };
                        let max_sealed = MAX_VIDEO_FRAME + 128;
                        let mut synced = false;
                        loop {
                            let mut len_buf = [0u8; 4];
                            if recv.read_exact(&mut len_buf).await.is_err() {
                                break;
                            }
                            let len = u32::from_be_bytes(len_buf) as usize;
                            let Some(sealed) = read_bounded_exact(&mut recv, len, max_sealed).await
                            else {
                                break;
                            };
                            let Some(plain) = relay_open(&s.my_secret, &src, &sealed) else {
                                break;
                            };
                            if plain.len() <= 17 {
                                continue;
                            }
                            let call_hash = u32::from_be_bytes(plain[0..4].try_into().unwrap());
                            let frame_id = u32::from_be_bytes(plain[4..8].try_into().unwrap());
                            let keyframe = (plain[8] & 1) != 0;
                            let ts_ms = u64::from_be_bytes(plain[9..17].try_into().unwrap());
                            if keyframe {
                                src_gop.fetch_max(stream_gop, Ordering::AcqRel);
                                synced = true;
                            }
                            if stream_gop < src_gop.load(Ordering::Acquire) {
                                break;
                            }
                            if !synced {
                                continue;
                            }
                            s.note_relayed(src, RelayRoute::Peer(peer));
                            let sink = s
                                .video_sink
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            if let Some(sink) = sink {
                                sink(
                                    src,
                                    call_hash,
                                    frame_id,
                                    keyframe,
                                    ts_ms,
                                    Bytes::copy_from_slice(&plain[17..]),
                                );
                            }
                        }
                    }
                    _ => {}
                }
            });
        }
    });

    conn.closed().await;
    bi_task.abort();
    dg_task.abort();
    vid_send_task.abort();
    relay_vid_send_task.abort();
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

fn spawn_bi_send(rt: &tokio::runtime::Runtime, conn: Connection, payload: Vec<u8>) {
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
}

#[derive(Deserialize)]
struct CloudPushMsg {
    t: String,
    #[serde(default)]
    topic: String,
    #[serde(default)]
    time: u64,
    #[serde(default)]
    message: String,
}

async fn run_cloud_ws_loop(shared: Arc<Shared>, ws_url: String) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut backoff_secs = 1u64;
    loop {
        let connect_res = tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async(&ws_url),
        )
        .await;
        if let Ok(Ok((ws_stream, _))) = connect_res {
            backoff_secs = 1;
            let (mut ws_write, mut ws_read) = ws_stream.split();
            let (tx, mut rx) = tokio::sync::mpsc::channel::<CloudOut>(256);
            let (vtx, mut vrx) = tokio::sync::mpsc::channel::<Vec<u8>>(CLOUD_VIDEO_QUEUE_CAP);
            *shared.cloud_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx.clone());
            *shared.cloud_video_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(vtx);
            shared
                .cloud_video_need_kf
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            shared.cloud_connected.store(true, Ordering::Relaxed);
            shared.emit(MeshEvent::CloudStatus(true));

            // Immediately subscribe to all current inbox + server topics.
            let initial_topics = shared
                .cloud_topics
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if !initial_topics.is_empty()
                && let Ok(sub_txt) =
                    serde_json::to_string(&serde_json::json!({ "t": "sub", "topics": initial_topics }))
            {
                let _ = ws_write.send(WsMessage::Text(sub_txt.into())).await;
            }

            let mut ping_iv = tokio::time::interval(Duration::from_secs(5));
            ping_iv.tick().await;
            let mut watchdog_iv = tokio::time::interval(Duration::from_secs(2));
            watchdog_iv.tick().await;
            // Measure initial Cloud WSS RTT right after handshake so voice status shows ping immediately.
            let mut awaiting_pong: Option<Instant> = Some(Instant::now());
            let _ = tokio::time::timeout(
                Duration::from_secs(4),
                ws_write.send(WsMessage::Text("{\"t\":\"ping\"}".into())),
            )
            .await;

            loop {
                tokio::select! {
                    biased;
                    incoming = ws_read.next() => {
                        match incoming {
                            Some(Ok(WsMessage::Binary(data))) => {
                                awaiting_pong = None;
                                handle_cloud_binary(&shared, &data);
                            }
                            Some(Ok(WsMessage::Text(txt))) => {
                                if let Ok(ev) = serde_json::from_str::<CloudPushMsg>(txt.as_str()) {
                                    if ev.t == "pong" {
                                        if let Some(sent) = awaiting_pong.take() {
                                            let ms = sent.elapsed().as_millis().clamp(1, 9999) as u32;
                                            shared.cloud_rtt_ms.store(ms, Ordering::Relaxed);
                                        }
                                    } else {
                                        awaiting_pong = None;
                                        if ev.t == "ev"
                                            && !ev.topic.is_empty()
                                            && !ev.message.is_empty()
                                        {
                                            shared.emit(MeshEvent::CloudEvent {
                                                topic: ev.topic,
                                                time: ev.time,
                                                message: ev.message,
                                            });
                                        }
                                    }
                                } else {
                                    awaiting_pong = None;
                                }
                            }
                            Some(Ok(WsMessage::Ping(p))) => {
                                awaiting_pong = None;
                                if !matches!(
                                    tokio::time::timeout(Duration::from_secs(4), ws_write.send(WsMessage::Pong(p))).await,
                                    Ok(Ok(()))
                                ) {
                                    break;
                                }
                            }
                            Some(Ok(WsMessage::Pong(_))) => {
                                if let Some(sent) = awaiting_pong.take() {
                                    let ms = sent.elapsed().as_millis().clamp(1, 9999) as u32;
                                    shared.cloud_rtt_ms.store(ms, Ordering::Relaxed);
                                }
                            }
                            Some(Ok(WsMessage::Close(_))) | None | Some(Err(_)) => break,
                            _ => {}
                        }
                    }
                    _ = ping_iv.tick() => {
                        if awaiting_pong.is_none() {
                            awaiting_pong = Some(Instant::now());
                        }
                        if !matches!(
                            tokio::time::timeout(
                                Duration::from_secs(4),
                                ws_write.send(WsMessage::Text("{\"t\":\"ping\"}".into())),
                            )
                            .await,
                            Ok(Ok(()))
                        ) {
                            break;
                        }
                    }
                    _ = watchdog_iv.tick() => {
                        // Detect silent half-open TCP stalls (e.g. ISP DPI 16 KB freeze or Wi-Fi drop)
                        // within ~5-9 seconds instead of hanging for 21+ seconds.
                        if awaiting_pong.is_some_and(|sent| sent.elapsed() > Duration::from_secs(4)) {
                            break;
                        }
                    }
                    out = rx.recv() => {
                        match out {
                            Some(CloudOut::Binary(bin)) => {
                                if !matches!(
                                    tokio::time::timeout(Duration::from_secs(4), ws_write.send(WsMessage::Binary(bin.into()))).await,
                                    Ok(Ok(()))
                                ) {
                                    break;
                                }
                            }
                            Some(CloudOut::Text(txt)) => {
                                if !matches!(
                                    tokio::time::timeout(Duration::from_secs(4), ws_write.send(WsMessage::Text(txt.into()))).await,
                                    Ok(Ok(()))
                                ) {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                    vbin = vrx.recv() => {
                        match vbin {
                            Some(bin) => {
                                if !matches!(
                                    tokio::time::timeout(Duration::from_secs(4), ws_write.send(WsMessage::Binary(bin.into()))).await,
                                    Ok(Ok(()))
                                ) {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                }
            }

            *shared.cloud_tx.lock().unwrap_or_else(|e| e.into_inner()) = None;
            *shared.cloud_video_tx.lock().unwrap_or_else(|e| e.into_inner()) = None;
            shared
                .cloud_video_rx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
            shared.cloud_rtt_ms.store(CLOUD_RTT_NONE, Ordering::Relaxed);
            if shared.cloud_connected.swap(false, Ordering::Relaxed) {
                shared.emit(MeshEvent::CloudStatus(false));
            }
        }
        tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        backoff_secs = (backoff_secs * 2).min(15);
    }
}

fn build_cloud_video_frames(
    my_secret: &[u8; 32],
    dest: &[u8; 32],
    call_hash: u32,
    frame_id: u32,
    keyframe: bool,
    ts_ms: u64,
    data: &[u8],
) -> Option<Vec<Vec<u8>>> {
    if data.is_empty() {
        return None;
    }
    let total = data.len().div_ceil(CLOUD_VIDEO_CHUNK_MAX);
    if total == 0 || total > CLOUD_VIDEO_MAX_CHUNKS {
        return None;
    }
    let mut frames = Vec::with_capacity(total);
    let mut plain = Vec::with_capacity(20 + CLOUD_VIDEO_CHUNK_MAX.min(data.len()));
    for (idx, chunk) in data.chunks(CLOUD_VIDEO_CHUNK_MAX).enumerate() {
        plain.clear();
        plain.push(TAG_CLOUD_VIDEO);
        plain.extend_from_slice(&call_hash.to_be_bytes());
        plain.extend_from_slice(&frame_id.to_be_bytes());
        plain.push(if keyframe { 1 } else { 0 });
        plain.push(idx as u8);
        plain.push(total as u8);
        plain.extend_from_slice(&ts_ms.to_be_bytes());
        plain.extend_from_slice(chunk);
        let sealed = relay_seal(my_secret, dest, &plain)?;
        let mut ws_frame = Vec::with_capacity(1 + 32 + sealed.len());
        ws_frame.push(CLOUD_KIND_CTRL);
        ws_frame.extend_from_slice(dest);
        ws_frame.extend_from_slice(&sealed);
        frames.push(ws_frame);
    }
    Some(frames)
}

fn handle_cloud_video_chunk(shared: &Shared, src: [u8; 32], plain: &[u8]) {
    // [TAG_CLOUD_VIDEO:1][call_hash:4][frame_id:4][flags:1][idx:1][total:1][ts_ms:8][payload...]
    if plain.len() <= 20 {
        return;
    }
    let call_hash = u32::from_be_bytes(plain[1..5].try_into().unwrap());
    let frame_id = u32::from_be_bytes(plain[5..9].try_into().unwrap());
    let keyframe = (plain[9] & 1) != 0;
    let idx = plain[10] as usize;
    let total = plain[11] as usize;
    let ts_ms = u64::from_be_bytes(plain[12..20].try_into().unwrap());
    if total == 0 || total > CLOUD_VIDEO_MAX_CHUNKS || idx >= total {
        return;
    }
    let chunk = &plain[20..];

    let completed: Option<(u32, u32, bool, u64, Bytes)> = if total == 1 {
        shared
            .cloud_video_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&src);
        Some((call_hash, frame_id, keyframe, ts_ms, Bytes::copy_from_slice(chunk)))
    } else {
        let mut rx = shared
            .cloud_video_rx
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let slot = rx.entry(src).or_insert_with(|| CloudVideoReasm {
            call_hash,
            frame_id,
            keyframe,
            ts_ms,
            total: total as u8,
            received: 0,
            chunks: vec![None; total],
        });
        if slot.call_hash != call_hash || slot.frame_id != frame_id || slot.total as usize != total {
            *slot = CloudVideoReasm {
                call_hash,
                frame_id,
                keyframe,
                ts_ms,
                total: total as u8,
                received: 0,
                chunks: vec![None; total],
            };
        }
        if slot.chunks[idx].is_none() {
            slot.chunks[idx] = Some(chunk.to_vec());
            slot.received = slot.received.saturating_add(1);
        }
        if slot.received as usize == total {
            let done = rx.remove(&src).unwrap();
            let total_len: usize = done.chunks.iter().flatten().map(Vec::len).sum();
            let mut full = Vec::with_capacity(total_len);
            for part in done.chunks.into_iter().flatten() {
                full.extend_from_slice(&part);
            }
            Some((done.call_hash, done.frame_id, done.keyframe, done.ts_ms, Bytes::from(full)))
        } else {
            None
        }
    };

    if let Some((ch, fid, kf, ts, full)) = completed {
        let sink = shared
            .video_sink
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(sink) = sink {
            sink(src, ch, fid, kf, ts, full);
        }
    }
}

fn handle_cloud_binary(shared: &Shared, data: &[u8]) {
    if data.len() < 1 + 32 + 28 {
        return;
    }
    let kind = data[0];
    let Ok(src) = <[u8; 32]>::try_from(&data[1..33]) else {
        return;
    };
    if src == shared.my_public || !shared.is_allowed(&src) {
        return;
    }
    let Some(plain) = relay_open(&shared.my_secret, &src, &data[33..]) else {
        return;
    };
    shared.note_relayed(src, RelayRoute::Cloud);
    if kind == CLOUD_KIND_CTRL {
        if plain.first() == Some(&TAG_CLOUD_VIDEO) {
            handle_cloud_video_chunk(shared, src, &plain);
        } else if let Ok(packet) = serde_json::from_slice::<MeshPacket>(&plain)
            && !matches!(packet, MeshPacket::Relay { .. })
        {
            shared.emit(MeshEvent::Packet { from: src, packet });
        }
    } else if kind == CLOUD_KIND_VOICE
        && plain.len() > 9
        && (plain[0] == TAG_VOICE || plain[0] == TAG_SCREEN_AUDIO)
    {
        let call_hash = u32::from_be_bytes(plain[1..5].try_into().unwrap());
        let seq = u32::from_be_bytes(plain[5..9].try_into().unwrap());
        let sink = shared
            .voice_sink
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(sink) = sink {
            sink(src, plain[0] == TAG_SCREEN_AUDIO, call_hash, seq, &plain[9..]);
        }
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
    fn relay_crypto_roundtrip_rejects_wrong_key() {
        let sa = StaticSecret::random_from_rng(OsRng);
        let pa = PublicKey::from(&sa).to_bytes();
        let sb = StaticSecret::random_from_rng(OsRng);
        let pb = PublicKey::from(&sb).to_bytes();
        let sc = StaticSecret::random_from_rng(OsRng);

        let sealed = relay_seal(&sa.to_bytes(), &pb, b"secret voice frame").unwrap();
        assert_ne!(&sealed[12..], b"secret voice frame");
        assert_eq!(
            relay_open(&sb.to_bytes(), &pa, &sealed).unwrap(),
            b"secret voice frame"
        );
        // Intermediate helper C cannot decrypt traffic between A and B.
        assert!(relay_open(&sc.to_bytes(), &pa, &sealed).is_none());

        // Bit-flip tamper tests on nonce, ciphertext, and AEAD tag must all be rejected.
        for flip_idx in [0usize, 11, 12, sealed.len() / 2, sealed.len() - 1] {
            let mut tampered = sealed.clone();
            tampered[flip_idx] ^= 0x01;
            assert!(
                relay_open(&sb.to_bytes(), &pa, &tampered).is_none(),
                "tampered byte at {flip_idx} was not rejected"
            );
        }
        // Truncated ciphertexts must be rejected cleanly without panic.
        assert!(relay_open(&sb.to_bytes(), &pa, &sealed[..10]).is_none());
        assert!(relay_open(&sb.to_bytes(), &pa, &[]).is_none());
    }

    #[test]
    fn relay_blocks_unauthorized_stranger_and_nested_relay_bomb() {
        let sa = StaticSecret::random_from_rng(OsRng);
        let pa = PublicKey::from(&sa).to_bytes();
        let sb = StaticSecret::random_from_rng(OsRng);
        let pb = PublicKey::from(&sb).to_bytes();
        let sc = StaticSecret::random_from_rng(OsRng);
        let pc = PublicKey::from(&sc).to_bytes();

        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let ma = PeerMesh::start(sa.to_bytes(), pa, wake.clone()).unwrap();
        let mb = PeerMesh::start(sb.to_bytes(), pb, wake.clone()).unwrap();
        let mc = PeerMesh::start(sc.to_bytes(), pc, wake).unwrap();

        // A <-> C and B <-> C are connected, but B does NOT allow stranger A!
        ma.set_allowed_peers([pc].into());
        mb.set_allowed_peers([pc].into());
        mc.set_allowed_peers([pa, pb].into());

        let (addrs_c, fp_c) = mc.local_candidates();
        ma.connect(pc, addrs_c.clone(), fp_c.clone());
        mb.connect(pc, addrs_c, fp_c);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ma.is_direct(&pc) || !mb.is_direct(&pc) || !mc.is_direct(&pa) || !mc.is_direct(&pb) {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(20));
        }

        ma.set_relay_helpers([(pb, vec![pc])].into());
        let voice_leak = Arc::new(AtomicBool::new(false));
        let v_flag = voice_leak.clone();
        mb.set_voice_sink(Some(Arc::new(move |from, _, _, _, _| {
            if from == pa {
                v_flag.store(true, Ordering::Relaxed);
            }
        })));

        // Stranger A attempts to inject chat + voice to B via mutual helper C.
        let _ = ma.send_packet(
            pb,
            MeshPacket::Chat {
                id: "evil-1".into(),
                chat_id: "dm:x".into(),
                body: "spam".into(),
                ts: 1,
                reply_to: None,
            },
        );
        ma.send_voice(&[pb], 1, 1, b"evil-opus");
        thread::sleep(Duration::from_millis(350));
        for ev in mb.drain_events() {
            if let MeshEvent::Packet { from, .. } = ev {
                assert_ne!(from, pa, "unauthorized stranger packet leaked through relay");
            }
        }
        assert!(!voice_leak.load(Ordering::Relaxed), "unauthorized stranger voice leaked");

        // Now allow A, and verify a nested Relay inside a Relay is rejected (anti-amplification).
        mb.set_allowed_peers([pa, pc].into());
        let nested_inner = MeshPacket::Relay {
            to: URL_SAFE_NO_PAD.encode(pb),
            from: URL_SAFE_NO_PAD.encode(pa),
            payload: "AAAA".into(),
        };
        let sealed = relay_seal(
            &sa.to_bytes(),
            &pb,
            &serde_json::to_vec(&nested_inner).unwrap(),
        )
        .unwrap();
        let outer = MeshPacket::Relay {
            to: URL_SAFE_NO_PAD.encode(pb),
            from: URL_SAFE_NO_PAD.encode(pa),
            payload: URL_SAFE_NO_PAD.encode(sealed),
        };
        assert!(ma.send_packet(pc, outer));
        thread::sleep(Duration::from_millis(300));
        for ev in mb.drain_events() {
            if let MeshEvent::Packet { packet: MeshPacket::Relay { .. }, .. } = ev {
                panic!("nested Relay packet should have been rejected");
            }
        }
    }

    #[test]
    fn relay_upgrades_to_direct_p2p_and_survives_helper_death() {
        let sa = StaticSecret::random_from_rng(OsRng);
        let pa = PublicKey::from(&sa).to_bytes();
        let sb = StaticSecret::random_from_rng(OsRng);
        let pb = PublicKey::from(&sb).to_bytes();
        let sc = StaticSecret::random_from_rng(OsRng);
        let pc = PublicKey::from(&sc).to_bytes();

        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let ma = PeerMesh::start(sa.to_bytes(), pa, wake.clone()).unwrap();
        let mb = PeerMesh::start(sb.to_bytes(), pb, wake.clone()).unwrap();
        let mc = PeerMesh::start(sc.to_bytes(), pc, wake).unwrap();

        ma.set_allowed_peers([pb, pc].into());
        mb.set_allowed_peers([pa, pc].into());
        mc.set_allowed_peers([pa, pb].into());

        let (addrs_c, fp_c) = mc.local_candidates();
        ma.connect(pc, addrs_c.clone(), fp_c.clone());
        mb.connect(pc, addrs_c, fp_c);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ma.is_direct(&pc) || !mb.is_direct(&pc) || !mc.is_direct(&pa) || !mc.is_direct(&pb) {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(20));
        }

        ma.set_relay_helpers([(pb, vec![pc])].into());
        mb.set_relay_helpers([(pa, vec![pc])].into());

        // 1. Start over 1-hop relay
        assert!(ma.send_packet(
            pb,
            MeshPacket::Chat {
                id: "m-relay".into(),
                chat_id: "dm:ab".into(),
                body: "via-relay".into(),
                ts: 1,
                reply_to: None,
            }
        ));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !mb.is_relayed(&pa) {
            let _ = mb.drain_events();
            assert!(std::time::Instant::now() < deadline, "did not enter relayed state");
            thread::sleep(Duration::from_millis(20));
        }

        // 2. Upgrade seamlessly to Direct P2P QUIC (Priority #1)
        let (addrs_b, fp_b) = mb.local_candidates();
        ma.connect(pb, addrs_b, fp_b);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ma.is_direct(&pb) || !mb.is_direct(&pa) {
            assert!(std::time::Instant::now() < deadline, "did not upgrade to direct P2P");
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!mb.is_relayed(&pa), "upgraded peer must switch from relayed to direct");

        // 3. Kill helper C mid-call -> direct P2P A <-> B must keep working cleanly!
        drop(mc);
        thread::sleep(Duration::from_millis(150));
        assert!(ma.send_packet(
            pb,
            MeshPacket::Chat {
                id: "m-direct".into(),
                chat_id: "dm:ab".into(),
                body: "after-helper-died".into(),
                ts: 2,
                reply_to: None,
            }
        ));
        let mut got_direct = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            for ev in mb.drain_events() {
                if let MeshEvent::Packet {
                    from,
                    packet: MeshPacket::Chat { body, .. },
                } = ev
                    && from == pa
                    && body == "after-helper-died"
                {
                    got_direct = true;
                }
            }
            if got_direct {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(got_direct, "direct P2P did not survive helper C death");
    }

    #[test]
    fn cloud_ws_e2e_relay_push_and_direct_upgrade_chaos() {
        // Spin up our standalone zero-dep cloud server on a free localhost port.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        let tmp = tempfile::tempdir().unwrap();
        let server = std::process::Command::new("node")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/server/duolink-node/server.mjs"))
            .env("PORT", port.to_string())
            .env("DATA_DIR", tmp.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("node must be installed to run cloud WS chaos test");

        struct KillGuard(std::process::Child);
        impl Drop for KillGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let _guard = KillGuard(server);
        thread::sleep(Duration::from_millis(350));

        let url = format!("http://127.0.0.1:{port}");
        let sa = StaticSecret::random_from_rng(OsRng);
        let pa = PublicKey::from(&sa).to_bytes();
        let sb = StaticSecret::random_from_rng(OsRng);
        let pb = PublicKey::from(&sb).to_bytes();

        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let ma = PeerMesh::start(sa.to_bytes(), pa, wake.clone()).unwrap();
        let mb = PeerMesh::start(sb.to_bytes(), pb, wake).unwrap();
        ma.set_allowed_peers([pb].into());
        mb.set_allowed_peers([pa].into());

        let topic = "qa_rust_ws_push_topic_12345";
        mb.set_cloud_topics(vec![topic.to_owned()]);
        ma.set_cloud_url(Some(url.clone()));
        mb.set_cloud_url(Some(url.clone()));

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ma.is_cloud_connected() || !mb.is_cloud_connected() {
            assert!(std::time::Instant::now() < deadline, "PeerMesh did not connect to Cloud WS");
            thread::sleep(Duration::from_millis(25));
        }
        assert!(!ma.is_direct(&pb));

        let voice_got = Arc::new(Mutex::new(Vec::<u8>::new()));
        let v_clone = voice_got.clone();
        mb.set_voice_sink(Some(Arc::new(move |from, is_screen, _hash, seq, data| {
            if from == pa && !is_screen && seq == 99 {
                *v_clone.lock().unwrap() = data.to_vec();
            }
        })));

        // 1. E2E Chat + Voice over Cloud WS with ZERO direct QUIC link!
        assert!(ma.send_packet(
            pb,
            MeshPacket::Chat {
                id: "ws-1".into(),
                chat_id: "dm:ab".into(),
                body: "через облако".into(),
                ts: 100,
                reply_to: None,
            }
        ));
        ma.send_voice(&[pb], 42, 99, b"cloud-opus-frame");

        // 2. Live HTTP POST -> Cloud WS Push to B's subscribed topic!
        let post_status = crate::infra::post_custom(&url, topic, "sealed-push-body", "3").unwrap();
        assert_eq!(post_status, 200);

        let (mut got_chat, mut got_push) = (false, false);
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while std::time::Instant::now() < deadline {
            for ev in mb.drain_events() {
                match ev {
                    MeshEvent::Packet {
                        from,
                        packet: MeshPacket::Chat { body, .. },
                    } if from == pa && body == "через облако" => got_chat = true,
                    MeshEvent::CloudEvent { topic: t, message, .. }
                        if t == topic && message == "sealed-push-body" =>
                    {
                        got_push = true
                    }
                    _ => {}
                }
            }
            if got_chat && got_push && voice_got.lock().unwrap().as_slice() == b"cloud-opus-frame" {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(got_chat, "Cloud WS E2E chat not delivered");
        assert!(got_push, "Cloud WS live push event not delivered");
        assert_eq!(voice_got.lock().unwrap().as_slice(), b"cloud-opus-frame");
        assert!(mb.is_relayed(&pa));

        // 3. Upgrade to Direct P2P QUIC while Cloud WS is active
        let (addrs_b, fp_b) = mb.local_candidates();
        ma.connect(pb, addrs_b, fp_b);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ma.is_direct(&pb) || !mb.is_direct(&pa) {
            assert!(std::time::Instant::now() < deadline, "did not upgrade from Cloud WS to Direct P2P");
            thread::sleep(Duration::from_millis(20));
        }

        // 4. Unfriend/disconnect clears direct, relayed, and allowed state completely
        mb.disconnect(&pa);
        assert!(!mb.is_direct(&pa));
        assert!(!mb.is_relayed(&pa));
        assert!(!mb.is_online(&pa));
    }

    #[test]
    fn one_hop_peer_relay_delivers_chat_and_voice_between_unconnected_peers() {
        let sa = StaticSecret::random_from_rng(OsRng);
        let pa = PublicKey::from(&sa).to_bytes();
        let sb = StaticSecret::random_from_rng(OsRng);
        let pb = PublicKey::from(&sb).to_bytes();
        let sc = StaticSecret::random_from_rng(OsRng);
        let pc = PublicKey::from(&sc).to_bytes();

        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let ma = PeerMesh::start(sa.to_bytes(), pa, wake.clone()).unwrap();
        let mb = PeerMesh::start(sb.to_bytes(), pb, wake.clone()).unwrap();
        let mc = PeerMesh::start(sc.to_bytes(), pc, wake).unwrap();

        // A <-> C and B <-> C are connected directly; A <-> B have NO direct link.
        ma.set_allowed_peers([pb, pc].into());
        mb.set_allowed_peers([pa, pc].into());
        mc.set_allowed_peers([pa, pb].into());

        let (addrs_c, fp_c) = mc.local_candidates();
        ma.connect(pc, addrs_c.clone(), fp_c.clone());
        mb.connect(pc, addrs_c, fp_c);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ma.is_direct(&pc) || !mb.is_direct(&pc) || !mc.is_direct(&pa) || !mc.is_direct(&pb) {
            assert!(std::time::Instant::now() < deadline, "peers did not connect to helper C");
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!ma.is_direct(&pb));

        ma.set_relay_helpers([(pb, vec![pc])].into());
        mb.set_relay_helpers([(pa, vec![pc])].into());

        let voice_got = Arc::new(Mutex::new(Vec::<u8>::new()));
        let v_clone = voice_got.clone();
        mb.set_voice_sink(Some(Arc::new(move |from, is_screen, _hash, seq, data| {
            if from == pa && !is_screen && seq == 11 {
                *v_clone.lock().unwrap() = data.to_vec();
            }
        })));

        assert!(ma.send_packet(
            pb,
            MeshPacket::Chat {
                id: "relayed-1".into(),
                chat_id: "srv:test".into(),
                body: "через релей".into(),
                ts: 777,
                reply_to: None,
            }
        ));
        ma.send_voice(&[pb], 55, 11, b"relayed-opus");

        let mut got_chat = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while std::time::Instant::now() < deadline {
            for ev in mb.drain_events() {
                if let MeshEvent::Packet {
                    from,
                    packet: MeshPacket::Chat { body, .. },
                } = ev
                {
                    assert_eq!(from, pa);
                    assert_eq!(body, "через релей");
                    got_chat = true;
                }
            }
            if got_chat && voice_got.lock().unwrap().as_slice() == b"relayed-opus" {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(got_chat, "relayed chat packet not delivered via 1-hop helper C");
        assert_eq!(voice_got.lock().unwrap().as_slice(), b"relayed-opus");
        assert!(mb.is_relayed(&pa));
    }

    #[test]
    fn one_hop_peer_relay_delivers_video_and_screen_audio_between_unconnected_peers() {
        let sa = StaticSecret::random_from_rng(OsRng);
        let pa = PublicKey::from(&sa).to_bytes();
        let sb = StaticSecret::random_from_rng(OsRng);
        let pb = PublicKey::from(&sb).to_bytes();
        let sc = StaticSecret::random_from_rng(OsRng);
        let pc = PublicKey::from(&sc).to_bytes();

        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let ma = PeerMesh::start(sa.to_bytes(), pa, wake.clone()).unwrap();
        let mb = PeerMesh::start(sb.to_bytes(), pb, wake.clone()).unwrap();
        let mc = PeerMesh::start(sc.to_bytes(), pc, wake).unwrap();

        ma.set_allowed_peers([pb, pc].into());
        mb.set_allowed_peers([pa, pc].into());
        mc.set_allowed_peers([pa, pb].into());

        // Only A <-> C and B <-> C have direct QUIC links; A and B have ZERO direct connection!
        let (addrs_c, fp_c) = mc.local_candidates();
        ma.connect(pc, addrs_c.clone(), fp_c.clone());
        mb.connect(pc, addrs_c, fp_c);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ma.is_direct(&pc) || !mb.is_direct(&pc) || !mc.is_direct(&pa) || !mc.is_direct(&pb) {
            assert!(std::time::Instant::now() < deadline, "A/B failed to connect to helper C");
            thread::sleep(Duration::from_millis(20));
        }

        ma.set_relay_helpers([(pb, vec![pc])].into());
        mb.set_relay_helpers([(pa, vec![pc])].into());

        let video_got = Arc::new(Mutex::new(Vec::<(u32, bool, Vec<u8>)>::new()));
        let vg = video_got.clone();
        mb.set_video_sink(Some(Arc::new(move |from, hash, fid, kf, _ts, data| {
            if from == pa && hash == 77 {
                vg.lock().unwrap().push((fid, kf, data.to_vec()));
            }
        })));

        let screen_audio_got = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sag = screen_audio_got.clone();
        mb.set_voice_sink(Some(Arc::new(move |from, is_screen, hash, seq, data| {
            if from == pa && is_screen && hash == 77 && seq == 5 {
                *sag.lock().unwrap() = data.to_vec();
            }
        })));

        // Send a keyframe + delta frame + screen audio frame with zero direct A <-> B link!
        let _ = ma.send_video_frame(&[pb], 77, 1, true, 100, Bytes::from_static(b"\x00\x00\x00\x01idr"));
        let _ = ma.send_video_frame(&[pb], 77, 2, false, 116, Bytes::from_static(b"\x00\x00\x00\x01delta"));
        ma.send_screen_audio(&[pb], 77, 5, b"relayed-game-audio");

        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while std::time::Instant::now() < deadline {
            if video_got.lock().unwrap().len() >= 2
                && screen_audio_got.lock().unwrap().as_slice() == b"relayed-game-audio"
            {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let frames = video_got.lock().unwrap().clone();
        assert_eq!(frames.len(), 2, "expected IDR + P-frame over 1-hop E2E video relay");
        assert_eq!(frames[0], (1, true, b"\x00\x00\x00\x01idr".to_vec()));
        assert_eq!(frames[1], (2, false, b"\x00\x00\x00\x01delta".to_vec()));
        assert_eq!(screen_audio_got.lock().unwrap().as_slice(), b"relayed-game-audio");
        assert!(mb.peer_rtt_ms(&pa).is_some(), "relayed peer should report estimated RTT");
    }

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
        // Force concurrent paths to complete even on a loopback-only machine.
        let local = addrs2.iter().find(|a| a.starts_with("127.0.0.1:")).unwrap();
        m1.connect(p2, vec![local.clone(); 3], fp2);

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

        let image = include_bytes!("../docs/preview.png");
        let b64 = base64::engine::general_purpose::STANDARD;
        assert!(m1.send_packet(
            p2,
            MeshPacket::File {
                id: "image".into(),
                chat_id: "dm:test".into(),
                name: "фото.png".into(),
                mime: "image/png".into(),
                ts: 124,
                data_b64: b64.encode(image),
            }
        ));
        let mut connections = 0;
        let mut got_image = false;
        let mut got_chat = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while std::time::Instant::now() < deadline {
            for ev in m2.drain_events() {
                if matches!(&ev, MeshEvent::PeerConnected(key) if *key == p1) {
                    connections += 1;
                }
                if let MeshEvent::Packet {
                    from,
                    packet: MeshPacket::File { name, data_b64, .. },
                } = &ev
                {
                    assert_eq!(*from, p1);
                    assert_eq!(name, "фото.png");
                    assert_eq!(b64.decode(data_b64).unwrap(), image);
                    got_image = true;
                }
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
            if got_chat && got_image
                && voice_got.lock().unwrap().as_slice() == b"opus-frame"
                && video_got.lock().unwrap().as_slice() == b"\x00\x00\x00\x01h264"
            {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(connections, 1, "duplicate connections replace in-flight transfers");
        assert!(got_chat, "chat packet not delivered");
        assert!(got_image, "original image not delivered");
        assert_eq!(voice_got.lock().unwrap().as_slice(), b"opus-frame");
        assert_eq!(video_got.lock().unwrap().as_slice(), b"\x00\x00\x00\x01h264");
    }

    #[test]
    fn cloud_video_chunking_and_reassembly_roundtrip() {
        let sa = StaticSecret::random_from_rng(OsRng);
        let pa = PublicKey::from(&sa).to_bytes();
        let sb = StaticSecret::random_from_rng(OsRng);
        let pb = PublicKey::from(&sb).to_bytes();

        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let mb = PeerMesh::start(sb.to_bytes(), pb, wake).unwrap();
        mb.set_allowed_peers([pa].into());

        let received = Arc::new(Mutex::new(Vec::<(u32, bool, Vec<u8>)>::new()));
        let rec_clone = received.clone();
        mb.set_video_sink(Some(Arc::new(move |from, call_hash, fid, kf, ts_ms, data| {
            assert_eq!(from, pa);
            assert_eq!(call_hash, 0x1234_5678);
            assert_eq!(ts_ms, 9876);
            rec_clone.lock().unwrap().push((fid, kf, data.to_vec()));
        })));

        // Multi-chunk 105 KB keyframe (3 chunks) sent through CLOUD_KIND_CTRL binary relay format.
        let big_kf: Vec<u8> = (0..105_000).map(|i| (i % 251) as u8).collect();
        let frames = build_cloud_video_frames(
            &sa.to_bytes(),
            &pb,
            0x1234_5678,
            10,
            true,
            9876,
            &big_kf,
        )
        .unwrap();
        assert_eq!(frames.len(), 3);
        for mut f in frames {
            assert!(f.len() <= 65_536, "frame exceeds worker.js MAX_WS_CTRL");
            // Simulate RelayHub rewriting dest_pubkey -> src_pubkey at bytes [1..33].
            f[1..33].copy_from_slice(&pa);
            handle_cloud_binary(&mb.shared, &f);
        }

        // Single-chunk P-frame follows cleanly.
        let small_pf = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9a, 0xbc];
        let p_frames = build_cloud_video_frames(
            &sa.to_bytes(),
            &pb,
            0x1234_5678,
            11,
            false,
            9876,
            &small_pf,
        )
        .unwrap();
        assert_eq!(p_frames.len(), 1);
        for mut f in p_frames {
            f[1..33].copy_from_slice(&pa);
            handle_cloud_binary(&mb.shared, &f);
        }

        let got = received.lock().unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, 10);
        assert!(got[0].1);
        assert_eq!(got[0].2, big_kf);
        assert_eq!(got[1].0, 11);
        assert!(!got[1].1);
        assert_eq!(got[1].2, small_pf);
    }

    #[test]
    fn multi_helper_relay_skips_blackhole_helper_and_upgrades_from_cloud() {
        let sa = StaticSecret::random_from_rng(OsRng);
        let pa = PublicKey::from(&sa).to_bytes();
        let sb = StaticSecret::random_from_rng(OsRng);
        let pb = PublicKey::from(&sb).to_bytes();
        let sh1 = StaticSecret::random_from_rng(OsRng);
        let ph1 = PublicKey::from(&sh1).to_bytes();
        let sh2 = StaticSecret::random_from_rng(OsRng);
        let ph2 = PublicKey::from(&sh2).to_bytes();

        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let ma = PeerMesh::start(sa.to_bytes(), pa, wake.clone()).unwrap();
        let mb = PeerMesh::start(sb.to_bytes(), pb, wake.clone()).unwrap();
        let mh1 = PeerMesh::start(sh1.to_bytes(), ph1, wake.clone()).unwrap();
        let mh2 = PeerMesh::start(sh2.to_bytes(), ph2, wake).unwrap();

        ma.set_allowed_peers([pb, ph1, ph2].into());
        mb.set_allowed_peers([pa, ph1, ph2].into());
        mh1.set_allowed_peers([pa, pb].into());
        mh2.set_allowed_peers([pa, pb].into());

        // Helper 1 is connected ONLY to A (blackhole to B!).
        // Helper 2 is connected to BOTH A and B (working bridge!).
        let (addrs_h1, fp_h1) = mh1.local_candidates();
        let (addrs_h2, fp_h2) = mh2.local_candidates();
        ma.connect(ph1, addrs_h1, fp_h1);
        ma.connect(ph2, addrs_h2.clone(), fp_h2.clone());
        mb.connect(ph2, addrs_h2, fp_h2);

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ma.is_direct(&ph1)
            || !ma.is_direct(&ph2)
            || !mb.is_direct(&ph2)
            || !mh2.is_direct(&pa)
            || !mh2.is_direct(&pb)
        {
            assert!(std::time::Instant::now() < deadline, "helpers failed to connect");
            thread::sleep(Duration::from_millis(20));
        }

        // Put blackhole Helper 1 FIRST in A's helper list, and simulate A previously stuck on Cloud!
        ma.set_relay_helpers([(pb, vec![ph1, ph2])].into());
        mb.set_relay_helpers([(pa, vec![ph1, ph2])].into());
        ma.shared.note_relayed(pb, RelayRoute::Cloud);

        let voice_got = Arc::new(Mutex::new(Vec::<u8>::new()));
        let vg = voice_got.clone();
        mb.set_voice_sink(Some(Arc::new(move |from, is_screen, _hash, seq, data| {
            if from == pa && !is_screen && seq == 25 {
                *vg.lock().unwrap() = data.to_vec();
            }
        })));

        // Even while A's learned route is `Cloud`, CallJoin + periodic voice probe (seq % 25 == 0)
        // must fan out past blackhole Helper 1 to Helper 2 and deliver to B!
        assert!(ma.send_packet(
            pb,
            MeshPacket::CallJoin {
                call_id: "call:srv:s:v".into(),
                chat_id: "srv:s:v".into(),
                seq: 1,
            }
        ));
        ma.send_voice(&[pb], 99, 25, b"escaped-cloud-opus");

        let mut got_join = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while std::time::Instant::now() < deadline {
            for ev in mb.drain_events() {
                if let MeshEvent::Packet {
                    from,
                    packet: MeshPacket::CallJoin { .. },
                } = ev
                    && from == pa
                {
                    got_join = true;
                }
            }
            if got_join && voice_got.lock().unwrap().as_slice() == b"escaped-cloud-opus" {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(got_join, "CallJoin failed to bypass blackhole helper H1 via H2");
        assert_eq!(voice_got.lock().unwrap().as_slice(), b"escaped-cloud-opus");
        assert!(matches!(
            mb.shared.learned_relay_route(&pa),
            Some(RelayRoute::Peer(h)) if h == ph2
        ));
        // A stray delayed Cloud packet must NOT downgrade B's fresh proven 1-hop Peer(H2) route!
        mb.shared.note_relayed(pa, RelayRoute::Cloud);
        assert!(matches!(
            mb.shared.learned_relay_route(&pa),
            Some(RelayRoute::Peer(h)) if h == ph2
        ));
    }
}

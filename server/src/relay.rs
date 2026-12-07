use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use axum::{
    Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    response::Response,
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::{Semaphore, mpsc};

const MAX_DATAGRAM: usize = 1232;
const MAX_GUESTS: usize = 4;
const MAX_RELAY_SESSIONS: usize = 5;
const MAX_ROOMS: usize = 32;
const ROOM_BYTES_PER_SECOND: f64 = 1_000_000.0;
const ROOM_BURST: f64 = 64_000.0;
const BYTES_PER_SECOND: f64 = 3_000_000.0;
const BURST: f64 = 160_000.0;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(20);
const LIVENESS_TIMEOUT_SECS: u64 = 45;
const WRITE_BATCH: usize = 16;

type Key = [u8; 32];
type Queue = mpsc::Sender<Message>;

async fn report_full(socket: &mut WebSocket) {
    let _ = send_one(socket, Message::Binary(b"RelayFull".to_vec().into())).await;
    let _ = send_one(socket, Message::Close(None)).await;
}

struct Room {
    host: Queue,
    guests: HashMap<u32, Queue>,
    budget: Budget,
}

struct Budget {
    remaining: f64,
    updated: Instant,
}

impl Budget {
    fn new(burst: f64) -> Self {
        Self {
            remaining: burst,
            updated: Instant::now(),
        }
    }

    fn refill(&mut self, rate: f64, burst: f64) {
        let now = Instant::now();
        self.remaining =
            (self.remaining + now.duration_since(self.updated).as_secs_f64() * rate).min(burst);
        self.updated = now;
    }

    fn has(&mut self, bytes: usize, rate: f64, burst: f64) -> bool {
        self.refill(rate, burst);
        self.remaining >= bytes as f64
    }

    fn deduct(&mut self, bytes: usize) {
        self.remaining = (self.remaining - bytes as f64).max(0.0);
    }
}

struct Relay {
    rooms: Mutex<HashMap<Key, Room>>,
    sockets: Semaphore,
    rejects: Semaphore,
    next_guest: AtomicU32,
    budget: Mutex<Budget>,
}

pub fn router() -> Router {
    Router::new()
        .route("/relay", get(upgrade))
        .with_state(Arc::new(Relay {
            rooms: Mutex::new(HashMap::new()),
            sockets: Semaphore::new(48),
            rejects: Semaphore::new(16),
            next_guest: AtomicU32::new(1),
            budget: Mutex::new(Budget::new(BURST)),
        }))
}

async fn upgrade(State(relay): State<Arc<Relay>>, ws: WebSocketUpgrade) -> Response {
    ws.max_message_size(MAX_DATAGRAM + 4)
        .max_frame_size(MAX_DATAGRAM + 4)
        .write_buffer_size(0)
        .max_write_buffer_size(128 * 1024)
        .on_upgrade(move |socket| serve(relay, socket))
}

async fn send_one(socket: &mut WebSocket, msg: Message) -> bool {
    matches!(
        tokio::time::timeout(Duration::from_secs(2), socket.send(msg)).await,
        Ok(Ok(()))
    )
}

async fn serve(relay: Arc<Relay>, mut socket: WebSocket) {
    let Ok(_permit) = relay.sockets.try_acquire() else {
        if let Ok(_reject_permit) = relay.rejects.try_acquire() {
            report_full(&mut socket).await;
        }
        return;
    };
    let Ok(Some(Ok(Message::Binary(hello)))) =
        tokio::time::timeout(Duration::from_secs(4), socket.next()).await
    else {
        return;
    };
    let Ok(key) = <Key>::try_from(hello.get(1..).unwrap_or_default()) else {
        return;
    };
    let (outgoing, mut receive) = mpsc::channel(32);
    // Zero is the host, nonzero IDs name guests inside this room only.
    let id = {
        let mut rooms = relay.rooms.lock().unwrap_or_else(|e| e.into_inner());
        match hello[0] {
            0 if !rooms.contains_key(&key) => {
                if rooms.len() >= MAX_ROOMS {
                    None
                } else {
                    rooms.insert(
                        key,
                        Room {
                            host: outgoing,
                            guests: HashMap::new(),
                            budget: Budget::new(ROOM_BURST),
                        },
                    );
                    Some(0)
                }
            }
            1 => {
                let active = rooms
                    .values()
                    .filter(|room| !room.guests.is_empty())
                    .count();
                let Some(room) = rooms.get_mut(&key) else {
                    return;
                };
                if room.guests.len() >= MAX_GUESTS
                    || (room.guests.is_empty() && active >= MAX_RELAY_SESSIONS)
                {
                    None
                } else {
                    let id = relay.next_guest.fetch_add(1, Ordering::Relaxed);
                    if id == 0 || room.guests.contains_key(&id) {
                        return;
                    }
                    room.guests.insert(id, outgoing);
                    Some(id)
                }
            }
            _ => return,
        }
    };

    let Some(id) = id else {
        if let Ok(_reject_permit) = relay.rejects.try_acquire() {
            report_full(&mut socket).await;
        }
        return;
    };

    if send_one(&mut socket, Message::Binary(b"ready"[..].to_vec().into())).await {
        let (mut ws_tx, mut ws_rx) = socket.split();
        let started = Instant::now();
        let last_seen = Arc::new(AtomicU64::new(0));
        let (pong_tx, mut pong_rx) = mpsc::channel::<axum::body::Bytes>(8);

        let reader_seen = last_seen.clone();
        let reader_relay = relay.clone();
        let reader = async move {
            while let Some(incoming) = ws_rx.next().await {
                match incoming {
                    Ok(Message::Binary(packet)) => {
                        reader_seen.store(started.elapsed().as_secs(), Ordering::Relaxed);
                        forward(&reader_relay, &key, id, packet);
                    }
                    Ok(Message::Ping(payload)) => {
                        reader_seen.store(started.elapsed().as_secs(), Ordering::Relaxed);
                        let _ = pong_tx.try_send(payload);
                    }
                    Ok(Message::Pong(_)) => {
                        reader_seen.store(started.elapsed().as_secs(), Ordering::Relaxed);
                    }
                    _ => break,
                }
            }
        };

        let writer_seen = last_seen.clone();
        let writer = async move {
            let mut heartbeat = tokio::time::interval_at(
                tokio::time::Instant::now() + HEARTBEAT_INTERVAL,
                HEARTBEAT_INTERVAL,
            );
            loop {
                tokio::select! {
                    biased;
                    Some(payload) = pong_rx.recv() => {
                        if tokio::time::timeout(Duration::from_secs(2), ws_tx.send(Message::Pong(payload)))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    _ = heartbeat.tick() => {
                        let idle = started.elapsed().as_secs().saturating_sub(writer_seen.load(Ordering::Relaxed));
                        if idle > LIVENESS_TIMEOUT_SECS {
                            break;
                        }
                        if tokio::time::timeout(Duration::from_secs(2), ws_tx.send(Message::Ping(Vec::new().into())))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    outgoing = receive.recv() => {
                        let Some(first) = outgoing else { break };
                        if ws_tx.feed(first).await.is_err() {
                            break;
                        }
                        for _ in 1..WRITE_BATCH {
                            match receive.try_recv() {
                                Ok(more) => {
                                    if ws_tx.feed(more).await.is_err() {
                                        return;
                                    }
                                }
                                Err(_) => break,
                            }
                        }
                        if !matches!(
                            tokio::time::timeout(Duration::from_secs(2), ws_tx.flush()).await,
                            Ok(Ok(()))
                        ) {
                            break;
                        }
                    }
                }
            }
        };

        tokio::select! {
            _ = reader => {}
            _ = writer => {}
        }
    }

    let notify_host = {
        let mut rooms = relay.rooms.lock().unwrap_or_else(|e| e.into_inner());
        if id == 0 {
            rooms.remove(&key);
            None
        } else if let Some(room) = rooms.get_mut(&key)
            && room.guests.remove(&id).is_some()
        {
            Some(room.host.clone())
        } else {
            None
        }
    };
    if let Some(host) = notify_host {
        let _ = tokio::time::timeout(
            Duration::from_millis(250),
            host.send(Message::Binary(id.to_be_bytes().to_vec().into())),
        )
        .await;
    }
}

fn forward(relay: &Relay, key: &Key, id: u32, packet: axum::body::Bytes) {
    let mut rooms = relay.rooms.lock().unwrap_or_else(|e| e.into_inner());
    let Some(room) = rooms.get_mut(key) else {
        return;
    };
    let (target, datagram) = if id == 0 {
        if packet.len() <= 4 {
            return;
        }
        let peer = u32::from_be_bytes(packet[..4].try_into().unwrap());
        let Some(target) = room.guests.get(&peer) else {
            return;
        };
        (target, packet.slice(4..))
    } else {
        if packet.is_empty() || packet.len() > MAX_DATAGRAM || !room.guests.contains_key(&id) {
            return;
        }
        let mut datagram = Vec::with_capacity(packet.len() + 4);
        datagram.extend_from_slice(&id.to_be_bytes());
        datagram.extend_from_slice(&packet);
        (&room.host, datagram.into())
    };
    let bytes = datagram.len() + 48;
    if datagram.len() <= MAX_DATAGRAM + 4 {
        let mut global = relay.budget.lock().unwrap_or_else(|e| e.into_inner());
        if room.budget.has(bytes, ROOM_BYTES_PER_SECOND, ROOM_BURST)
            && global.has(bytes, BYTES_PER_SECOND, BURST)
        {
            room.budget.deduct(bytes);
            global.deduct(bytes);
            drop(global);
            let _ = target.try_send(Message::Binary(datagram));
        }
    }
}

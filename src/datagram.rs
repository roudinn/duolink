use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use bytes::{Bytes, BytesMut};
use quinn::{Connection, SendDatagramError};
use tokio::sync::Notify;

// The local socket buffer also has room for oversized packets so Windows can
// report them without ending the forwarding task.
pub(crate) const LOCAL_PACKET: usize = 2048;
/// Keep video queue tight (~1-2 frames) so stale video is head-dropped instead
/// of building hundreds of milliseconds of bufferbloat.
const VIDEO_QUEUE: usize = 96;
const URGENT_QUEUE: usize = 128;
const URGENT_RESERVE: usize = 8 * 1024;
/// Drop a stalled video packet if Quinn's send buffer stays saturated this long.
const VIDEO_WAIT_LIMIT: Duration = Duration::from_millis(8);

/// Each producer owns its slabs. Quinn gets reference-counted slices, and a
/// slab can be reused once all its slices have left the send queue.
pub(crate) struct PacketPool {
    slabs: Vec<BytesMut>,
    current: usize,
}

impl PacketPool {
    pub fn new(video: bool) -> Self {
        let (count, size) = if video { (16, 32 << 10) } else { (8, 16 << 10) };
        let slabs = (0..count).map(|_| {
            let mut slab = BytesMut::with_capacity(size);
            // Promote the slab to shared storage once, before receiving UDP.
            drop(slab.split_to(0));
            slab
        }).collect();
        Self { slabs, current: 0 }
    }

    pub fn packet(&mut self, port: u16, payload: &[u8]) -> Option<Bytes> {
        let len = 2 + payload.len();
        for _ in 0..self.slabs.len() {
            let slab = &mut self.slabs[self.current];
            if slab.try_reclaim(len) {
                slab.extend_from_slice(&port.to_be_bytes());
                slab.extend_from_slice(payload);
                return Some(slab.split_to(len).freeze());
            }
            self.current = (self.current + 1) % self.slabs.len();
        }
        None
    }

    /// Allocates directly on the heap if all slabs are temporarily pinned.
    pub fn packet_or_alloc(&mut self, port: u16, payload: &[u8]) -> Bytes {
        if let Some(packet) = self.packet(port, payload) {
            return packet;
        }
        let mut buf = Vec::with_capacity(2 + payload.len());
        buf.extend_from_slice(&port.to_be_bytes());
        buf.extend_from_slice(payload);
        Bytes::from(buf)
    }
}

/// Audio, ENet and pings can enter Quinn even while a video send waits
/// for space. Video has its own bounded queue and never blocks a UDP reader.
pub(crate) struct DatagramSender {
    conn: Connection,
    queues: Mutex<Queues>,
    ready: Notify,
    urgent: Notify,
}

struct Queues {
    urgent: VecDeque<Bytes>,
    video: VecDeque<Bytes>,
    video_in_flight: bool,
}

impl DatagramSender {
    pub fn new(conn: Connection) -> Arc<Self> {
        Arc::new(Self {
            conn,
            queues: Mutex::new(Queues {
                urgent: VecDeque::with_capacity(URGENT_QUEUE),
                video: VecDeque::with_capacity(VIDEO_QUEUE),
                video_in_flight: false,
            }),
            ready: Notify::new(),
            urgent: Notify::new(),
        })
    }

    pub fn enqueue(&self, pool: &mut PacketPool, port: u16, payload: &[u8], urgent: bool) {
        // Urgent traffic (audio, controller input) must never be silently
        // tail-dropped if a slab is still pinned by an earlier queued packet.
        let packet = if urgent {
            pool.packet_or_alloc(port, payload)
        } else {
            let Some(packet) = pool.packet(port, payload) else {
                super::tunnel::record_drop();
                return;
            };
            packet
        };
        let mut queues = self.queues.lock().unwrap();
        if !urgent && !queues.video_in_flight && queues.urgent.is_empty() && queues.video.is_empty() {
            // Claim in-flight status before dropping the lock so neither
            // run() nor another producer can overtake this video packet, and
            // never call into Quinn's state mutex while holding queues.
            queues.video_in_flight = true;
            drop(queues);
            let cost = packet.len() + std::mem::size_of::<Bytes>();
            if self.conn.datagram_send_buffer_space() >= cost + URGENT_RESERVE {
                let _ = sent_ok(self.conn.send_datagram(packet));
                let mut queues = self.queues.lock().unwrap();
                queues.video_in_flight = false;
                let has_more = !queues.urgent.is_empty() || !queues.video.is_empty();
                drop(queues);
                if has_more {
                    self.ready.notify_one();
                }
                return;
            }
            let mut queues = self.queues.lock().unwrap();
            queues.video_in_flight = false;
            if queues.video.len() == VIDEO_QUEUE {
                queues.video.pop_front();
                super::tunnel::record_drop();
            }
            queues.video.push_front(packet);
            drop(queues);
            self.ready.notify_one();
            return;
        }
        let (queue, limit) = if urgent { (&mut queues.urgent, URGENT_QUEUE) } else { (&mut queues.video, VIDEO_QUEUE) };
        if queue.len() == limit {
            queue.pop_front();
            super::tunnel::record_drop();
        }
        queue.push_back(packet);
        drop(queues);
        if urgent {
            self.urgent.notify_one();
        }
        self.ready.notify_one();
    }

    pub async fn run(&self) {
        let conn = &self.conn;
        loop {
            let ready = self.ready.notified();
            let next = {
                let mut queues = self.queues.lock().unwrap();
                if let Some(packet) = queues.urgent.pop_front() {
                    Some((packet, true))
                } else if !queues.video_in_flight {
                    if let Some(packet) = queues.video.pop_front() {
                        queues.video_in_flight = true;
                        Some((packet, false))
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            let Some((packet, urgent)) = next else {
                tokio::select! {
                    _ = ready => continue,
                    _ = conn.closed() => return,
                }
            };
            if urgent {
                if !sent_ok(conn.send_datagram(packet)) {
                    return;
                }
            } else {
                let ok = self.send_video(conn, packet).await;
                self.queues.lock().unwrap().video_in_flight = false;
                if !ok {
                    return;
                }
            }
            tokio::task::consume_budget().await;
        }
    }

    /// Sends a video datagram without consuming `URGENT_RESERVE`.
    /// While Quinn's buffer is saturated, urgent traffic keeps flowing and
    /// stale video packets are dropped promptly instead of queueing behind
    /// `send_datagram_wait`.
    async fn send_video(&self, conn: &Connection, packet: Bytes) -> bool {
        let needed = packet.len() + std::mem::size_of::<Bytes>() + URGENT_RESERVE;
        let deadline = Instant::now() + VIDEO_WAIT_LIMIT;
        loop {
            if conn.close_reason().is_some() {
                return false;
            }
            loop {
                let urgent = self.queues.lock().unwrap().urgent.pop_front();
                let Some(urgent) = urgent else { break };
                if !sent_ok(conn.send_datagram(urgent)) {
                    return false;
                }
                tokio::task::consume_budget().await;
            }
            if conn.datagram_send_buffer_space() >= needed {
                return sent_ok(conn.send_datagram(packet));
            }
            let backlog = self.queues.lock().unwrap().video.len();
            if Instant::now() >= deadline || backlog >= VIDEO_QUEUE / 2 {
                super::tunnel::record_drop();
                return true;
            }
            let urgent = self.urgent.notified();
            tokio::select! {
                biased;
                _ = conn.closed() => return false,
                _ = urgent => continue,
                _ = tokio::time::sleep(Duration::from_millis(1)) => continue,
            }
        }
    }
}

fn sent_ok(result: Result<(), SendDatagramError>) -> bool {
    match result {
        Ok(()) => true,
        Err(SendDatagramError::ConnectionLost(_)) => false,
        Err(_) => {
            super::tunnel::record_drop();
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_pool_preserves_live_slices_and_reuses_slabs() {
        let mut pool = PacketPool::new(false);
        let bytes = [17; LOCAL_PACKET - 2];
        let first = pool.packet(1234, &bytes).unwrap();
        let pointer = first.as_ptr();
        assert!(pool.packet(1234, &bytes).is_some());
        for _ in 0..1024 {
            assert!(pool.packet(4321, &[99; LOCAL_PACKET - 2]).is_some());
        }
        assert_eq!(&first[..2], &1234u16.to_be_bytes());
        assert_eq!(&first[2..], &bytes);
        drop(first);
        pool.current = 0;
        while pool.slabs[0].capacity() >= LOCAL_PACKET {
            drop(pool.packet(1234, &bytes));
        }
        assert_eq!(pool.packet(1234, &bytes).unwrap().as_ptr(), pointer);
    }
}

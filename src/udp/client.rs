use std::collections::{HashMap, VecDeque};
use std::future::{poll_fn, Future};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use awak::{
    net::UdpSocket,
    time::{interval, timeout},
};
use bytes::{Bytes, BytesMut};
use futures_channel::mpsc;
use futures_util::stream::Stream;

use super::{
    frame::{poll_flush, Batch, Reader, BATCH_PACKETS},
    poll_enqueue, Datagram, HEADER, IDLE_TIMEOUT, MAX_PAYLOAD, POOLED, POOL_QUEUE, RECV_SIZE,
};
use crate::{config, Connection};

type StreamFlows = Arc<Mutex<HashMap<u64, StreamFlow>>>;
type OverflowQueue = VecDeque<(u64, Option<Datagram>)>;

const RECV_ARENA_SIZE: usize = 64 * 1024;

/// Client-side UDP listener and pooled HTTP/2 stream coordinator.
pub(crate) struct Client {
    local_addr: SocketAddr,
    table: Arc<Mutex<RoutingTable>>,
}

impl Client {
    pub(crate) fn from_config(config: &config::Client) -> io::Result<Self> {
        Ok(Self {
            local_addr: config.local_addr,
            table: Arc::new(Mutex::new(RoutingTable::new(config.udp_streams()?))),
        })
    }

    pub(crate) async fn listen(self, connection: Connection) -> io::Result<()> {
        let socket = Arc::new(UdpSocket::bind(self.local_addr)?);
        self.spawn_sweeper();

        let mut recv = RecvBatch::new();
        let mut overflow = OverflowQueue::new();

        poll_fn(|cx| loop {
            ready!(self.poll_overflow(&mut overflow, cx));
            ready!(recv.poll(&socket, cx))?;
            self.dispatch(&connection, &socket, recv.packets.drain(..), &mut overflow);
        })
        .await
    }

    fn spawn_sweeper(&self) {
        let table = Arc::downgrade(&self.table);
        awak::spawn(async move {
            let mut ticks = interval(Duration::from_secs(1));
            loop {
                ticks.tick().await;
                let Some(table) = table.upgrade() else {
                    break;
                };
                table.lock().unwrap().sweep_idle(IDLE_TIMEOUT);
            }
        })
        .detach();
    }

    fn spawn_stream(
        &self,
        connection: &Connection,
        socket: &Arc<UdpSocket>,
        id: u64,
        rx: mpsc::Receiver<Datagram>,
        flows: StreamFlows,
    ) {
        let table = Arc::downgrade(&self.table);
        let connection = connection.clone();
        let socket = Arc::clone(socket);

        awak::spawn(async move {
            if let Err(e) = Relay::run(connection, socket, flows, rx).await {
                log::debug!("UDP client stream ended: {e}");
            }
            if let Some(table) = table.upgrade() {
                table.lock().unwrap().remove_stream(id);
            }
        })
        .detach();
    }

    fn dispatch(
        &self,
        connection: &Connection,
        socket: &Arc<UdpSocket>,
        packets: impl Iterator<Item = (SocketAddr, Bytes)>,
        overflow: &mut OverflowQueue,
    ) {
        let now = Instant::now();
        let mut table = self.table.lock().unwrap();

        for (peer, payload) in packets {
            let (id, stream_id, spawned) = table.route(peer, now);
            if let Some((rx, flows)) = spawned {
                self.spawn_stream(connection, socket, stream_id, rx, flows);
            }

            let packet = Datagram { id, payload };

            // Preserve per-stream FIFO ordering if an earlier packet in this batch overflowed.
            if overflow.iter().any(|(id, _)| *id == stream_id) {
                overflow.push_back((stream_id, Some(packet)));
                continue;
            }

            let Some(stream) = table.streams.get_mut(&stream_id) else {
                continue;
            };
            if let Err(err) = stream.tx.try_send(packet) {
                if err.is_full() {
                    overflow.push_back((stream_id, Some(err.into_inner())));
                } else {
                    log::debug!("UDP client stream {stream_id} closed");
                    table.remove_stream(stream_id);
                }
            }
        }
    }

    fn poll_overflow(&self, overflow: &mut OverflowQueue, cx: &mut Context<'_>) -> Poll<()> {
        while let Some(&mut (stream_id, ref mut pending)) = overflow.front_mut() {
            ready!(self.poll_send(stream_id, pending, cx));
            overflow.pop_front();
        }
        Poll::Ready(())
    }

    fn poll_send(
        &self,
        stream_id: u64,
        pending: &mut Option<Datagram>,
        cx: &mut Context<'_>,
    ) -> Poll<()> {
        let mut table = self.table.lock().unwrap();
        let Some(stream) = table.streams.get_mut(&stream_id) else {
            return Poll::Ready(());
        };
        if let Err(e) = ready!(poll_enqueue(&mut stream.tx, pending, cx)) {
            log::debug!("UDP client packet for stream {stream_id}: {e}");
            table.remove_stream(stream_id);
        }
        Poll::Ready(())
    }
}

/// Per-stream reply lookup entry avoiding global [`RoutingTable`] locking on outbound replies.
struct StreamFlow {
    peer: SocketAddr,
    last_active: Instant,
}

/// Active client UDP session bound to a specific pooled HTTP/2 stream.
struct Flow {
    id: u64,
    stream: u64,
    last_active: Instant,
}

/// Pooled HTTP/2 stream sender paired with its sharded reply table.
struct PooledStream {
    tx: mpsc::Sender<Datagram>,
    flows: StreamFlows,
}

/// Client-side routing table mapping local peer addresses onto pooled HTTP/2 streams.
struct RoutingTable {
    peers: HashMap<SocketAddr, Flow>,
    streams: HashMap<u64, PooledStream>,
    pool: Vec<Option<u64>>,
    next_id: u64,
}

impl RoutingTable {
    fn new(streams: usize) -> Self {
        Self {
            peers: HashMap::new(),
            streams: HashMap::new(),
            pool: vec![None; streams],
            next_id: 0,
        }
    }

    fn remove_stream(&mut self, id: u64) {
        if self.streams.remove(&id).is_some() {
            if let Some(slot) = self.pool.iter_mut().find(|slot| **slot == Some(id)) {
                *slot = None;
            }
            // Drop sessions pinned to the closed stream so new packets allocate a fresh session ID.
            self.peers.retain(|_, flow| flow.stream != id);
        }
    }

    fn route(
        &mut self,
        peer: SocketAddr,
        now: Instant,
    ) -> (u64, u64, Option<(mpsc::Receiver<Datagram>, StreamFlows)>) {
        if let Some(flow) = self.peers.get_mut(&peer) {
            flow.last_active = now;
            return (flow.id, flow.stream, None);
        }

        let id = self.next_id;
        self.next_id = id.wrapping_add(1);

        // Assign the session to a pooled stream slot, creating the stream lazily if empty.
        let slot = (id % self.pool.len() as u64) as usize;
        let (stream_id, spawned) = match self.pool[slot] {
            Some(stream_id) => (stream_id, None),
            None => {
                let (tx, rx) = mpsc::channel(POOL_QUEUE);
                let flows = Arc::new(Mutex::new(HashMap::new()));
                self.streams.insert(
                    id,
                    PooledStream {
                        tx,
                        flows: flows.clone(),
                    },
                );
                self.pool[slot] = Some(id);
                (id, Some((rx, flows)))
            }
        };

        // Register in the stream's reply table before any outbound packet is queued.
        if let Some(entry) = self.streams.get(&stream_id) {
            entry.flows.lock().unwrap().insert(
                id,
                StreamFlow {
                    peer,
                    last_active: now,
                },
            );
        }
        self.peers.insert(
            peer,
            Flow {
                id,
                stream: stream_id,
                last_active: now,
            },
        );
        (id, stream_id, spawned)
    }

    fn sweep_idle(&mut self, idle: Duration) {
        let now = Instant::now();
        let mut evicted: Vec<_> = self
            .peers
            .iter()
            .filter(|(_, flow)| now.saturating_duration_since(flow.last_active) >= idle)
            .map(|(&peer, flow)| (flow.stream, flow.id, peer))
            .collect();
        if evicted.is_empty() {
            return;
        }
        evicted.sort_unstable_by_key(|(stream_id, ..)| *stream_id);

        for chunk in evicted.chunk_by(|a, b| a.0 == b.0) {
            let stream_id = chunk[0].0;
            let mut map = self
                .streams
                .get(&stream_id)
                .map(|stream| stream.flows.lock().unwrap());

            for &(_, id, peer) in chunk {
                if let Some(flows) = map.as_deref_mut() {
                    if let Some(flow) = flows.get(&id) {
                        if now.saturating_duration_since(flow.last_active) < idle {
                            if let Some(entry) = self.peers.get_mut(&peer) {
                                entry.last_active = flow.last_active;
                            }
                            continue;
                        }
                    }
                    flows.remove(&id);
                }
                self.peers.remove(&peer);
            }
        }
    }
}

/// Reusable scratch buffer and arena for batching inbound UDP datagrams off the socket.
struct RecvBatch {
    buf: Vec<u8>,
    arena: BytesMut,
    packets: Vec<(SocketAddr, Bytes)>,
}

impl RecvBatch {
    fn new() -> Self {
        Self {
            buf: vec![0; RECV_SIZE],
            arena: BytesMut::with_capacity(RECV_ARENA_SIZE),
            packets: Vec::new(),
        }
    }

    fn push(&mut self, (len, peer): (usize, SocketAddr)) {
        if len > MAX_PAYLOAD {
            return;
        }
        if self.arena.capacity() < len {
            self.arena.reserve(RECV_ARENA_SIZE.max(len));
        }
        self.arena.extend_from_slice(&self.buf[..len]);
        self.packets.push((peer, self.arena.split().freeze()));
    }

    fn poll(&mut self, socket: &UdpSocket, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.packets.clear();
        let first = ready!(socket.poll_recv_from(cx, &mut self.buf))?;
        self.push(first);

        while let Poll::Ready(packet) = socket.poll_recv_from(cx, &mut self.buf) {
            self.push(packet?);
        }

        Poll::Ready(Ok(()))
    }
}

/// Batches queued datagrams for one stream into coalesced HTTP/2 `DATA` frames.
struct Outbound {
    rx: mpsc::Receiver<Datagram>,
    send: h2::SendStream<Bytes>,
    batch: Batch,
    flushing: Option<Bytes>,
    closed: bool,
}

impl Outbound {
    fn new(rx: mpsc::Receiver<Datagram>, send: h2::SendStream<Bytes>) -> Self {
        Self {
            rx,
            send,
            batch: Batch::default(),
            flushing: None,
            closed: false,
        }
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            if let Some(chunk) = &mut self.flushing {
                ready!(poll_flush(chunk, &mut self.send, cx))?;
                self.flushing = None;
            }
            if self.closed {
                return Poll::Ready(Ok(()));
            }

            let Some(first) = ready!(Pin::new(&mut self.rx).poll_next(cx)) else {
                return Poll::Ready(Ok(()));
            };
            self.batch.push(first.id, &first.payload);

            let mut batched = 1;
            while self.batch.can_append() && batched < BATCH_PACKETS {
                match Pin::new(&mut self.rx).poll_next(cx) {
                    Poll::Ready(Some(packet)) => {
                        self.batch.push(packet.id, &packet.payload);
                        batched += 1;
                    }
                    Poll::Ready(None) => {
                        self.closed = true;
                        break;
                    }
                    Poll::Pending => break,
                }
            }

            self.flushing = Some(self.batch.take());
        }
    }
}

/// Decodes HTTP/2 reply datagrams for one stream and sends them to local peers.
struct Inbound {
    socket: Arc<UdpSocket>,
    flows: StreamFlows,
    reader: Reader,
    pending: Option<(SocketAddr, Bytes)>,
}

impl Inbound {
    fn new(socket: Arc<UdpSocket>, flows: StreamFlows, body: h2::RecvStream) -> Self {
        Self {
            socket,
            flows,
            reader: Reader::new(body),
            pending: None,
        }
    }

    fn poll_pending(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if let Some((peer, payload)) = &self.pending {
            if let Err(e) = ready!(self.socket.poll_send_to(cx, payload, *peer)) {
                log::debug!("UDP client reply to {peer}: {e}");
            }
            self.pending = None;
        }
        Poll::Ready(())
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.poll_pending(cx));

        loop {
            let Some(packet) = ready!(self.reader.poll_next(cx))? else {
                return Poll::Ready(Ok(()));
            };
            let peer = {
                let mut flows = self.flows.lock().unwrap();
                flows.get_mut(&packet.id).map(|flow| {
                    flow.last_active = Instant::now();
                    flow.peer
                })
            };
            if let Some(peer) = peer {
                self.pending = Some((peer, packet.payload));
                ready!(self.poll_pending(cx));
            }
        }
    }
}

/// Single `Future` driving concurrent [`Outbound`] and [`Inbound`] progress for a pooled stream.
struct Relay {
    outbound: Outbound,
    inbound: Inbound,
}

impl Relay {
    async fn run(
        connection: Connection,
        socket: Arc<UdpSocket>,
        flows: StreamFlows,
        rx: mpsc::Receiver<Datagram>,
    ) -> io::Result<()> {
        let mut request = http::Request::new(());
        request
            .headers_mut()
            .insert(HEADER, http::HeaderValue::from_static(POOLED));

        let (mut send, response) =
            timeout(Duration::from_secs(3), connection.request(request)).await??;
        if !response.status().is_success()
            || response
                .headers()
                .get(HEADER)
                .is_none_or(|value| value != POOLED)
        {
            send.send_reset(h2::Reason::CANCEL);
            return Err(io::Error::other("server did not accept UDP protocol"));
        }

        let mut relay = Self {
            outbound: Outbound::new(rx, send),
            inbound: Inbound::new(socket, flows, response.into_body()),
        };
        let result = (&mut relay).await;
        relay.outbound.send.send_reset(h2::Reason::CANCEL);
        result
    }
}

impl Future for Relay {
    type Output = io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Poll::Ready(res) = self.outbound.poll(cx) {
            return Poll::Ready(res);
        }
        self.inbound.poll(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::time::{Duration, Instant};

    use super::RoutingTable;

    #[test]
    fn routing_table_evicts_only_idle_peers() {
        let mut table = RoutingTable::new(2);
        let stale: SocketAddr = (Ipv4Addr::LOCALHOST, 1001).into();
        let active: SocketAddr = (Ipv4Addr::LOCALHOST, 1002).into();
        let old = Instant::now() - Duration::from_secs(10);

        let (stale_id, stale_stream, _) = table.route(stale, old);
        let (active_id, active_stream, _) = table.route(active, old);

        // Simulate inbound reply activity refreshing `active` on its sharded stream map.
        let now = Instant::now();
        table
            .streams
            .get(&active_stream)
            .unwrap()
            .flows
            .lock()
            .unwrap()
            .get_mut(&active_id)
            .unwrap()
            .last_active = now;

        table.sweep_idle(Duration::from_secs(5));

        assert!(!table.peers.contains_key(&stale));
        assert!(!table.streams[&stale_stream]
            .flows
            .lock()
            .unwrap()
            .contains_key(&stale_id));
        assert!(table.peers.contains_key(&active));
        assert!(table.streams[&active_stream]
            .flows
            .lock()
            .unwrap()
            .contains_key(&active_id));
    }
}

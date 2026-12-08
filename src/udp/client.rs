use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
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
    idle_timeout, poll_enqueue, pool_streams, sweep_interval, Datagram, HEADER, MAX_PAYLOAD,
    POOLED, POOL_QUEUE, RECV_SIZE,
};
use crate::{config, connection::Connection};

type StreamFlows = Arc<Mutex<HashMap<u64, StreamFlow>>>;
type OverflowQueue = VecDeque<(u64, Option<Datagram>)>;

const RECV_ARENA_SIZE: usize = 64 * 1024;

/// Bound client-side UDP listener and pooling parameters.
pub(crate) struct Client {
    socket: UdpSocket,
    idle: Duration,
    streams: usize,
}

impl Client {
    pub(crate) fn bind(config: &config::Client) -> io::Result<Self> {
        let idle = idle_timeout(config.udp_idle_secs)?;
        let streams = pool_streams(config.udp_streams)?;
        Ok(Self {
            socket: UdpSocket::bind(config.local_addr)?,
            idle,
            streams,
        })
    }
}

pub(crate) async fn run(client: Client, connection: Connection) -> io::Result<()> {
    let Client {
        socket,
        idle,
        streams,
    } = client;

    let pool = StreamPool::new(connection, Arc::new(socket), streams);
    spawn_idle_sweeper(&pool.table, idle);

    Ingress {
        pool,
        recv: RecvBatch::new(),
        overflow: OverflowQueue::new(),
    }
    .await
}

fn spawn_idle_sweeper(table: &Arc<Mutex<RoutingTable>>, idle: Duration) {
    let table = Arc::downgrade(table);
    awak::spawn(async move {
        let mut ticks = interval(sweep_interval(idle));
        loop {
            ticks.tick().await;
            let Some(table) = table.upgrade() else {
                break;
            };
            table.lock().unwrap().sweep_idle(idle);
        }
    })
    .detach();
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

/// Coordinates pooled HTTP/2 stream lifecycle and datagram dispatch from the UDP listener.
struct StreamPool {
    connection: Connection,
    socket: Arc<UdpSocket>,
    table: Arc<Mutex<RoutingTable>>,
}

impl StreamPool {
    fn new(connection: Connection, socket: Arc<UdpSocket>, streams: usize) -> Self {
        Self {
            connection,
            socket,
            table: Arc::new(Mutex::new(RoutingTable::new(streams))),
        }
    }

    fn spawn_stream(
        &self,
        id: u64,
        rx: mpsc::Receiver<Datagram>,
        flows: StreamFlows,
        table: &Weak<Mutex<RoutingTable>>,
    ) {
        let table = table.clone();
        let connection = self.connection.clone();
        let socket = Arc::clone(&self.socket);

        awak::spawn(async move {
            if let Err(e) = run_stream(connection, socket, flows, rx).await {
                log::debug!("UDP client stream ended: {e}");
            }
            if let Some(table) = table.upgrade() {
                table.lock().unwrap().remove_stream(id);
            }
        })
        .detach();
    }

    fn poll_enqueue(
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

    fn dispatch(
        &self,
        packets: impl Iterator<Item = (SocketAddr, Bytes)>,
        overflow: &mut OverflowQueue,
    ) {
        let now = Instant::now();
        let weak_table = Arc::downgrade(&self.table);
        let mut table = self.table.lock().unwrap();

        for (peer, payload) in packets {
            let (id, stream_id, spawned) = table.route(peer, now);
            if let Some((rx, flows)) = spawned {
                self.spawn_stream(stream_id, rx, flows, &weak_table);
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
        if len <= MAX_PAYLOAD {
            if self.arena.capacity() < len {
                self.arena.reserve(RECV_ARENA_SIZE.max(len));
            }
            self.arena.extend_from_slice(&self.buf[..len]);
            self.packets.push((peer, self.arena.split().freeze()));
        }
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

/// Single `Future` batching inbound UDP packets and draining backpressured streams.
struct Ingress {
    pool: StreamPool,
    recv: RecvBatch,
    overflow: OverflowQueue,
}

impl Ingress {
    fn poll_overflow(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        while let Some(&mut (stream_id, ref mut pending)) = self.overflow.front_mut() {
            ready!(self.pool.poll_enqueue(stream_id, pending, cx));
            self.overflow.pop_front();
        }
        Poll::Ready(())
    }
}

impl Future for Ingress {
    type Output = io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        ready!(this.poll_overflow(cx));
        ready!(this.recv.poll(&this.pool.socket, cx))?;
        this.pool
            .dispatch(this.recv.packets.drain(..), &mut this.overflow);
        ready!(this.poll_overflow(cx));
        Poll::Pending
    }
}

async fn run_stream(
    connection: Connection,
    socket: Arc<UdpSocket>,
    flows: StreamFlows,
    rx: mpsc::Receiver<Datagram>,
) -> io::Result<()> {
    let mut request = http::Request::new(());
    request
        .headers_mut()
        .insert(HEADER, http::HeaderValue::from_static(POOLED));

    let (send, response) = timeout(Duration::from_secs(3), connection.request(request)).await??;
    if !response.status().is_success()
        || response
            .headers()
            .get(HEADER)
            .is_none_or(|value| value != POOLED)
    {
        let mut send = send;
        send.send_reset(h2::Reason::CANCEL);
        return Err(io::Error::other("server did not accept UDP protocol"));
    }

    let mut relay = StreamRelay {
        outbound: Outbound::new(rx, send),
        inbound: Inbound::new(socket, flows, response.into_body()),
    };
    let result = (&mut relay).await;
    relay.outbound.send.send_reset(h2::Reason::CANCEL);
    result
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
struct StreamRelay {
    outbound: Outbound,
    inbound: Inbound,
}

impl Future for StreamRelay {
    type Output = io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Poll::Ready(res) = self.outbound.poll(cx) {
            return Poll::Ready(res);
        }
        self.inbound.poll(cx)
    }
}

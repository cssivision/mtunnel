use std::collections::{hash_map::RandomState, HashMap};
use std::future::{poll_fn, Future};
use std::hash::BuildHasher;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use awak::net::UdpSocket;
use awak::time::{interval, timeout, Interval};
use bytes::{Bytes, BytesMut};
use futures_channel::mpsc;
use futures_util::stream::Stream;

use super::{frame::Framed, HEADER, IDLE_TIMEOUT, MAX_PAYLOAD, POOLED, RECV_SIZE};
use crate::{config, Connection};

const RECV_ARENA_SIZE: usize = 64 * 1024;
const STREAM_QUEUE: usize = 1024;

/// Client-side UDP listener dispatching peers across spawned HTTP/2 stream relays.
pub(crate) struct Client {
    local_addr: SocketAddr,
    streams: usize,
}

impl Client {
    pub(crate) fn from_config(config: &config::Client) -> io::Result<Self> {
        Ok(Self {
            local_addr: config.local_addr,
            streams: config.udp_streams()?,
        })
    }

    pub(crate) async fn listen(self, connection: Connection) -> io::Result<()> {
        let socket = Arc::new(UdpSocket::bind(self.local_addr)?);
        let mut txs = Vec::with_capacity(self.streams);
        let mut _tasks = Vec::with_capacity(self.streams);

        for _ in 0..self.streams {
            let (tx, rx) = mpsc::channel(STREAM_QUEUE);
            let task = awak::spawn(run_stream(connection.clone(), Arc::clone(&socket), rx));
            txs.push(tx);
            _tasks.push(task);
        }

        let hasher = RandomState::new();
        let mut buf = vec![0; RECV_SIZE];
        let mut arena = BytesMut::with_capacity(RECV_ARENA_SIZE);

        poll_fn(|cx| loop {
            let (len, peer) = ready!(socket.poll_recv_from(cx, &mut buf))?;
            if len > MAX_PAYLOAD {
                continue;
            }
            if arena.capacity() < len {
                arena.reserve(RECV_ARENA_SIZE.max(len));
            }
            arena.extend_from_slice(&buf[..len]);
            let payload = arena.split().freeze();

            // Deterministically shard each peer onto its dedicated stream relay; drop if that stream's backlog is full.
            let idx = (hasher.hash_one(peer) % txs.len() as u64) as usize;
            if let Err(e) = txs[idx].try_send((peer, payload)) {
                log::debug!("UDP client stream {idx} dropped packet from {peer}: {e}");
            }
        })
        .await
    }
}

async fn run_stream(
    connection: Connection,
    socket: Arc<UdpSocket>,
    mut rx: mpsc::Receiver<(SocketAddr, Bytes)>,
) {
    while let Some(first) = poll_fn(|cx| Pin::new(&mut rx).poll_next(cx)).await {
        let framed = match open_stream(&connection).await {
            Ok(framed) => framed,
            Err(e) => {
                log::debug!("UDP client stream open failed: {e}");
                while rx.try_recv().is_ok() {}
                continue;
            }
        };

        let relay = Relay::new(Arc::clone(&socket), &mut rx, first, framed);
        match relay.await {
            Ok(()) => break,
            Err(e) => log::debug!("UDP client stream ended: {e}"),
        }
    }
}

async fn open_stream(connection: &Connection) -> io::Result<Framed> {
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

    Ok(Framed::new(response.into_body(), send))
}

/// Per-stream local I/O adapter receiving sharded datagrams and sending replies back to peers.
struct LocalEndpoint<'a> {
    socket: Arc<UdpSocket>,
    rx: &'a mut mpsc::Receiver<(SocketAddr, Bytes)>,
    first: Option<(SocketAddr, Bytes)>,
    pending: Option<(SocketAddr, Bytes)>,
}

impl<'a> LocalEndpoint<'a> {
    fn new(
        socket: Arc<UdpSocket>,
        rx: &'a mut mpsc::Receiver<(SocketAddr, Bytes)>,
        first: (SocketAddr, Bytes),
    ) -> Self {
        Self {
            socket,
            rx,
            first: Some(first),
            pending: None,
        }
    }

    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<(SocketAddr, Bytes)>> {
        if let Some(first) = self.first.take() {
            return Poll::Ready(Some(first));
        }
        Pin::new(&mut *self.rx).poll_next(cx)
    }

    fn send(&mut self, peer: SocketAddr, payload: Bytes, cx: &mut Context<'_>) -> Poll<()> {
        debug_assert!(self.pending.is_none());
        if self.poll_send_one(peer, &payload, cx).is_pending() {
            self.pending = Some((peer, payload));
            return Poll::Pending;
        }
        Poll::Ready(())
    }

    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        if let Some((peer, payload)) = &self.pending {
            ready!(self.poll_send_one(*peer, payload, cx));
            self.pending = None;
        }
        Poll::Ready(())
    }

    fn poll_send_one(&self, peer: SocketAddr, payload: &[u8], cx: &mut Context<'_>) -> Poll<()> {
        if let Err(e) = ready!(self.socket.poll_send_to(cx, payload, peer)) {
            log::debug!("UDP client reply to {peer}: {e}");
        }
        Poll::Ready(())
    }
}

/// Active client UDP session on a single pooled HTTP/2 stream.
struct Session {
    peer: SocketAddr,
    last_active: Instant,
}

impl Session {
    fn touch(&mut self, now: Instant) {
        self.last_active = now;
    }

    fn active(&self, now: Instant, idle: Duration) -> bool {
        now.saturating_duration_since(self.last_active) < idle
    }
}

/// Per-stream lock-free session table mapping local peers to stream-scoped session IDs.
struct SessionTable {
    peers: HashMap<SocketAddr, u64>,
    sessions: HashMap<u64, Session>,
    next_id: u64,
}

impl SessionTable {
    fn new() -> Self {
        Self {
            peers: HashMap::new(),
            sessions: HashMap::new(),
            next_id: 0,
        }
    }

    fn route(&mut self, peer: SocketAddr, now: Instant) -> u64 {
        if let Some(&id) = self.peers.get(&peer) {
            if let Some(session) = self.sessions.get_mut(&id) {
                session.touch(now);
                return id;
            }
        }

        let id = self.next_id;
        self.next_id = id.wrapping_add(1);
        self.peers.insert(peer, id);
        self.sessions.insert(
            id,
            Session {
                peer,
                last_active: now,
            },
        );
        id
    }

    fn resolve(&mut self, id: u64, now: Instant) -> Option<SocketAddr> {
        let session = self.sessions.get_mut(&id)?;
        session.touch(now);
        Some(session.peer)
    }

    fn sweep_idle(&mut self, idle: Duration) {
        let now = Instant::now();
        let peers = &mut self.peers;
        self.sessions.retain(|_, session| {
            let keep = session.active(now, idle);
            if !keep {
                peers.remove(&session.peer);
            }
            keep
        });
    }
}

/// Bidirectional relay copying datagrams between one local shard and one pooled HTTP/2 stream.
struct Relay<'a> {
    local: LocalEndpoint<'a>,
    sessions: SessionTable,
    framed: Framed,
    ticks: Interval,
}

impl<'a> Relay<'a> {
    fn new(
        socket: Arc<UdpSocket>,
        rx: &'a mut mpsc::Receiver<(SocketAddr, Bytes)>,
        first: (SocketAddr, Bytes),
        framed: Framed,
    ) -> Self {
        Self {
            local: LocalEndpoint::new(socket, rx, first),
            sessions: SessionTable::new(),
            framed,
            ticks: interval(Duration::from_secs(1)),
        }
    }
}

impl Drop for Relay<'_> {
    fn drop(&mut self) {
        self.framed.send_reset(h2::Reason::CANCEL);
    }
}

impl Future for Relay<'_> {
    type Output = io::Result<()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        // HTTP/2 -> Local UDP: flush any stalled reply, then forward ready frames.
        if this.local.poll_flush(cx).is_ready() {
            while let Poll::Ready(packet) = this.framed.poll_recv(cx)? {
                if let Some(peer) = this.sessions.resolve(packet.id, Instant::now()) {
                    if this.local.send(peer, packet.payload, cx).is_pending() {
                        break;
                    }
                }
            }
        }

        // Local UDP -> HTTP/2: coalesce ready sharded datagrams, then flush tail to H2.
        while this.framed.poll_ready(cx)?.is_ready() {
            let Poll::Ready(next) = this.local.poll_recv(cx) else {
                break;
            };
            let Some((peer, payload)) = next else {
                let _ = this.framed.poll_flush(cx)?;
                return Poll::Ready(Ok(()));
            };
            let id = this.sessions.route(peer, Instant::now());
            this.framed.feed(id, &payload);
        }
        let _ = this.framed.poll_flush(cx)?;

        while this.ticks.poll_tick(cx).is_ready() {
            this.sessions.sweep_idle(IDLE_TIMEOUT);
        }

        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::time::{Duration, Instant};

    use super::SessionTable;

    #[test]
    fn session_table_evicts_only_idle_peers() {
        let mut table = SessionTable::new();
        let stale: SocketAddr = (Ipv4Addr::LOCALHOST, 1001).into();
        let active: SocketAddr = (Ipv4Addr::LOCALHOST, 1002).into();
        let old = Instant::now() - Duration::from_secs(10);

        let stale_id = table.route(stale, old);
        let active_id = table.route(active, old);

        // Simulate inbound reply activity refreshing `active`.
        assert_eq!(table.resolve(active_id, Instant::now()), Some(active));

        table.sweep_idle(Duration::from_secs(5));

        assert!(!table.peers.contains_key(&stale));
        assert!(!table.sessions.contains_key(&stale_id));
        assert!(table.peers.contains_key(&active));
        assert!(table.sessions.contains_key(&active_id));
    }
}

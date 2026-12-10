use std::collections::HashMap;
use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use awak::net::UdpSocket;
use awak::time::{delay_for, interval, timeout, Interval};
use bytes::{Bytes, BytesMut};
use futures_channel::mpsc;
use futures_util::stream::Stream;

use super::{Framed, HEADER, IDLE_TIMEOUT, MAX_PAYLOAD, POOLED, RECV_SIZE};
use crate::{config, Connection};

const RECV_ARENA_SIZE: usize = 64 * 1024;
const STREAM_QUEUE: usize = 1024;
const INITIAL_RETRY_DELAY: Duration = Duration::from_millis(50);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(1);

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

        for _ in 0..self.streams {
            let (tx, rx) = mpsc::channel(STREAM_QUEUE);
            let relay = Relay::new(connection.clone(), Arc::clone(&socket), rx);
            awak::spawn(relay.run()).detach();
            txs.push(tx);
        }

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
            let idx = shard(peer, txs.len());
            if let Err(e) = txs[idx].try_send((peer, payload)) {
                log::debug!("UDP client stream {idx} dropped packet from {peer}: {e}");
            }
        })
        .await
    }
}

fn shard(peer: SocketAddr, streams: usize) -> usize {
    let ip = match peer {
        SocketAddr::V4(v4) => u32::from(*v4.ip()) as usize,
        SocketAddr::V6(v6) => {
            let bits = u128::from(*v6.ip());
            (bits ^ (bits >> 64)) as usize
        }
    };
    (ip ^ peer.port() as usize) % streams
}

/// Per-stream UDP relay owning one local shard and maintaining its pooled HTTP/2 stream.
struct Relay {
    connection: Connection,
    socket: Arc<UdpSocket>,
    rx: mpsc::Receiver<(SocketAddr, Bytes)>,
    pending: Option<(SocketAddr, Bytes)>,
    sessions: SessionTable,
    ticks: Interval,
}

impl Relay {
    fn new(
        connection: Connection,
        socket: Arc<UdpSocket>,
        rx: mpsc::Receiver<(SocketAddr, Bytes)>,
    ) -> Self {
        Self {
            connection,
            socket,
            rx,
            pending: None,
            sessions: SessionTable::new(),
            ticks: interval(Duration::from_secs(1)),
        }
    }

    async fn run(mut self) {
        let mut delay = INITIAL_RETRY_DELAY;
        loop {
            let mut framed = match self.new_framed().await {
                Ok(framed) => {
                    delay = INITIAL_RETRY_DELAY;
                    framed
                }
                Err(e) => {
                    log::debug!("UDP client stream open failed: {e}");
                    delay_for(delay).await;
                    delay = (delay * 2).min(MAX_RETRY_DELAY);
                    continue;
                }
            };

            self.sessions.clear();
            let res = poll_fn(|cx| self.poll(&mut framed, cx)).await;
            framed.send_reset(h2::Reason::CANCEL);

            match res {
                Ok(()) => break,
                Err(e) => log::debug!("UDP client stream ended: {e}"),
            }
        }
    }

    async fn new_framed(&self) -> io::Result<Framed> {
        let mut request = http::Request::new(());
        request
            .headers_mut()
            .insert(HEADER, http::HeaderValue::from_static(POOLED));

        let (mut send, response) =
            timeout(Duration::from_secs(3), self.connection.request(request)).await??;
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

    fn poll(&mut self, framed: &mut Framed, cx: &mut Context) -> Poll<io::Result<()>> {
        // HTTP/2 -> Local UDP: flush any stalled reply, then forward ready frames.
        if self.poll_flush(cx).is_ready() {
            while let Poll::Ready(packet) = framed.poll_recv(cx)? {
                if let Some(peer) = self.sessions.resolve(packet.id, Instant::now()) {
                    if self.send(peer, packet.payload, cx).is_pending() {
                        break;
                    }
                }
            }
        }

        // Local UDP -> HTTP/2: coalesce ready sharded datagrams, then flush tail to H2.
        while framed.poll_ready(cx)?.is_ready() {
            let Poll::Ready(next) = self.poll_recv(cx) else {
                break;
            };
            let Some((peer, payload)) = next else {
                let _ = framed.poll_flush(cx)?;
                return Poll::Ready(Ok(()));
            };
            let id = self.sessions.route(peer, Instant::now());
            framed.feed(id, &payload);
        }
        let _ = framed.poll_flush(cx)?;

        while self.ticks.poll_tick(cx).is_ready() {
            self.sessions.sweep_idle(IDLE_TIMEOUT);
        }

        Poll::Pending
    }

    fn poll_recv(&mut self, cx: &mut Context) -> Poll<Option<(SocketAddr, Bytes)>> {
        Pin::new(&mut self.rx).poll_next(cx)
    }

    fn send(&mut self, peer: SocketAddr, payload: Bytes, cx: &mut Context) -> Poll<()> {
        debug_assert!(self.pending.is_none());
        if self.poll_send_one(peer, &payload, cx).is_pending() {
            self.pending = Some((peer, payload));
            return Poll::Pending;
        }
        Poll::Ready(())
    }

    fn poll_flush(&mut self, cx: &mut Context) -> Poll<()> {
        if let Some((peer, payload)) = &self.pending {
            ready!(self.poll_send_one(*peer, payload, cx));
            self.pending = None;
        }
        Poll::Ready(())
    }

    fn poll_send_one(&self, peer: SocketAddr, payload: &[u8], cx: &mut Context) -> Poll<()> {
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

    fn clear(&mut self) {
        self.peers.clear();
        self.sessions.clear();
        self.next_id = 0;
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

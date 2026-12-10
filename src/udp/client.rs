use std::collections::HashMap;
use std::future::poll_fn;
use std::io;
use std::net::SocketAddr;
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use awak::net::UdpSocket;
use awak::time::{delay_for, interval, timeout, Interval};
use bytes::Bytes;

use super::{Framed, HEADER, IDLE_TIMEOUT, MAX_PAYLOAD, POOLED, RECV_SIZE};
use crate::{config, Connection};

const SOCKET_BUF_SIZE: usize = 4 * 1024 * 1024;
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

    #[cfg(target_os = "linux")]
    pub(crate) async fn listen(self, connection: Connection) -> io::Result<()> {
        let first = bind_reuse_socket(self.local_addr)?;
        let local_addr = first.local_addr()?;

        let mut relays = Vec::with_capacity(self.streams);
        relays.push(Relay::new(connection.clone(), first));
        for _ in 1..self.streams {
            let socket = bind_reuse_socket(local_addr)?;
            relays.push(Relay::new(connection.clone(), socket));
        }

        let mut relays = relays.into_iter();
        let main = relays.next().expect("udp_streams >= 1");
        for relay in relays {
            awak::spawn(relay.run()).detach();
        }
        main.run().await;
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) async fn listen(self, connection: Connection) -> io::Result<()> {
        let _ = self.streams;
        let socket = super::bind_socket(self.local_addr, SOCKET_BUF_SIZE)?;
        Relay::new(connection, socket).run().await;
        Ok(())
    }
}

#[cfg(target_os = "linux")]
fn bind_reuse_socket(addr: SocketAddr) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_port(true)?;
    let _ = socket.set_recv_buffer_size(SOCKET_BUF_SIZE);
    let _ = socket.set_send_buffer_size(SOCKET_BUF_SIZE);
    socket.bind(&addr.into())?;
    UdpSocket::from_std(socket.into())
}

/// Per-stream UDP relay owning one local socket and maintaining its pooled HTTP/2 stream.
struct Relay {
    connection: Connection,
    socket: UdpSocket,
    buf: Vec<u8>,
    pending: Option<(SocketAddr, Bytes)>,
    sessions: SessionTable,
    ticks: Interval,
}

impl Relay {
    fn new(connection: Connection, socket: UdpSocket) -> Self {
        Self {
            connection,
            socket,
            buf: vec![0; RECV_SIZE],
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
            if let Err(e) = poll_fn(|cx| self.poll(&mut framed, cx)).await {
                log::debug!("UDP client stream ended: {e}");
            }
            framed.send_reset(h2::Reason::CANCEL);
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

        // Local UDP -> HTTP/2: coalesce ready datagrams, then flush tail to H2.
        while framed.poll_ready(cx)?.is_ready() {
            match self.socket.poll_recv_from(cx, &mut self.buf) {
                Poll::Ready(Ok((len, peer))) if len <= MAX_PAYLOAD => {
                    let id = self.sessions.route(peer, Instant::now());
                    framed.encode(id, &self.buf[..len]);
                }
                Poll::Ready(Ok(_)) => continue,
                Poll::Ready(Err(e)) => {
                    log::debug!("UDP client recv: {e}");
                }
                Poll::Pending => break,
            }
        }
        let _ = framed.poll_flush(cx)?;

        while self.ticks.poll_tick(cx).is_ready() {
            self.sessions.sweep_idle(IDLE_TIMEOUT);
        }

        Poll::Pending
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

use std::collections::{hash_map::Entry, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use awak::net::UdpSocket;
use awak::time::{interval, Interval};
use bytes::Bytes;
use h2::server::SendResponse;
use http::{HeaderValue, Response};

use super::{bind_socket, h2_error, Framed, HEADER, IDLE_TIMEOUT, MAX_PAYLOAD, POOLED, RECV_SIZE};
use crate::{config, server::Forward};

const MAX_SESSION_PENDING: usize = 64;
const SOCKET_BUF_SIZE: usize = 1024 * 1024;

/// Shared server-side UDP forwarder managing pooled HTTP/2 streams and upstream sockets.
#[derive(Clone)]
pub(crate) struct Forwarder {
    upstream: Arc<Upstream>,
}

/// Shared upstream target selector.
struct Upstream {
    targets: Vec<SocketAddr>,
    next: AtomicUsize,
}

impl Forwarder {
    pub(crate) fn from_config(cfg: &config::Server) -> io::Result<Self> {
        let targets = cfg.targets()?;
        Ok(Self {
            upstream: Arc::new(Upstream {
                targets,
                next: AtomicUsize::new(0),
            }),
        })
    }
}

impl Forward for Forwarder {
    fn forward(&self, recv: h2::RecvStream, mut respond: SendResponse<Bytes>) -> io::Result<()> {
        let mut response = Response::new(());
        response
            .headers_mut()
            .insert(HEADER, HeaderValue::from_static(POOLED));
        let send = respond.send_response(response, false).map_err(h2_error)?;

        let upstream = Arc::clone(&self.upstream);
        awak::spawn(async move {
            let relay = Relay::new(upstream, recv, send);
            if let Err(e) = relay.await {
                log::debug!("UDP server stream ended: {e}");
            }
        })
        .detach();

        Ok(())
    }
}

impl Upstream {
    fn open_socket(&self) -> io::Result<UdpSocket> {
        let idx = self.next.fetch_add(1, Ordering::Relaxed) % self.targets.len();
        let addr = self.targets[idx];
        let bind = if addr.is_ipv4() {
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
        } else {
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
        };
        let socket = bind_socket(bind, SOCKET_BUF_SIZE)?;
        socket.connect(addr)?;
        Ok(socket)
    }
}

/// Connected upstream UDP socket with bounded outbound backlog and activity tracking.
struct Session {
    socket: UdpSocket,
    pending: VecDeque<Bytes>,
    last_active: Instant,
}

impl Session {
    fn touch(&mut self, now: Instant) {
        self.last_active = now;
    }

    fn active(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_active) < IDLE_TIMEOUT
    }

    fn poll_recv<'a>(&self, buf: &'a mut [u8], cx: &mut Context<'_>) -> Poll<io::Result<&'a [u8]>> {
        loop {
            match ready!(self.socket.poll_recv(cx, buf)) {
                Ok(n) if n <= MAX_PAYLOAD => return Poll::Ready(Ok(&buf[..n])),
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    log::debug!("UDP upstream recv: {e}");
                    continue;
                }
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }

    /// Sends `payload` immediately if possible, or queues up to `MAX_SESSION_PENDING` datagrams.
    fn send(&mut self, payload: Bytes, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.pending.is_empty() {
            match self.poll_send_one(&payload, cx) {
                Poll::Ready(res) => return Poll::Ready(res),
                Poll::Pending => {
                    self.pending.push_back(payload);
                    return Poll::Pending;
                }
            }
        }

        if self.pending.len() < MAX_SESSION_PENDING {
            self.pending.push_back(payload);
        }
        self.poll_flush(cx)
    }

    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while let Some(payload) = self.pending.front() {
            ready!(self.poll_send_one(payload, cx))?;
            self.pending.pop_front();
        }
        Poll::Ready(Ok(()))
    }

    fn poll_send_one(&self, payload: &[u8], cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match ready!(self.socket.poll_send(cx, payload)) {
            Ok(_) => Poll::Ready(Ok(())),
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                log::debug!("UDP upstream send: {e}");
                Poll::Ready(Ok(()))
            }
            Err(e) => Poll::Ready(Err(e)),
        }
    }
}

/// Per-stream upstream UDP session table isolating per-socket backpressure and idle eviction.
struct SessionTable {
    upstream: Arc<Upstream>,
    sessions: HashMap<u64, Session>,
    stalled: HashSet<u64>,
    order: VecDeque<u64>,
    buf: Vec<u8>,
}

impl SessionTable {
    fn new(upstream: Arc<Upstream>) -> Self {
        Self {
            upstream,
            sessions: HashMap::new(),
            stalled: HashSet::new(),
            order: VecDeque::new(),
            buf: vec![0; RECV_SIZE],
        }
    }

    fn remove(&mut self, id: u64) {
        self.sessions.remove(&id);
        self.stalled.remove(&id);
        self.order.retain(|&queued| queued != id);
    }

    /// Dispatches a datagram to its upstream socket without blocking other sessions on `Pending`.
    fn send(&mut self, id: u64, payload: Bytes, cx: &mut Context<'_>) {
        let now = Instant::now();
        let session = match self.sessions.entry(id) {
            Entry::Occupied(mut entry) => {
                entry.get_mut().touch(now);
                entry.into_mut()
            }
            Entry::Vacant(entry) => match self.upstream.open_socket() {
                Ok(socket) => {
                    self.order.push_back(id);
                    entry.insert(Session {
                        socket,
                        pending: VecDeque::new(),
                        last_active: now,
                    })
                }
                Err(e) => {
                    log::debug!("UDP upstream socket: {e}");
                    return;
                }
            },
        };

        match session.send(payload, cx) {
            Poll::Ready(Ok(())) => {
                self.stalled.remove(&id);
            }
            Poll::Pending => {
                self.stalled.insert(id);
            }
            Poll::Ready(Err(e)) => {
                log::debug!("UDP upstream send: {e}");
                self.remove(id);
            }
        }
    }

    /// Flushes only sessions that currently have queued outbound datagrams.
    fn poll_flush(&mut self, cx: &mut Context<'_>) {
        if self.stalled.is_empty() {
            return;
        }

        let mut failed = Vec::new();
        let sessions = &mut self.sessions;
        self.stalled.retain(
            |&id| match sessions.get_mut(&id).map(|s| s.poll_flush(cx)) {
                Some(Poll::Pending) => true,
                Some(Poll::Ready(Ok(()))) | None => false,
                Some(Poll::Ready(Err(e))) => {
                    log::debug!("UDP upstream send: {e}");
                    failed.push(id);
                    false
                }
            },
        );
        for id in failed {
            self.remove(id);
        }
    }

    /// Drains ready upstream replies into `framed` in round-robin order across active sessions.
    fn poll_replies(&mut self, framed: &mut Framed, cx: &mut Context<'_>) -> io::Result<()> {
        let now = Instant::now();
        let mut idle = 0;

        while idle < self.order.len() {
            let Poll::Ready(()) = framed.poll_ready(cx)? else {
                break;
            };

            let Some(id) = self.order.pop_front() else {
                break;
            };
            let Some(session) = self.sessions.get_mut(&id) else {
                continue;
            };

            match session.poll_recv(&mut self.buf, cx) {
                Poll::Ready(Ok(payload)) => {
                    framed.encode(id, payload);
                    session.touch(now);
                    self.order.push_back(id);
                    idle = 0;
                }
                Poll::Pending => {
                    self.order.push_back(id);
                    idle += 1;
                }
                Poll::Ready(Err(e)) => {
                    log::debug!("UDP upstream session ended: {e}");
                    self.remove(id);
                }
            }
        }

        Ok(())
    }

    fn sweep_idle(&mut self) {
        let now = Instant::now();
        let stalled = &mut self.stalled;
        self.sessions.retain(|&id, session| {
            let keep = session.active(now);
            if !keep {
                stalled.remove(&id);
            }
            keep
        });
        self.order.retain(|id| self.sessions.contains_key(id));
    }
}

/// Bidirectional relay copying datagrams between one pooled HTTP/2 stream and upstream UDP sockets.
struct Relay {
    sessions: SessionTable,
    framed: Framed,
    ticks: Interval,
}

impl Relay {
    fn new(upstream: Arc<Upstream>, recv: h2::RecvStream, send: h2::SendStream<Bytes>) -> Self {
        Self {
            sessions: SessionTable::new(upstream),
            framed: Framed::new(recv, send),
            ticks: interval(Duration::from_secs(1)),
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.framed.send_reset(h2::Reason::CANCEL);
    }
}

impl Future for Relay {
    type Output = io::Result<()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        // Retry any sessions whose upstream UDP socket previously stalled on send.
        this.sessions.poll_flush(cx);

        // HTTP/2 -> UDP: dispatch each inbound frame independently without head-of-line blocking.
        while let Poll::Ready(packet) = this.framed.poll_recv(cx)? {
            this.sessions.send(packet.id, packet.payload, cx);
        }

        // UDP -> HTTP/2: coalesce ready upstream replies, then flush tail to H2.
        this.sessions.poll_replies(&mut this.framed, cx)?;
        let _ = this.framed.poll_flush(cx)?;

        while this.ticks.poll_tick(cx).is_ready() {
            this.sessions.sweep_idle();
        }

        Poll::Pending
    }
}

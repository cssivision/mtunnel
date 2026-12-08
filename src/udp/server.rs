use std::collections::{hash_map::Entry, HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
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

use super::{
    frame::{poll_flush, Batch, Reader, BATCH_PACKETS},
    h2_error, idle_timeout, sweep_interval, HEADER, MAX_PAYLOAD, POOLED, RECV_SIZE,
};
use crate::config;

/// Shared server-side UDP proxy managing pooled HTTP/2 streams and upstream sockets.
#[derive(Clone)]
pub(crate) struct Server {
    upstream: Arc<Upstream>,
}

/// Shared upstream target selector and session idle policy.
struct Upstream {
    targets: Vec<SocketAddr>,
    idle: Duration,
    next: AtomicUsize,
}

impl Server {
    pub(crate) fn from_config(cfg: &config::Server) -> io::Result<Option<Self>> {
        let targets = cfg.udp_targets()?;
        if targets.is_empty() {
            return Ok(None);
        }

        let idle = idle_timeout(cfg.udp_idle_secs)?;
        Ok(Some(Self {
            upstream: Arc::new(Upstream {
                targets,
                idle,
                next: AtomicUsize::new(0),
            }),
        }))
    }

    pub(crate) fn accept(
        &self,
        recv: h2::RecvStream,
        mut respond: SendResponse<Bytes>,
    ) -> io::Result<()> {
        let mut response = Response::new(());
        response
            .headers_mut()
            .insert(HEADER, HeaderValue::from_static(POOLED));
        let send = respond.send_response(response, false).map_err(h2_error)?;

        let upstream = Arc::clone(&self.upstream);
        awak::spawn(async move {
            let mut relay = Relay::new(upstream, recv, send);
            if let Err(e) = (&mut relay).await {
                log::debug!("UDP server stream ended: {e}");
            }
            relay.outbound.send.send_reset(h2::Reason::CANCEL);
        })
        .detach();
        Ok(())
    }
}

impl Upstream {
    fn open_socket(&self) -> io::Result<UdpSocket> {
        let idx = self.next.fetch_add(1, Ordering::Relaxed) % self.targets.len();
        connected_socket(self.targets[idx])
    }
}

/// Connected upstream UDP socket with activity tracking.
struct Session {
    socket: UdpSocket,
    last_active: Instant,
}

impl Session {
    fn touch(&mut self, now: Instant) {
        self.last_active = now;
    }

    fn active(&self, now: Instant, idle: Duration) -> bool {
        now.saturating_duration_since(self.last_active) < idle
    }

    /// Drains ready upstream replies into `batch` until the socket stalls, the batch fills, or the socket fails.
    fn poll_replies(
        &mut self,
        id: u64,
        buf: &mut [u8],
        batch: &mut Batch,
        batched: &mut usize,
        now: Instant,
        cx: &mut Context<'_>,
    ) -> bool {
        while batch.can_append() && *batched < BATCH_PACKETS {
            match self.socket.poll_recv(cx, buf) {
                Poll::Pending => return false,
                Poll::Ready(Ok(n)) if n <= MAX_PAYLOAD => {
                    batch.push(id, &buf[..n]);
                    self.last_active = now;
                    *batched += 1;
                }
                Poll::Ready(Ok(_)) => {}
                Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => {}
                Poll::Ready(Err(e)) => {
                    log::debug!("UDP upstream session ended: {e}");
                    return true;
                }
            }
        }
        false
    }
}

/// Per-stream upstream UDP session table with round-robin reply scheduling and idle eviction.
struct SessionTable {
    upstream: Arc<Upstream>,
    sessions: HashMap<u64, Session>,
    order: VecDeque<u64>,
    buf: Vec<u8>,
}

impl SessionTable {
    fn new(upstream: Arc<Upstream>) -> Self {
        Self {
            upstream,
            sessions: HashMap::new(),
            order: VecDeque::new(),
            buf: vec![0; RECV_SIZE],
        }
    }

    fn touch_or_open(&mut self, id: u64) -> bool {
        let now = Instant::now();
        match self.sessions.entry(id) {
            Entry::Occupied(mut entry) => {
                entry.get_mut().touch(now);
                true
            }
            Entry::Vacant(entry) => match self.upstream.open_socket() {
                Ok(socket) => {
                    entry.insert(Session {
                        socket,
                        last_active: now,
                    });
                    self.order.push_back(id);
                    true
                }
                Err(e) => {
                    log::debug!("UDP upstream socket: {e}");
                    false
                }
            },
        }
    }

    fn poll_send(&mut self, id: u64, payload: &[u8], cx: &mut Context<'_>) -> Poll<()> {
        let Some(session) = self.sessions.get_mut(&id) else {
            return Poll::Ready(());
        };
        match ready!(poll_send_upstream(&session.socket, payload, cx)) {
            Ok(()) => session.touch(Instant::now()),
            Err(e) => {
                log::debug!("UDP upstream send: {e}");
                self.sessions.remove(&id);
            }
        }
        Poll::Ready(())
    }

    fn poll_replies(&mut self, batch: &mut Batch, cx: &mut Context<'_>) -> bool {
        let mut remaining = self.order.len();
        let mut batched = 0;
        let now = Instant::now();

        while remaining > 0 && batch.can_append() && batched < BATCH_PACKETS {
            remaining -= 1;
            let Some(id) = self.order.pop_front() else {
                break;
            };
            let Some(session) = self.sessions.get_mut(&id) else {
                continue;
            };

            if session.poll_replies(id, &mut self.buf, batch, &mut batched, now, cx) {
                self.sessions.remove(&id);
            } else {
                self.order.push_back(id);
            }
        }

        !batch.can_append() || batched >= BATCH_PACKETS
    }

    fn sweep_idle(&mut self) {
        let now = Instant::now();
        let idle = self.upstream.idle;
        self.sessions.retain(|_, session| session.active(now, idle));
    }
}

/// Decodes inbound HTTP/2 datagrams and forwards them to upstream UDP sockets.
struct Inbound {
    reader: Reader,
    pending: Option<(u64, Bytes)>,
}

impl Inbound {
    fn new(recv: h2::RecvStream) -> Self {
        Self {
            reader: Reader::new(recv),
            pending: None,
        }
    }

    fn poll_pending(&mut self, sessions: &mut SessionTable, cx: &mut Context<'_>) -> Poll<()> {
        if let Some((id, payload)) = &self.pending {
            ready!(sessions.poll_send(*id, payload, cx));
            self.pending = None;
        }
        Poll::Ready(())
    }

    fn poll(
        &mut self,
        sessions: &mut SessionTable,
        cx: &mut Context<'_>,
        more: &mut bool,
    ) -> Poll<io::Result<()>> {
        ready!(self.poll_pending(sessions, cx));

        for _ in 0..BATCH_PACKETS {
            let Some(packet) = ready!(self.reader.poll_next(cx))? else {
                return Poll::Ready(Ok(()));
            };
            if sessions.touch_or_open(packet.id) {
                self.pending = Some((packet.id, packet.payload));
                ready!(self.poll_pending(sessions, cx));
            }
        }

        *more = true;
        Poll::Pending
    }
}

/// Coalesces upstream UDP replies into batched HTTP/2 `DATA` frames.
struct Outbound {
    send: h2::SendStream<Bytes>,
    batch: Batch,
    flushing: Option<Bytes>,
}

impl Outbound {
    fn new(send: h2::SendStream<Bytes>) -> Self {
        Self {
            send,
            batch: Batch::default(),
            flushing: None,
        }
    }

    fn poll(
        &mut self,
        sessions: &mut SessionTable,
        cx: &mut Context<'_>,
        more: &mut bool,
    ) -> Poll<io::Result<()>> {
        if let Some(chunk) = &mut self.flushing {
            ready!(poll_flush(chunk, &mut self.send, cx))?;
            self.flushing = None;
        }

        let hit_cap = sessions.poll_replies(&mut self.batch, cx);
        if self.batch.is_empty() {
            return Poll::Pending;
        }

        let chunk = self.flushing.insert(self.batch.take());
        ready!(poll_flush(chunk, &mut self.send, cx))?;
        self.flushing = None;

        if hit_cap {
            *more = true;
        }
        Poll::Pending
    }
}

/// Single `Future` driving alternating [`Inbound`], [`Outbound`], and idle session sweeps.
struct Relay {
    sessions: SessionTable,
    inbound: Inbound,
    outbound: Outbound,
    ticks: Interval,
}

impl Relay {
    fn new(upstream: Arc<Upstream>, recv: h2::RecvStream, send: h2::SendStream<Bytes>) -> Self {
        let ticks = interval(sweep_interval(upstream.idle));
        Self {
            sessions: SessionTable::new(upstream),
            inbound: Inbound::new(recv),
            outbound: Outbound::new(send),
            ticks,
        }
    }
}

impl Future for Relay {
    type Output = io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = &mut *self;
        loop {
            let mut more = false;

            if let Poll::Ready(res) = this.inbound.poll(&mut this.sessions, cx, &mut more) {
                return Poll::Ready(res);
            }
            if let Poll::Ready(Err(e)) = this.outbound.poll(&mut this.sessions, cx, &mut more) {
                return Poll::Ready(Err(e));
            }

            if !more {
                loop {
                    ready!(this.ticks.poll_tick(cx));
                    this.sessions.sweep_idle();
                }
            }
        }
    }
}

fn connected_socket(addr: SocketAddr) -> io::Result<UdpSocket> {
    let bind = if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let socket = UdpSocket::bind(bind)?;
    socket.connect(addr)?;
    Ok(socket)
}

fn poll_send_upstream(socket: &UdpSocket, data: &[u8], cx: &Context<'_>) -> Poll<io::Result<()>> {
    match ready!(socket.poll_send(cx, data)) {
        Ok(_) => Poll::Ready(Ok(())),
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
            log::debug!("UDP upstream send: {e}");
            Poll::Ready(Ok(()))
        }
        Err(e) => Poll::Ready(Err(e)),
    }
}

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::task::{ready, Context, Poll};

use awak::net::UdpSocket;
use awak::time::{interval, Interval};
use bytes::Bytes;
use h2::server::SendResponse;
use http::{HeaderValue, Response, StatusCode};

use super::{
    frame::{poll_flush, Batch, Reader, BATCH_PACKETS},
    h2_error, Activity, Datagram, InFlight, Limits, HEADER, MAX_PAYLOAD, MAX_POOL_STREAMS, POOLED,
    RECV_SIZE,
};
use crate::config;

const READ_POOL_BATCH: usize = 32;
const REPLY_READ_CAP: usize = 32;
const LANE_BURST: u8 = 16;

/// Shared server-side UDP proxy managing pooled HTTP/2 lanes and upstream sockets.
#[derive(Clone)]
pub(crate) struct Backend(Arc<Inner>);

/// Shared UDP backend configuration and atomic counters for active sessions and lanes.
struct Inner {
    targets: Vec<SocketAddr>,
    limits: Limits,
    sessions: AtomicUsize,
    lanes: AtomicUsize,
    next: AtomicUsize,
}

/// Distinguishes between an upstream UDP socket slot and a pooled HTTP/2 lane slot.
#[derive(Clone, Copy)]
enum PermitKind {
    Session,
    Lane,
}

impl PermitKind {
    fn counter(self, inner: &Inner) -> &AtomicUsize {
        match self {
            Self::Session => &inner.sessions,
            Self::Lane => &inner.lanes,
        }
    }
}

/// RAII capacity guard that releases a server session or lane slot when dropped.
struct Permit {
    inner: Arc<Inner>,
    kind: PermitKind,
}

impl Permit {
    fn take(inner: &Arc<Inner>, kind: PermitKind, limit: usize) -> Option<Self> {
        let counter = kind.counter(inner);
        let mut used = counter.load(Ordering::Relaxed);
        while used < limit {
            match counter.compare_exchange_weak(
                used,
                used + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    return Some(Self {
                        inner: Arc::clone(inner),
                        kind,
                    });
                }
                Err(actual) => used = actual,
            }
        }
        None
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.kind
            .counter(&self.inner)
            .fetch_sub(1, Ordering::Relaxed);
    }
}

impl Backend {
    pub(crate) fn from_config(cfg: &config::Server) -> io::Result<Option<Self>> {
        let targets = cfg.udp_targets()?;
        if targets.is_empty() {
            return Ok(None);
        }

        let limits = Limits::new(cfg.udp_idle_secs, cfg.udp_max_sessions)?;
        Ok(Some(Self(Arc::new(Inner {
            targets,
            limits,
            sessions: AtomicUsize::new(0),
            lanes: AtomicUsize::new(0),
            next: AtomicUsize::new(0),
        }))))
    }

    pub(crate) fn accept(
        &self,
        recv: h2::RecvStream,
        mut respond: SendResponse<Bytes>,
    ) -> io::Result<()> {
        // Bound idle pooled streams as well as sockets.
        let Some(permit) = Permit::take(
            &self.0,
            PermitKind::Lane,
            self.0.limits.sessions.saturating_add(MAX_POOL_STREAMS),
        ) else {
            respond
                .send_response(
                    Response::builder()
                        .status(StatusCode::SERVICE_UNAVAILABLE)
                        .body(())
                        .unwrap(),
                    true,
                )
                .map_err(h2_error)?;
            return Ok(());
        };

        let mut response = Response::new(());
        response
            .headers_mut()
            .insert(HEADER, HeaderValue::from_static(POOLED));
        let send = respond.send_response(response, false).map_err(h2_error)?;

        let backend = self.clone();
        awak::spawn(async move {
            let _permit = permit;
            let mut lane = Lane::new(backend, recv, send);
            if let Err(e) = (&mut lane).await {
                log::debug!("UDP server lane ended: {e}");
            }
            lane.send.send_reset(h2::Reason::CANCEL);
        })
        .detach();
        Ok(())
    }

    fn open_socket(&self) -> io::Result<Option<(Permit, UdpSocket)>> {
        let Some(permit) = Permit::take(&self.0, PermitKind::Session, self.0.limits.sessions)
        else {
            return Ok(None);
        };

        let idx = self.0.next.fetch_add(1, Ordering::Relaxed) % self.0.targets.len();
        let socket = connected_socket(self.0.targets[idx])?;
        Ok(Some((permit, socket)))
    }
}

/// Connected upstream UDP socket with activity tracking and its capacity [`Permit`].
struct Session {
    socket: UdpSocket,
    activity: Arc<Activity>,
    _permit: Permit,
}

impl Session {
    fn active(&self, limits: Limits) -> bool {
        !self.activity.is_idle(limits.idle)
    }
}

/// Single `Future` driving concurrent inbound forwarding, outbound reply polling, and idle sweeps.
struct Lane {
    backend: Backend,
    reader: Reader,
    send: h2::SendStream<Bytes>,
    sessions: HashMap<u64, Session>,
    poll_order: VecDeque<u64>,
    ticks: Interval,
    buf: Vec<u8>,
    batch: Batch,
    flushing: Option<Bytes>,
    active: Vec<InFlight>,
    pending_send: Option<(u64, Bytes, InFlight)>,
    burst: u8,
}

impl Lane {
    fn new(backend: Backend, recv: h2::RecvStream, send: h2::SendStream<Bytes>) -> Self {
        let ticks = interval(backend.0.limits.sweep());
        Self {
            backend,
            reader: Reader::new(recv),
            send,
            sessions: HashMap::new(),
            poll_order: VecDeque::new(),
            ticks,
            buf: vec![0; RECV_SIZE],
            batch: Batch::default(),
            flushing: None,
            active: Vec::with_capacity(BATCH_PACKETS),
            pending_send: None,
            burst: 0,
        }
    }

    fn poll_pending_send(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        let Some((id, payload, _)) = &self.pending_send else {
            return Poll::Ready(());
        };
        let id = *id;
        if let Some(session) = self.sessions.get(&id) {
            if let Err(e) = ready!(poll_send_upstream(&session.socket, payload, cx)) {
                log::debug!("UDP upstream send: {e}");
                self.sessions.remove(&id);
            }
        }
        self.pending_send = None;
        Poll::Ready(())
    }

    fn forward_packet(&mut self, cx: &mut Context<'_>, packet: Datagram) -> Poll<()> {
        let Datagram { id, payload } = packet;

        match self.sessions.entry(id) {
            std::collections::hash_map::Entry::Occupied(entry) => {
                let in_flight = entry.get().activity.busy();
                match poll_send_upstream(&entry.get().socket, &payload, cx) {
                    Poll::Pending => {
                        self.pending_send = Some((id, payload, in_flight));
                        return Poll::Pending;
                    }
                    Poll::Ready(Ok(())) => {}
                    Poll::Ready(Err(e)) => {
                        log::debug!("UDP upstream send: {e}");
                        entry.remove();
                    }
                }
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                let (permit, socket) = match self.backend.open_socket() {
                    Ok(Some(opened)) => opened,
                    Ok(None) => return Poll::Ready(()),
                    Err(e) => {
                        log::debug!("UDP upstream socket: {e}");
                        return Poll::Ready(());
                    }
                };
                let activity = Arc::<Activity>::default();
                let in_flight = activity.busy();
                let send_res = poll_send_upstream(&socket, &payload, cx);
                if let Poll::Ready(Err(e)) = send_res {
                    log::debug!("UDP upstream send: {e}");
                    return Poll::Ready(());
                }

                entry.insert(Session {
                    socket,
                    activity,
                    _permit: permit,
                });
                self.poll_order.push_back(id);

                if send_res.is_pending() {
                    self.pending_send = Some((id, payload, in_flight));
                    return Poll::Pending;
                }
            }
        }

        Poll::Ready(())
    }

    fn poll_inbound(&mut self, cx: &mut Context<'_>, more_work: &mut bool) -> Poll<io::Result<()>> {
        ready!(self.poll_pending_send(cx));

        for _ in 0..READ_POOL_BATCH {
            let Some(packet) = ready!(self.reader.poll_next(cx))? else {
                return Poll::Ready(Ok(()));
            };
            ready!(self.forward_packet(cx, packet));
        }

        *more_work = true;
        Poll::Pending
    }

    fn poll_outbound(
        &mut self,
        cx: &mut Context<'_>,
        more_work: &mut bool,
    ) -> Poll<io::Result<()>> {
        if let Some(ref mut chunk) = self.flushing {
            ready!(poll_flush(chunk, &mut self.send, cx))?;
            self.flushing = None;
            self.active.clear();
        }

        let mut remaining = self.poll_order.len();
        while remaining > 0 && self.batch.can_append() && self.active.len() < BATCH_PACKETS {
            remaining -= 1;
            let Some(id) = self.poll_order.pop_front() else {
                break;
            };
            let Some(session) = self.sessions.get(&id) else {
                continue;
            };

            let mut remove = false;
            for _ in 0..REPLY_READ_CAP {
                if !self.batch.can_append() || self.active.len() >= BATCH_PACKETS {
                    break;
                }
                match session.socket.poll_recv(cx, &mut self.buf) {
                    Poll::Pending => break,
                    Poll::Ready(Ok(n)) if n <= MAX_PAYLOAD => {
                        self.batch.push(id, &self.buf[..n]);
                        self.active.push(session.activity.busy());
                    }
                    Poll::Ready(Ok(_)) => {}
                    Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::ConnectionRefused => {}
                    Poll::Ready(Err(e)) => {
                        log::debug!("UDP upstream session ended: {e}");
                        remove = true;
                        break;
                    }
                }
            }

            if remove {
                self.sessions.remove(&id);
            } else {
                self.poll_order.push_back(id);
            }
        }

        let hit_batch_cap = !self.batch.can_append() || self.active.len() >= BATCH_PACKETS;

        if !self.batch.is_empty() {
            let mut chunk = self.batch.take();
            if poll_flush(&mut chunk, &mut self.send, cx)?.is_pending() {
                self.flushing = Some(chunk);
                return Poll::Pending;
            }
            self.active.clear();
        }

        if hit_batch_cap {
            *more_work = true;
        }
        Poll::Ready(Ok(()))
    }
}

impl Future for Lane {
    type Output = io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        loop {
            let mut more_work = false;

            if let Poll::Ready(res) = self.poll_inbound(cx, &mut more_work) {
                return Poll::Ready(res);
            }

            if let Poll::Ready(Err(e)) = self.poll_outbound(cx, &mut more_work) {
                return Poll::Ready(Err(e));
            }

            let limits = self.backend.0.limits;
            while self.ticks.poll_tick(cx).is_ready() {
                self.sessions.retain(|_, session| session.active(limits));
            }

            if !more_work {
                return Poll::Pending;
            }

            self.burst = self.burst.wrapping_add(1);
            if self.burst >= LANE_BURST {
                self.burst = 0;
                cx.waker().wake_by_ref();
                return Poll::Pending;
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

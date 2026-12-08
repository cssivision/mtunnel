use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc,
};

use awak::net::UdpSocket;
use awak::time::interval;
use bytes::Bytes;
use futures_channel::{mpsc, oneshot};
use futures_util::future::{select, Either};
use h2::server::SendResponse;
use http::{HeaderValue, Response, StatusCode};

use super::{
    enqueue,
    frame::{write_loop, Reader},
    h2_error, Activity, Burst, Datagram, Limits, QueuedDatagram, HEADER, MAX_PAYLOAD,
    MAX_POOL_STREAMS, POOLED, POOL_QUEUE, RECV_SIZE,
};
use crate::{config, connection::until_either};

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
        let mut send = respond.send_response(response, false).map_err(h2_error)?;

        let backend = self.clone();
        awak::spawn(async move {
            let _permit = permit;
            let reader = Reader::new(recv);
            let (tx, rx) = mpsc::channel(POOL_QUEUE);

            let result =
                until_either(backend.read_pool(reader, tx), write_loop(&mut send, rx)).await;
            if let Err(e) = result {
                log::debug!("UDP server lane ended: {e}");
            }
            send.send_reset(h2::Reason::CANCEL);
        })
        .detach();
        Ok(())
    }

    async fn read_pool(
        &self,
        mut reader: Reader,
        replies: mpsc::Sender<QueuedDatagram>,
    ) -> io::Result<()> {
        // Session IDs are scoped to a single pooled HTTP/2 stream, so no global lock is needed.
        let mut sessions = HashMap::<u64, Session>::new();
        let mut ticks = interval(self.0.limits.sweep());
        let mut burst = Burst::default();

        loop {
            burst.step().await;

            // Do not cancel a partially read datagram when the timer ticks.
            let mut next = std::pin::pin!(reader.next());
            let packet = loop {
                match select(std::pin::pin!(ticks.tick()), next.as_mut()).await {
                    Either::Right((packet, _)) => break packet?,
                    Either::Left(_) => {
                        sessions.retain(|_, session| session.active(self.0.limits));
                    }
                }
            };

            let Some(packet) = packet else { return Ok(()) };
            let Datagram { id, payload } = packet;

            match sessions.entry(id) {
                std::collections::hash_map::Entry::Occupied(entry) => {
                    if let Err(e) = entry.get().forward(&payload).await {
                        log::debug!("UDP upstream send: {e}");
                        entry.remove();
                    }
                }
                std::collections::hash_map::Entry::Vacant(entry) => {
                    match self.open(id, replies.clone()) {
                        Ok(Some(session)) => match session.forward(&payload).await {
                            Ok(()) => {
                                entry.insert(session);
                            }
                            Err(e) => log::debug!("UDP upstream send: {e}"),
                        },
                        Ok(None) => {}
                        Err(e) => log::debug!("UDP upstream socket: {e}"),
                    }
                }
            }
        }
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

    fn open(&self, id: u64, replies: mpsc::Sender<QueuedDatagram>) -> io::Result<Option<Session>> {
        let Some((permit, socket)) = self.open_socket()? else {
            return Ok(None);
        };

        let upstream = Arc::new(PooledSocket {
            socket,
            activity: Arc::default(),
            failed: AtomicBool::new(false),
            _permit: permit,
        });

        let read = upstream.clone();
        let (cancel_tx, cancel_rx) = oneshot::channel::<()>();
        awak::spawn(async move {
            if let Err(e) = read.replies(id, replies, cancel_rx).await {
                read.failed.store(true, Ordering::Relaxed);
                log::debug!("UDP upstream session ended: {e}");
            }
        })
        .detach();

        Ok(Some(Session {
            upstream,
            _cancel: cancel_tx,
        }))
    }
}

/// Server-side UDP flow handle tying an upstream socket to its receive-task cancellation token.
struct Session {
    upstream: Arc<PooledSocket>,
    _cancel: oneshot::Sender<()>,
}

impl Session {
    fn active(&self, limits: Limits) -> bool {
        !self.upstream.failed.load(Ordering::Relaxed)
            && !self.upstream.activity.is_idle(limits.idle)
    }

    async fn forward(&self, payload: &[u8]) -> io::Result<()> {
        if self.upstream.failed.load(Ordering::Relaxed) {
            return Err(io::Error::other("UDP upstream receive task ended"));
        }
        let _in_flight = self.upstream.activity.busy();
        send_upstream(&self.upstream.socket, payload).await
    }
}

/// Connected upstream UDP socket with activity tracking and its capacity [`Permit`].
struct PooledSocket {
    socket: UdpSocket,
    activity: Arc<Activity>,
    failed: AtomicBool,
    _permit: Permit,
}

impl PooledSocket {
    async fn replies(
        &self,
        id: u64,
        mut replies: mpsc::Sender<QueuedDatagram>,
        mut cancel: oneshot::Receiver<()>,
    ) -> io::Result<()> {
        let mut buf = vec![0; RECV_SIZE];
        let mut burst = Burst::default();
        loop {
            burst.step().await;
            // Idle eviction stops the next read, but cannot cancel a reply
            // already read from the socket and waiting for queue capacity.
            let result = match select(&mut cancel, std::pin::pin!(self.socket.recv(&mut buf))).await
            {
                Either::Left(_) => return Ok(()),
                Either::Right((result, _)) => result,
            };
            match result {
                Ok(n) if n <= MAX_PAYLOAD => {
                    let in_flight = self.activity.busy();
                    enqueue(
                        &mut replies,
                        QueuedDatagram {
                            packet: Datagram {
                                id,
                                payload: Bytes::copy_from_slice(&buf[..n]),
                            },
                            in_flight,
                        },
                    )
                    .await
                    .map_err(io::Error::other)?;
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {}
                Err(e) => return Err(e),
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

async fn send_upstream(socket: &UdpSocket, data: &[u8]) -> io::Result<()> {
    match socket.send(data).await {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
            log::debug!("UDP upstream send: {e}");
            Ok(())
        }
        Err(e) => Err(e),
    }
}

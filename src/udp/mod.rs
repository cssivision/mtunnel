use std::io;
use std::sync::{Arc, Mutex};
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_channel::mpsc;

mod client;
mod frame;
mod server;

pub(crate) use client::{run as run_client, Client};
pub(crate) use server::Backend;

pub(crate) const HEADER: &str = "mtunnel-udp";
pub(crate) const POOLED: &str = "pooled-v1";

// Maximum UDP datagram payload over IPv4 (65535 - 20 IP - 8 UDP).
const MAX_PAYLOAD: usize = 65_507;
// Read one byte past MAX_PAYLOAD so oversized datagrams can be detected and dropped.
const RECV_SIZE: usize = MAX_PAYLOAD + 1;

const POOL_QUEUE: usize = 64;
const CLIENT_REPLY_QUEUE: usize = 128;
const MAX_POOL_STREAMS: usize = 64;
const DEFAULT_POOL_STREAMS: usize = 4;

fn pool_streams(configured: Option<usize>) -> io::Result<usize> {
    match configured.unwrap_or(DEFAULT_POOL_STREAMS) {
        streams @ 1..=MAX_POOL_STREAMS => Ok(streams),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("udp_streams must be between 1 and {MAX_POOL_STREAMS}"),
        )),
    }
}

/// A single UDP datagram tagged with its multiplexed session ID.
struct Datagram {
    id: u64,
    payload: Bytes,
}

/// Keeps an idle session alive while a datagram is waiting for capacity, queued,
/// or being written. Starts the idle period when the last write finishes.
struct Activity(Mutex<ActivityState>);

/// Tracks the last completion timestamp and number of in-flight datagrams for a session.
struct ActivityState {
    last_progress: Instant,
    pending: usize,
}

impl Default for Activity {
    fn default() -> Self {
        Self(Mutex::new(ActivityState {
            last_progress: Instant::now(),
            pending: 0,
        }))
    }
}

impl Activity {
    fn busy(self: &Arc<Self>) -> InFlight {
        self.0.lock().unwrap().pending += 1;
        InFlight {
            activity: self.clone(),
        }
    }

    fn is_idle(&self, idle: Duration) -> bool {
        let activity = self.0.lock().unwrap();
        activity.pending == 0 && activity.last_progress.elapsed() >= idle
    }
}

/// RAII guard that marks an [`Activity`] busy until the associated datagram completes.
struct InFlight {
    activity: Arc<Activity>,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut activity = self.activity.0.lock().unwrap();
        activity.last_progress = Instant::now();
        activity.pending -= 1;
    }
}

/// Outbound or reply datagram paired with its [`InFlight`] activity guard.
struct QueuedDatagram {
    packet: Datagram,
    in_flight: InFlight,
}

fn poll_enqueue<T>(
    tx: &mut mpsc::Sender<T>,
    packet: &mut Option<T>,
    cx: &mut Context<'_>,
) -> Poll<Result<(), mpsc::SendError>> {
    ready!(tx.poll_ready(cx))?;
    Poll::Ready(tx.start_send(packet.take().unwrap()))
}

async fn enqueue<T>(tx: &mut mpsc::Sender<T>, packet: T) -> Result<(), mpsc::SendError> {
    let mut packet = Some(packet);
    std::future::poll_fn(|cx| poll_enqueue(tx, &mut packet, cx)).await
}

/// Validated UDP idle timeout and maximum concurrent session limits.
#[derive(Clone, Copy)]
struct Limits {
    idle: Duration,
    sessions: usize,
}

impl Limits {
    fn new(idle: Option<u64>, sessions: Option<usize>) -> io::Result<Self> {
        let secs = idle.unwrap_or(60);
        let sessions = sessions.unwrap_or(1024);

        if secs == 0 || sessions == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "udp_idle_secs and udp_max_sessions must be positive",
            ));
        }

        Ok(Self {
            idle: Duration::from_secs(secs),
            sessions,
        })
    }

    fn sweep(self) -> Duration {
        self.idle.min(Duration::from_secs(1))
    }
}

pub(crate) fn h2_error(e: h2::Error) -> io::Error {
    io::Error::other(e)
}

/// Cooperative yield counter that prevents a busy UDP loop from starving sibling tasks.
#[derive(Default)]
struct Burst(u8);

impl Burst {
    // Let the other direction and the idle timer run even with a hot socket.
    async fn step(&mut self) {
        self.0 += 1;
        if self.0 < 64 {
            return;
        }

        self.0 = 0;
        let mut yielded = false;
        std::future::poll_fn(|cx| {
            if std::mem::replace(&mut yielded, true) {
                Poll::Ready(())
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })
        .await;
    }
}

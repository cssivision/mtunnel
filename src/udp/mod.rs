use std::io;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, OnceLock,
};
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

// Pack in-flight count (high 20 bits) and last completion time in ms (low 44 bits)
// into one atomic word so hot-path datagrams avoid mutexes.
const PENDING_SHIFT: u32 = 44;
const PENDING_ONE: u64 = 1 << PENDING_SHIFT;
const TIME_MASK: u64 = PENDING_ONE - 1;

fn now_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let ms = EPOCH.get_or_init(Instant::now).elapsed().as_millis();
    (ms as u64) & TIME_MASK
}

/// Keeps an idle session alive while a datagram is waiting for capacity, queued,
/// or being written. Starts the idle period when the last write finishes.
struct Activity(AtomicU64);

impl Default for Activity {
    fn default() -> Self {
        Self(AtomicU64::new(now_ms()))
    }
}

impl Activity {
    fn busy(self: &Arc<Self>) -> InFlight {
        let prev = self.0.fetch_add(PENDING_ONE, Ordering::Relaxed);
        debug_assert!((prev >> PENDING_SHIFT) < ((1 << 20) - 1));
        InFlight {
            activity: self.clone(),
        }
    }

    fn is_idle(&self, idle: Duration) -> bool {
        let state = self.0.load(Ordering::Relaxed);
        if (state >> PENDING_SHIFT) != 0 {
            return false;
        }
        if idle.is_zero() {
            return true;
        }

        let last_ms = state & TIME_MASK;
        let elapsed_ms = now_ms().saturating_sub(last_ms);
        u128::from(elapsed_ms) >= idle.as_millis()
    }
}

/// RAII guard that marks an [`Activity`] busy until the associated datagram completes.
struct InFlight {
    activity: Arc<Activity>,
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let mut cur = self.activity.0.load(Ordering::Relaxed);
        let mut now = None;

        loop {
            let pending = (cur >> PENDING_SHIFT) - 1;
            // Only sample the clock when the final in-flight datagram finishes.
            let last_ms = if pending == 0 {
                *now.get_or_insert_with(now_ms)
            } else {
                cur & TIME_MASK
            };
            let next = (pending << PENDING_SHIFT) | last_ms;

            match self.activity.0.compare_exchange_weak(
                cur,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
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

#[cfg(test)]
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

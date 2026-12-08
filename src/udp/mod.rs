use std::io;
use std::task::{ready, Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_channel::mpsc;

mod client;
mod frame;
mod server;

pub(crate) use client::{run as run_client, Client};
pub(crate) use server::Server;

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

fn poll_enqueue<T>(
    tx: &mut mpsc::Sender<T>,
    packet: &mut Option<T>,
    cx: &mut Context<'_>,
) -> Poll<Result<(), mpsc::SendError>> {
    ready!(tx.poll_ready(cx))?;
    Poll::Ready(tx.start_send(packet.take().unwrap()))
}

fn idle_timeout(configured: Option<u64>) -> io::Result<Duration> {
    let secs = configured.unwrap_or(60);
    if secs == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "udp_idle_secs must be positive",
        ));
    }
    Ok(Duration::from_secs(secs))
}

fn sweep_interval(idle: Duration) -> Duration {
    idle.min(Duration::from_secs(1))
}

pub(crate) fn h2_error(e: h2::Error) -> io::Error {
    io::Error::other(e)
}

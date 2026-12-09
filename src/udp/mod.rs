use std::io;
use std::task::{ready, Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use futures_channel::mpsc;

mod client;
mod frame;
mod server;

pub(crate) use client::Client;
pub(crate) use server::Forwarder;

pub(crate) const HEADER: &str = "mtunnel-udp";
pub(crate) const POOLED: &str = "pooled-v1";

// Maximum UDP datagram payload over IPv4 (65535 - 20 IP - 8 UDP).
const MAX_PAYLOAD: usize = 65_507;
// Read one byte past MAX_PAYLOAD so oversized datagrams can be detected and dropped.
const RECV_SIZE: usize = MAX_PAYLOAD + 1;

const POOL_QUEUE: usize = 64;
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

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

pub(crate) fn h2_error(e: h2::Error) -> io::Error {
    io::Error::other(e)
}

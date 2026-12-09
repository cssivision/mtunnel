use std::io;
use std::time::Duration;

use bytes::Bytes;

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

const IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// A single UDP datagram tagged with its multiplexed session ID.
struct Datagram {
    id: u64,
    payload: Bytes,
}

pub(crate) fn h2_error(e: h2::Error) -> io::Error {
    io::Error::other(e)
}

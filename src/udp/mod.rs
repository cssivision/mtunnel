use std::io;
use std::net::SocketAddr;
use std::task::{ready, Context, Poll};
use std::time::Duration;

use awak::net::UdpSocket;
use bytes::{Buf, BufMut, Bytes, BytesMut};
use socket2::SockRef;

mod client;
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

// Wire record layout: [8-byte big-endian session id][2-byte big-endian length][payload].
const RECORD_HEADER: usize = 10;
const BATCH_SIZE: usize = 64 * 1024;
const BATCH_ARENA_SIZE: usize = 128 * 1024;

/// A single UDP datagram tagged with its multiplexed session ID.
struct Datagram {
    id: u64,
    payload: Bytes,
}

enum DecodeState {
    Head {
        buf: [u8; RECORD_HEADER],
        filled: usize,
    },
    Data {
        id: u64,
        buf: BytesMut,
        len: usize,
    },
}

impl Default for DecodeState {
    fn default() -> Self {
        Self::Head {
            buf: [0; RECORD_HEADER],
            filled: 0,
        }
    }
}

/// Framed record codec multiplexing `(id, payload)` UDP datagrams over an HTTP/2 stream.
struct Framed {
    recv: h2::RecvStream,
    send: h2::SendStream<Bytes>,
    chunk: Bytes,
    write_buf: BytesMut,
    state: DecodeState,
}

impl Framed {
    fn new(recv: h2::RecvStream, send: h2::SendStream<Bytes>) -> Self {
        Self {
            recv,
            send,
            chunk: Bytes::new(),
            write_buf: BytesMut::with_capacity(BATCH_ARENA_SIZE),
            state: DecodeState::default(),
        }
    }

    fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Datagram>> {
        loop {
            while self.chunk.is_empty() {
                match ready!(self.recv.poll_data(cx)) {
                    Some(chunk) => {
                        let chunk = chunk.map_err(h2_error)?;
                        if !chunk.is_empty() {
                            self.recv
                                .flow_control()
                                .release_capacity(chunk.len())
                                .map_err(h2_error)?;
                            self.chunk = chunk;
                        }
                    }
                    None => {
                        return Poll::Ready(Err(match self.state {
                            DecodeState::Head { filled: 0, .. } => {
                                io::Error::new(io::ErrorKind::BrokenPipe, "UDP stream closed")
                            }
                            _ => {
                                io::Error::new(io::ErrorKind::UnexpectedEof, "truncated UDP record")
                            }
                        }));
                    }
                }
            }

            // Fast path: slice directly from the HTTP/2 DATA chunk without copying.
            if matches!(self.state, DecodeState::Head { filled: 0, .. })
                && self.chunk.len() >= RECORD_HEADER
            {
                let (id, len) = parse_header(&self.chunk)?;
                if self.chunk.len() >= RECORD_HEADER + len {
                    self.chunk.advance(RECORD_HEADER);
                    let payload = self.chunk.split_to(len);
                    return Poll::Ready(Ok(Datagram { id, payload }));
                }
            }

            match &mut self.state {
                DecodeState::Head { buf, filled } => {
                    let take = self.chunk.len().min(RECORD_HEADER - *filled);
                    buf[*filled..*filled + take].copy_from_slice(&self.chunk[..take]);
                    self.chunk.advance(take);
                    *filled += take;

                    if *filled == RECORD_HEADER {
                        let (id, len) = parse_header(buf)?;
                        if self.chunk.len() >= len {
                            let payload = self.chunk.split_to(len);
                            self.state = DecodeState::default();
                            return Poll::Ready(Ok(Datagram { id, payload }));
                        }

                        let mut payload = BytesMut::with_capacity(len);
                        payload.extend_from_slice(&self.chunk);
                        self.chunk.clear();
                        self.state = DecodeState::Data {
                            id,
                            buf: payload,
                            len,
                        };
                    }
                }
                DecodeState::Data { buf, len, .. } => {
                    let take = self.chunk.len().min(*len - buf.len());
                    buf.extend_from_slice(&self.chunk[..take]);
                    self.chunk.advance(take);

                    if buf.len() == *len {
                        let DecodeState::Data { id, buf, .. } = std::mem::take(&mut self.state)
                        else {
                            unreachable!();
                        };
                        return Poll::Ready(Ok(Datagram {
                            id,
                            payload: buf.freeze(),
                        }));
                    }
                }
            }
        }
    }

    /// Ensures the write buffer is below the coalescing threshold before encoding another record.
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if self.write_buf.len() >= BATCH_SIZE {
            ready!(self.poll_flush(cx))?;
        }
        Poll::Ready(Ok(()))
    }

    /// Encodes a record into the coalescing write buffer without immediately flushing to HTTP/2.
    fn encode(&mut self, id: u64, payload: &[u8]) {
        encode_record(&mut self.write_buf, id, payload);
    }

    /// Flushes all buffered records into HTTP/2 `DATA` frames as flow-control capacity allows.
    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while !self.write_buf.is_empty() {
            if self.send.capacity() < self.write_buf.len() {
                self.send.reserve_capacity(self.write_buf.len());
            }
            let capacity = match self.send.capacity() {
                0 => match ready!(self.send.poll_capacity(cx)) {
                    Some(res) => res.map_err(h2_error)?,
                    None => {
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "UDP stream closed",
                        )));
                    }
                },
                cap => cap,
            };

            if capacity > 0 {
                let n = capacity.min(self.write_buf.len());
                self.send
                    .send_data(self.write_buf.split_to(n).freeze(), false)
                    .map_err(h2_error)?;
            }
        }

        Poll::Ready(Ok(()))
    }

    fn send_reset(&mut self, reason: h2::Reason) {
        self.send.send_reset(reason);
    }
}

fn parse_header(buf: &[u8]) -> io::Result<(u64, usize)> {
    let id = u64::from_be_bytes(buf[..8].try_into().unwrap());
    let len = u16::from_be_bytes(buf[8..10].try_into().unwrap()) as usize;
    if len > MAX_PAYLOAD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversize UDP record",
        ));
    }
    Ok((id, len))
}

fn encode_record(dst: &mut BytesMut, id: u64, payload: &[u8]) {
    debug_assert!(payload.len() <= MAX_PAYLOAD);
    let needed = RECORD_HEADER + payload.len();
    if dst.capacity() - dst.len() < needed {
        dst.reserve(BATCH_ARENA_SIZE.max(needed));
    }
    dst.put_u64(id);
    dst.put_u16(payload.len() as u16);
    dst.extend_from_slice(payload);
}

pub(crate) fn bind_socket(addr: SocketAddr, buf_size: usize) -> io::Result<UdpSocket> {
    let socket = std::net::UdpSocket::bind(addr)?;
    let sock = SockRef::from(&socket);
    let _ = sock.set_recv_buffer_size(buf_size);
    let _ = sock.set_send_buffer_size(buf_size);
    UdpSocket::from_std(socket)
}

pub(crate) fn h2_error(e: h2::Error) -> io::Error {
    io::Error::other(e)
}

#[cfg(test)]
#[path = "../../tests/udp/unit.rs"]
mod tests;

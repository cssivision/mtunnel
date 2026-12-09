use std::io;
use std::task::{ready, Context, Poll};

use bytes::{Buf, BufMut, Bytes, BytesMut};

use super::{h2_error, Datagram, MAX_PAYLOAD};

// Wire record layout: [8-byte big-endian session id][2-byte big-endian length][payload].
const RECORD_HEADER: usize = 10;
const BATCH_SIZE: usize = 16 * 1024;
const BATCH_ARENA_SIZE: usize = 64 * 1024;
pub(super) const BATCH_PACKETS: usize = 32;

struct ChunkBuf {
    body: h2::RecvStream,
    chunk: Bytes,
    credit: usize,
}

impl ChunkBuf {
    fn new(body: h2::RecvStream) -> Self {
        Self {
            body,
            chunk: Bytes::new(),
            credit: 0,
        }
    }

    fn poll_refill(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        while self.chunk.is_empty() {
            match ready!(self.body.poll_data(cx)) {
                Some(chunk) => {
                    self.chunk = chunk.map_err(h2_error)?;
                    self.credit = self.chunk.len();
                }
                None => return Poll::Ready(Ok(false)),
            }
        }
        Poll::Ready(Ok(true))
    }

    fn release_if_empty(&mut self) -> io::Result<()> {
        // DATA chunks can contain several small datagrams. Return credit once
        // per fully parsed chunk rather than locking h2 for every header/body.
        if self.chunk.is_empty() && self.credit != 0 {
            self.body
                .flow_control()
                .release_capacity(std::mem::take(&mut self.credit))
                .map_err(h2_error)?;
        }
        Ok(())
    }

    fn advance(&mut self, len: usize) -> io::Result<()> {
        self.chunk.advance(len);
        self.release_if_empty()
    }

    fn split(&mut self, len: usize) -> io::Result<Bytes> {
        let out = self.chunk.split_to(len);
        self.release_if_empty()?;
        Ok(out)
    }
}

enum ReadState {
    Header {
        buf: [u8; RECORD_HEADER],
        filled: usize,
    },
    Payload {
        id: u64,
        buf: BytesMut,
        len: usize,
    },
}

impl Default for ReadState {
    fn default() -> Self {
        Self::Header {
            buf: [0; RECORD_HEADER],
            filled: 0,
        }
    }
}

/// Framed record reader decoding `(id, payload)` UDP datagrams from an HTTP/2 body.
pub(super) struct Reader {
    chunks: ChunkBuf,
    state: ReadState,
}

impl Reader {
    pub(super) fn new(body: h2::RecvStream) -> Self {
        Self {
            chunks: ChunkBuf::new(body),
            state: ReadState::default(),
        }
    }

    pub(super) fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Datagram>>> {
        loop {
            if !ready!(self.chunks.poll_refill(cx))? {
                return Poll::Ready(match self.state {
                    ReadState::Header { filled: 0, .. } => Ok(None),
                    _ => Err(truncated()),
                });
            }

            // Fast path: the entire record is contiguous in the current HTTP/2 DATA chunk.
            if matches!(self.state, ReadState::Header { filled: 0, .. })
                && self.chunks.chunk.len() >= RECORD_HEADER
            {
                let (id, len) = parse_header(&self.chunks.chunk)?;
                if self.chunks.chunk.len() >= RECORD_HEADER + len {
                    self.chunks.chunk.advance(RECORD_HEADER);
                    let payload = self.chunks.split(len)?;
                    return Poll::Ready(Ok(Some(Datagram { id, payload })));
                }
            }

            match &mut self.state {
                ReadState::Header { buf, filled } => {
                    let take = self.chunks.chunk.len().min(RECORD_HEADER - *filled);
                    buf[*filled..*filled + take].copy_from_slice(&self.chunks.chunk[..take]);
                    self.chunks.advance(take)?;
                    *filled += take;

                    if *filled == RECORD_HEADER {
                        let (id, len) = parse_header(buf)?;
                        if self.chunks.chunk.len() >= len {
                            let payload = self.chunks.split(len)?;
                            self.state = ReadState::default();
                            return Poll::Ready(Ok(Some(Datagram { id, payload })));
                        }

                        let mut payload = BytesMut::with_capacity(len);
                        payload.extend_from_slice(&self.chunks.chunk);
                        self.chunks.advance(self.chunks.chunk.len())?;
                        self.state = ReadState::Payload {
                            id,
                            buf: payload,
                            len,
                        };
                    }
                }
                ReadState::Payload { buf, len, .. } => {
                    let take = self.chunks.chunk.len().min(*len - buf.len());
                    buf.extend_from_slice(&self.chunks.chunk[..take]);
                    self.chunks.advance(take)?;

                    if buf.len() == *len {
                        let ReadState::Payload { id, buf, .. } = std::mem::take(&mut self.state)
                        else {
                            unreachable!();
                        };
                        return Poll::Ready(Ok(Some(Datagram {
                            id,
                            payload: buf.freeze(),
                        })));
                    }
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) async fn next(&mut self) -> io::Result<Option<Datagram>> {
        std::future::poll_fn(|cx| self.poll_next(cx)).await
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

fn truncated() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "truncated UDP record")
}

/// Reusable write buffer that coalesces multiple UDP records into a single HTTP/2 `DATA` flush.
#[derive(Default)]
pub(super) struct Batch(BytesMut);

impl Batch {
    pub(super) fn push(&mut self, id: u64, payload: &[u8]) {
        debug_assert!(payload.len() <= MAX_PAYLOAD);
        let needed = RECORD_HEADER + payload.len();
        if self.0.capacity() - self.0.len() < needed {
            self.0.reserve(BATCH_ARENA_SIZE.max(needed));
        }
        self.0.put_u64(id);
        self.0.put_u16(payload.len() as u16);
        self.0.extend_from_slice(payload);
    }

    pub(super) fn can_append(&self) -> bool {
        self.0.len() < BATCH_SIZE
    }

    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn take(&mut self) -> Bytes {
        // Keep the remaining buffer capacity for the next batch; BytesMut can
        // also reclaim the front once h2 has dropped the previous batch.
        self.0.split().freeze()
    }
}

pub(super) fn poll_flush(
    batch: &mut Bytes,
    send: &mut h2::SendStream<Bytes>,
    cx: &mut Context<'_>,
) -> Poll<io::Result<()>> {
    while !batch.is_empty() {
        if send.capacity() < batch.len() {
            send.reserve_capacity(batch.len());
        }

        let capacity = if send.capacity() > 0 {
            send.capacity()
        } else {
            match ready!(send.poll_capacity(cx)) {
                Some(res) => res.map_err(h2_error)?,
                None => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "UDP stream closed",
                    )));
                }
            }
        };

        if capacity > 0 {
            send.send_data(batch.split_to(capacity.min(batch.len())), false)
                .map_err(h2_error)?;
        }
    }

    Poll::Ready(Ok(()))
}

#[cfg(test)]
#[path = "../../tests/udp/unit.rs"]
mod tests;

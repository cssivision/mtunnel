use std::io;
use std::task::{ready, Context, Poll};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use futures_channel::mpsc;
use futures_util::stream::StreamExt;

use super::{h2_error, Burst, Datagram, QueuedDatagram, MAX_PAYLOAD};

// Wire record layout: [8-byte big-endian session id][2-byte big-endian length][payload].
const RECORD_HEADER: usize = 10;
const BATCH_SIZE: usize = 16 * 1024;
pub(super) const BATCH_PACKETS: usize = 32;

enum ReadState {
    Header {
        buf: [u8; RECORD_HEADER],
        filled: usize,
    },
    Payload {
        id: u64,
        buf: Vec<u8>,
        filled: usize,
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
    body: h2::RecvStream,
    chunk: Bytes,
    chunk_credit: usize,
    state: ReadState,
}

impl Reader {
    pub(super) fn new(body: h2::RecvStream) -> Self {
        Self {
            body,
            chunk: Bytes::new(),
            chunk_credit: 0,
            state: ReadState::default(),
        }
    }

    fn release_chunk(
        body: &mut h2::RecvStream,
        chunk: &Bytes,
        chunk_credit: &mut usize,
    ) -> io::Result<()> {
        // DATA chunks can contain several small datagrams. Return credit once
        // per fully parsed chunk rather than locking h2 for every header/body.
        if chunk.is_empty() && *chunk_credit != 0 {
            body.flow_control()
                .release_capacity(std::mem::take(chunk_credit))
                .map_err(h2_error)?;
        }
        Ok(())
    }

    pub(super) fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<Option<Datagram>>> {
        loop {
            if matches!(self.state, ReadState::Header { filled: 0, .. }) {
                if let Some(packet) = self.try_next()? {
                    return Poll::Ready(Ok(Some(packet)));
                }
            }

            if self.chunk.is_empty() {
                match ready!(self.body.poll_data(cx)) {
                    Some(chunk) => {
                        self.chunk = chunk.map_err(h2_error)?;
                        self.chunk_credit = self.chunk.len();
                        continue;
                    }
                    None => {
                        return Poll::Ready(match self.state {
                            ReadState::Header { filled: 0, .. } => Ok(None),
                            _ => Err(truncated()),
                        });
                    }
                }
            }

            match &mut self.state {
                ReadState::Header { buf, filled } => {
                    let take = self.chunk.len().min(RECORD_HEADER - *filled);
                    buf[*filled..*filled + take].copy_from_slice(&self.chunk[..take]);
                    self.chunk.advance(take);
                    *filled += take;
                    Self::release_chunk(&mut self.body, &self.chunk, &mut self.chunk_credit)?;

                    if *filled == RECORD_HEADER {
                        let id = u64::from_be_bytes(buf[..8].try_into().unwrap());
                        let len = u16::from_be_bytes(buf[8..10].try_into().unwrap()) as usize;
                        if len > MAX_PAYLOAD {
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "oversize UDP record",
                            )));
                        }
                        if self.chunk.len() >= len {
                            let payload = self.chunk.split_to(len);
                            Self::release_chunk(
                                &mut self.body,
                                &self.chunk,
                                &mut self.chunk_credit,
                            )?;
                            self.state = ReadState::default();
                            return Poll::Ready(Ok(Some(Datagram { id, payload })));
                        }
                        self.state = ReadState::Payload {
                            id,
                            buf: vec![0; len],
                            filled: 0,
                        };
                    }
                }
                ReadState::Payload { buf, filled, .. } => {
                    let take = self.chunk.len().min(buf.len() - *filled);
                    buf[*filled..*filled + take].copy_from_slice(&self.chunk[..take]);
                    self.chunk.advance(take);
                    *filled += take;
                    Self::release_chunk(&mut self.body, &self.chunk, &mut self.chunk_credit)?;

                    if *filled == buf.len() {
                        let ReadState::Payload { id, buf, .. } = std::mem::take(&mut self.state)
                        else {
                            unreachable!();
                        };
                        return Poll::Ready(Ok(Some(Datagram {
                            id,
                            payload: buf.into(),
                        })));
                    }
                }
            }
        }
    }

    pub(super) async fn next(&mut self) -> io::Result<Option<Datagram>> {
        std::future::poll_fn(|cx| self.poll_next(cx)).await
    }

    /// Synchronously decodes the next datagram if the entire record is already buffered in `chunk`.
    pub(super) fn try_next(&mut self) -> io::Result<Option<Datagram>> {
        if self.chunk.len() < RECORD_HEADER {
            return Ok(None);
        }

        let id = u64::from_be_bytes(self.chunk[..8].try_into().unwrap());
        let len = u16::from_be_bytes(self.chunk[8..10].try_into().unwrap()) as usize;
        if len > MAX_PAYLOAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversize UDP record",
            ));
        }
        if self.chunk.len() < RECORD_HEADER + len {
            return Ok(None);
        }

        self.chunk.advance(RECORD_HEADER);
        let payload = self.chunk.split_to(len);
        Self::release_chunk(&mut self.body, &self.chunk, &mut self.chunk_credit)?;
        Ok(Some(Datagram { id, payload }))
    }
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
        self.0.reserve(RECORD_HEADER + payload.len());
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

    async fn flush(&mut self, send: &mut h2::SendStream<Bytes>) -> io::Result<()> {
        let mut batch = self.take();
        std::future::poll_fn(|cx| poll_flush(&mut batch, send, cx)).await
    }
}

pub(super) fn poll_flush(
    batch: &mut Bytes,
    send: &mut h2::SendStream<Bytes>,
    cx: &mut Context<'_>,
) -> Poll<io::Result<()>> {
    while !batch.is_empty() {
        send.reserve_capacity(batch.len());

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

pub(super) async fn write_loop(
    send: &mut h2::SendStream<Bytes>,
    mut rx: mpsc::Receiver<QueuedDatagram>,
) -> io::Result<()> {
    let mut burst = Burst::default();
    let mut batch = Batch::default();
    // Hold InFlight guards until the coalesced batch is handed to h2.
    let mut active = Vec::with_capacity(BATCH_PACKETS);

    while let Some(packet) = rx.next().await {
        burst.step().await;
        batch.push(packet.packet.id, &packet.packet.payload);
        active.push(packet.in_flight);

        // Drain immediately ready packets up to the batch budget to amortize DATA framing.
        for _ in 1..BATCH_PACKETS {
            if !batch.can_append() {
                break;
            }
            let Ok(packet) = rx.try_recv() else { break };
            batch.push(packet.packet.id, &packet.packet.payload);
            active.push(packet.in_flight);
        }

        batch.flush(send).await?;
        active.clear();
    }

    Ok(())
}

#[cfg(test)]
#[path = "../../tests/udp/unit.rs"]
mod tests;

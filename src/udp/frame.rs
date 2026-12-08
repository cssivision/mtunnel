use std::io;
use std::task::Poll;

use bytes::{Buf, BufMut, Bytes, BytesMut};
use futures_channel::mpsc;
use futures_util::stream::StreamExt;

use super::{h2_error, Burst, Datagram, QueuedDatagram, MAX_PAYLOAD};

// Wire record layout: [8-byte big-endian session id][2-byte big-endian length][payload].
const RECORD_HEADER: usize = 10;
const BATCH_SIZE: usize = 16 * 1024;
const BATCH_PACKETS: usize = 32;

/// Framed record reader decoding `(id, payload)` UDP datagrams from an HTTP/2 body.
pub(super) struct Reader {
    body: h2::RecvStream,
    chunk: Bytes,
    chunk_credit: usize,
}

impl Reader {
    pub(super) fn new(body: h2::RecvStream) -> Self {
        Self {
            body,
            chunk: Bytes::new(),
            chunk_credit: 0,
        }
    }

    fn release_drained_chunk(&mut self) -> io::Result<()> {
        // DATA chunks can contain several small datagrams. Return credit once
        // per fully parsed chunk rather than locking h2 for every header/body.
        if self.chunk.is_empty() && self.chunk_credit != 0 {
            self.body
                .flow_control()
                .release_capacity(std::mem::take(&mut self.chunk_credit))
                .map_err(h2_error)?;
        }
        Ok(())
    }

    async fn fill(&mut self, to: &mut [u8]) -> io::Result<usize> {
        let mut offset = 0;

        while offset < to.len() {
            if self.chunk.is_empty() {
                match self.body.data().await {
                    Some(chunk) => {
                        self.chunk = chunk.map_err(h2_error)?;
                        self.chunk_credit = self.chunk.len();
                    }
                    None => break,
                }
            }

            let size = self.chunk.len().min(to.len() - offset);
            to[offset..offset + size].copy_from_slice(&self.chunk[..size]);
            self.chunk.advance(size);
            self.release_drained_chunk()?;
            offset += size;
        }

        Ok(offset)
    }

    pub(super) async fn next(&mut self) -> io::Result<Option<Datagram>> {
        // Fast path: header already resides in the buffered DATA chunk.
        let (id, len) = if self.chunk.len() >= RECORD_HEADER {
            (self.chunk.get_u64(), self.chunk.get_u16() as usize)
        } else {
            let mut header = [0; RECORD_HEADER];
            match self.fill(&mut header).await? {
                0 => return Ok(None),
                RECORD_HEADER => {}
                _ => return Err(truncated()),
            }
            let mut header = &header[..];
            (header.get_u64(), header.get_u16() as usize)
        };
        self.release_drained_chunk()?;

        if len > MAX_PAYLOAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversize UDP record",
            ));
        }

        // Fast path: zero-copy split when the entire payload fits in the current chunk.
        if self.chunk.len() >= len {
            let payload = self.chunk.split_to(len);
            self.release_drained_chunk()?;
            return Ok(Some(Datagram { id, payload }));
        }

        let mut payload = vec![0; len];
        if self.fill(&mut payload).await? != len {
            return Err(truncated());
        }

        Ok(Some(Datagram {
            id,
            payload: payload.into(),
        }))
    }
}

fn truncated() -> io::Error {
    io::Error::new(io::ErrorKind::UnexpectedEof, "truncated UDP record")
}

/// Reusable write buffer that coalesces multiple UDP records into a single HTTP/2 `DATA` flush.
#[derive(Default)]
struct Batch(BytesMut);

impl Batch {
    fn push(&mut self, id: u64, payload: &[u8]) {
        debug_assert!(payload.len() <= MAX_PAYLOAD);
        self.0.reserve(RECORD_HEADER + payload.len());
        self.0.put_u64(id);
        self.0.put_u16(payload.len() as u16);
        self.0.extend_from_slice(payload);
    }

    fn can_append(&self) -> bool {
        self.0.len() < BATCH_SIZE
    }

    async fn flush(&mut self, send: &mut h2::SendStream<Bytes>) -> io::Result<()> {
        // Keep the remaining buffer capacity for the next batch; BytesMut can
        // also reclaim the front once h2 has dropped the previous batch.
        let mut batch = self.0.split().freeze();

        while !batch.is_empty() {
            send.reserve_capacity(batch.len());

            let capacity = std::future::poll_fn(|cx| {
                let available = send.capacity();
                if available > 0 {
                    Poll::Ready(Some(Ok(available)))
                } else {
                    send.poll_capacity(cx)
                }
            })
            .await
            .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "UDP stream closed"))?
            .map_err(h2_error)?;

            if capacity > 0 {
                send.send_data(batch.split_to(capacity.min(batch.len())), false)
                    .map_err(h2_error)?;
            }
        }

        Ok(())
    }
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

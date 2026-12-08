use std::future::Future;
use std::io;
use std::sync::Arc;
use std::task::Context;
use std::time::Duration;

use awak::net::{TcpListener, TcpStream};
use bytes::{BufMut, Bytes, BytesMut};
use futures_channel::mpsc;
use futures_util::StreamExt;
use tokio_util::compat::FuturesAsyncReadCompatExt;

use super::{Batch, Reader};
use crate::udp::{enqueue, pool_streams, Activity, Datagram, QueuedDatagram};

#[test]
fn pool_streams_defaults_to_four_and_requires_a_positive_bounded_count() {
    assert_eq!(pool_streams(None).unwrap(), 4);
    for streams in [1, 4, 8, 64] {
        assert_eq!(pool_streams(Some(streams)).unwrap(), streams);
    }
    for streams in [0, 65] {
        let err = pool_streams(Some(streams)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}

#[test]
fn full_queue_keeps_packet_and_session_until_forwarded() {
    awak::block_on(async {
        let (mut tx, mut rx) = mpsc::channel(0);
        let activity = Arc::<Activity>::default();
        let packet = |id| QueuedDatagram {
            packet: Datagram {
                id,
                payload: Bytes::from_static(b"payload"),
            },
            in_flight: activity.busy(),
        };
        enqueue(&mut tx, packet(0)).await.unwrap();
        let mut next = std::pin::pin!(enqueue(&mut tx, packet(1)));
        // A zero-size mpsc buffer has one reserved slot for its sender.
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(next.as_mut().poll(&mut cx).is_pending());
        assert_eq!(rx.next().await.unwrap().packet.id, 0);
        assert!(!activity.is_idle(Duration::ZERO));
        next.await.unwrap();
        let queued = rx.next().await.unwrap();
        assert_eq!(queued.packet.id, 1);
        assert_eq!(&queued.packet.payload[..], b"payload");
        assert!(!activity.is_idle(Duration::ZERO));
        drop(queued);
        assert!(activity.is_idle(Duration::ZERO));
    });
}

fn check_records(chunks: Vec<Bytes>, expected: Vec<(u64, Bytes)>, error: Option<io::ErrorKind>) {
    awak::block_on(async {
        awak::time::timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            let _server = awak::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut connection = h2::server::handshake(socket.compat()).await.unwrap();
                let (_, mut respond) = connection.accept().await.unwrap().unwrap();
                let mut stream = respond
                    .send_response(http::Response::new(()), false)
                    .unwrap();
                for chunk in chunks {
                    stream.send_data(chunk, false).unwrap();
                }
                stream.send_data(Bytes::new(), true).unwrap();
                let _ = connection.accept().await;
            });

            let socket = TcpStream::connect(addr).await.unwrap();
            // Use a tiny initial window so multi-chunk flow-control releases are exercised.
            let (client, conn) = h2::client::Builder::new()
                .initial_window_size(11)
                .handshake::<_, Bytes>(socket.compat())
                .await
                .unwrap();
            let _client = awak::spawn(conn);

            let (response, _) = client
                .ready()
                .await
                .unwrap()
                .send_request(http::Request::new(()), true)
                .unwrap();
            let mut reader = Reader::new(response.await.unwrap().into_body());

            for (id, payload) in expected {
                let packet = reader.next().await.unwrap().unwrap();
                assert_eq!(packet.id, id);
                assert_eq!(packet.payload, payload);
            }

            match error {
                Some(kind) => match reader.next().await {
                    Err(e) => assert_eq!(e.kind(), kind),
                    Ok(_) => panic!("expected invalid UDP record"),
                },
                None => assert!(reader.next().await.unwrap().is_none()),
            }
        })
        .await
        .unwrap();
    });
}

#[test]
fn parses_split_and_coalesced_records_with_empty_datagram() {
    let payload = Bytes::from_static(b"several chunks");
    let mut batch = Batch::default();
    batch.push(5, &payload);
    batch.push(6, b"");
    batch.push(7, b"last");
    let mut batch = batch.0;
    check_records(
        vec![
            batch.split_to(3).freeze(),
            batch.split_to(12).freeze(),
            batch.freeze(),
        ],
        vec![
            (5, payload),
            (6, Bytes::new()),
            (7, Bytes::from_static(b"last")),
        ],
        None,
    );
}

#[test]
fn rejects_partial_header_partial_payload_and_oversize() {
    check_records(
        vec![Bytes::from_static(b"short")],
        vec![],
        Some(io::ErrorKind::UnexpectedEof),
    );
    let mut header = BytesMut::new();
    header.put_u64(42);
    header.put_u16(8);
    check_records(
        vec![header.freeze(), Bytes::from_static(b"short")],
        vec![],
        Some(io::ErrorKind::UnexpectedEof),
    );
    let mut header = BytesMut::new();
    header.put_u64(42);
    header.put_u16(u16::MAX);
    check_records(
        vec![header.freeze()],
        vec![],
        Some(io::ErrorKind::InvalidData),
    );
}

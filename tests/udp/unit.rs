use std::future::poll_fn;
use std::io;
use std::time::Duration;

use awak::net::{TcpListener, TcpStream};
use bytes::{BufMut, Bytes, BytesMut};
use tokio_util::compat::FuturesAsyncReadCompatExt;

use super::{encode_record, Framed};
use crate::udp::Datagram;

async fn send_packet(framed: &mut Framed, id: u64, payload: &[u8]) -> io::Result<()> {
    poll_fn(|cx| framed.poll_ready(cx)).await?;
    framed.encode(id, payload);
    poll_fn(|cx| framed.poll_flush(cx)).await
}

async fn finish_send(framed: &mut Framed) {
    poll_fn(|cx| framed.poll_flush(cx)).await.unwrap();
    framed.send.send_data(Bytes::new(), true).unwrap();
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

            let (response, send) = client
                .ready()
                .await
                .unwrap()
                .send_request(http::Request::new(()), false)
                .unwrap();
            let mut framed = Framed::new(response.await.unwrap().into_body(), send);

            for (id, payload) in expected {
                let packet = poll_fn(|cx| framed.poll_recv(cx)).await.unwrap();
                assert_eq!(packet.id, id);
                assert_eq!(packet.payload, payload);
            }

            match error {
                Some(kind) => match poll_fn(|cx| framed.poll_recv(cx)).await {
                    Err(e) => assert_eq!(e.kind(), kind),
                    Ok(_) => panic!("expected invalid UDP record"),
                },
                None => match poll_fn(|cx| framed.poll_recv(cx)).await {
                    Err(e) => assert_eq!(e.kind(), io::ErrorKind::BrokenPipe),
                    Ok(_) => panic!("expected closed UDP stream"),
                },
            }
        })
        .await
        .unwrap();
    });
}

#[test]
fn sink_and_stream_roundtrip_records() {
    awak::block_on(async {
        awak::time::timeout(Duration::from_secs(5), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();

            let _server = awak::spawn(async move {
                let (socket, _) = listener.accept().await.unwrap();
                let mut connection = h2::server::handshake(socket.compat()).await.unwrap();
                let (req, mut respond) = connection.accept().await.unwrap().unwrap();
                let send = respond
                    .send_response(http::Response::new(()), false)
                    .unwrap();
                awak::spawn(async move {
                    let mut framed = Framed::new(req.into_body(), send);
                    loop {
                        match poll_fn(|cx| framed.poll_recv(cx)).await {
                            Ok(packet) => {
                                send_packet(&mut framed, packet.id, &packet.payload)
                                    .await
                                    .unwrap();
                            }
                            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => break,
                            Err(e) => panic!("UDP frame receive failed: {e}"),
                        }
                    }
                    finish_send(&mut framed).await;
                })
                .detach();
                let _ = connection.accept().await;
            });

            let socket = TcpStream::connect(addr).await.unwrap();
            let (client, conn) = h2::client::Builder::new()
                .handshake::<_, Bytes>(socket.compat())
                .await
                .unwrap();
            let _client = awak::spawn(conn);

            let (response, send) = client
                .ready()
                .await
                .unwrap()
                .send_request(http::Request::new(()), false)
                .unwrap();
            let mut framed = Framed::new(response.await.unwrap().into_body(), send);

            let first = Datagram {
                id: 1,
                payload: Bytes::from_static(b"hello"),
            };
            send_packet(&mut framed, first.id, &first.payload)
                .await
                .unwrap();
            let second = Datagram {
                id: 2,
                payload: Bytes::new(),
            };
            send_packet(&mut framed, second.id, &second.payload)
                .await
                .unwrap();
            finish_send(&mut framed).await;

            let first = poll_fn(|cx| framed.poll_recv(cx)).await.unwrap();
            assert_eq!(first.id, 1);
            assert_eq!(first.payload, Bytes::from_static(b"hello"));

            let second = poll_fn(|cx| framed.poll_recv(cx)).await.unwrap();
            assert_eq!(second.id, 2);
            assert!(second.payload.is_empty());

            match poll_fn(|cx| framed.poll_recv(cx)).await {
                Err(e) => assert_eq!(e.kind(), io::ErrorKind::BrokenPipe),
                Ok(_) => panic!("expected closed UDP stream"),
            }
        })
        .await
        .unwrap();
    });
}

#[test]
fn parses_split_and_coalesced_records_with_empty_datagram() {
    let payload = Bytes::from_static(b"several chunks");
    let mut batch = BytesMut::new();
    encode_record(&mut batch, 5, &payload);
    encode_record(&mut batch, 6, b"");
    encode_record(&mut batch, 7, b"last");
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

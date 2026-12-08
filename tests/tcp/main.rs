#[path = "../support/h2.rs"]
mod h2_peer;
#[path = "../support/tcp.rs"]
mod tcp;
#[path = "../support/tunnel.rs"]
mod tunnel;

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::pin::{pin, Pin};
use std::time::Duration;

use awak::time::timeout;
use futures_channel::oneshot;
use futures_io::AsyncRead;
use futures_util::future::{select, try_join, Either};

use tunnel::{Certificates, Tunnel, LOOPBACK};

fn check_payload(socket: &mut TcpStream, expected: &[u8]) -> io::Result<()> {
    let mut actual = vec![0; expected.len()];
    socket.read_exact(&mut actual)?;
    assert!(
        actual == expected,
        "TCP payload changed or reached the wrong stream"
    );
    Ok(())
}

fn open_pair(
    addr: SocketAddr,
    upstream: &TcpListener,
    tag: u8,
) -> io::Result<(TcpStream, TcpStream)> {
    let mut front = tcp::connect(addr)?;
    front.write_all(&[tag])?;
    let mut back = tcp::accept(upstream)?;
    check_payload(&mut back, &[tag])?;
    Ok((front, back))
}

#[test]
fn tcp_only_loopback() -> io::Result<()> {
    let upstream = TcpListener::bind(LOOPBACK)?;
    let certs = Certificates::new()?;
    let tunnel = Tunnel::start(&certs, upstream.local_addr()?, None, Some(4))?;

    let (mut front_a, mut back_a) = open_pair(tunnel.addr, &upstream, b'A')?;
    let (mut front_b, mut back_b) = open_pair(tunnel.addr, &upstream, b'B')?;
    let a: Vec<_> = (0..96 * 1024).map(|i| (i % 251) as u8).collect();
    let b: Vec<_> = a.iter().map(|byte| !byte).collect();

    front_a.write_all(&a)?;
    front_b.write_all(&b)?;
    check_payload(&mut back_b, &b)?;
    check_payload(&mut back_a, &a)?;

    back_b.write_all(&a)?;
    back_a.write_all(&b)?;
    check_payload(&mut front_a, &b)?;
    check_payload(&mut front_b, &a)?;

    // Closing one stream must not interrupt another on the same connection.
    drop(front_a);
    assert_eq!(back_a.read(&mut [0; 1])?, 0, "TCP EOF was not relayed");
    drop(back_a);
    front_b.write_all(b"still open")?;
    check_payload(&mut back_b, b"still open")?;
    Ok(())
}

#[test]
fn h2_open_stream_after_cancellation_and_reconnect() -> io::Result<()> {
    awak::block_on(async {
        timeout(Duration::from_secs(8), async {
            let peer = h2_peer::Peer::bind().await?;
            let mut client = peer.client();

            // No peer is accepting TLS yet. Cancel the queued caller.
            assert!(timeout(Duration::from_millis(30), client.new_stream())
                .await
                .is_err());

            let (close_tx, close_rx) = oneshot::channel::<()>();
            let _server = awak::spawn(async move {
                let mut h2 = peer.accept().await?;
                let (_request, mut respond) = h2
                    .accept()
                    .await
                    .ok_or_else(|| io::Error::other("missing first HTTP/2 stream"))?
                    .map_err(io::Error::other)?;
                let _send = respond
                    .send_response(http::Response::new(()), false)
                    .map_err(io::Error::other)?;

                // Wait until the client drops the first connection, rejecting unexpected streams.
                match select(pin!(h2.accept()), close_rx).await {
                    Either::Right((Ok(()), _)) => {}
                    _ => return Err(io::Error::other("unexpected stream before reconnect")),
                }
                drop(h2);

                let mut h2 = peer.accept().await?;
                // Neither caller can get a response until both have opened
                // their stream. This catches serialization of response waits.
                let mut requests = Vec::new();
                for _ in 0..2 {
                    requests.push(
                        h2.accept()
                            .await
                            .ok_or_else(|| io::Error::other("missing stream after reconnect"))?
                            .map_err(io::Error::other)?,
                    );
                }
                for (_request, mut respond) in requests {
                    respond
                        .send_response(http::Response::new(()), true)
                        .map_err(io::Error::other)?;
                }

                while h2.accept().await.is_some() {}
                Ok::<_, io::Error>(())
            });

            // Open the first stream on the initial connection, then force a reconnect.
            let mut stream = client.new_stream().await?;
            assert_eq!(stream.stream_id().as_u32(), 1);
            close_tx
                .send(())
                .map_err(|_| io::Error::other("could not close first connection"))?;
            let mut buf = [0; 1];
            assert!(
                std::future::poll_fn(|cx| Pin::new(&mut stream).poll_read(cx, &mut buf))
                    .await
                    .is_err()
            );

            // Both concurrent opens must succeed on the reconnected HTTP/2 session.
            let mut other = client.clone();
            let (a, b) = try_join(client.new_stream(), other.new_stream()).await?;
            let mut stream_ids = [a.stream_id().as_u32(), b.stream_id().as_u32()];
            stream_ids.sort_unstable();
            assert_eq!(stream_ids, [1, 3]);
            Ok(())
        })
        .await?
    })
}

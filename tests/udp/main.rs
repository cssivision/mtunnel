mod socket;
#[path = "../support/tcp.rs"]
mod tcp;
#[path = "../support/tunnel.rs"]
mod tunnel;

use std::io::{self, Read, Write};
use std::net::{TcpListener, UdpSocket};
use std::time::Duration;

use tunnel::{Certificates, Tunnel, UdpConfig, LOOPBACK};

fn recv(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<usize> {
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    socket.recv(buf)
}

fn no_reply(socket: &UdpSocket, payload: &[u8]) -> io::Result<()> {
    socket.set_read_timeout(Some(Duration::from_millis(200)))?;
    socket.send(payload)?;
    match socket.recv(&mut [0; 128]) {
        Err(e) if socket::timed_out(&e) => Ok(()),
        Err(e) => Err(e),
        Ok(_) => Err(io::Error::other(
            "unexpected reply to rejected UDP datagram",
        )),
    }
}

fn check_tcp(front_addr: std::net::SocketAddr, upstream: &TcpListener) -> io::Result<()> {
    let mut front = tcp::connect(front_addr)?;
    front.write_all(b"still TCP")?;
    let mut back = tcp::accept(upstream)?;
    let mut request = [0; 9];
    back.read_exact(&mut request)?;
    assert_eq!(&request, b"still TCP");
    back.write_all(b"TCP response")?;
    let mut response = [0; 12];
    front.read_exact(&mut response)?;
    assert_eq!(&response, b"TCP response");
    Ok(())
}

fn bind_shared_upstreams() -> io::Result<(TcpListener, socket::Echo)> {
    loop {
        let tcp = TcpListener::bind(LOOPBACK)?;
        match socket::Echo::start_on(tcp.local_addr()?, true) {
            Ok(echo) => return Ok((tcp, echo)),
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => continue,
            Err(e) => return Err(e),
        }
    }
}

#[test]
fn udp_loopback() -> io::Result<()> {
    let certs = Certificates::new()?;
    let (tcp, echo) = bind_shared_upstreams()?;
    let upstream = echo.addr;

    for streams in [None, Some(1), Some(4), Some(8)] {
        let config = |client_mode, server_mode| UdpConfig {
            client_mode,
            server_mode,
            streams,
        };
        let tunnel = Tunnel::start(&certs, upstream, Some(config("both", "both")), Some(4))?;

        let a = socket::client(tunnel.addr)?;
        let b = socket::client(tunnel.addr)?;
        socket::handshake(&a)?;
        socket::handshake(&b)?;

        // Each admitted peer must keep its own upstream UDP socket/port.
        a.send(b"what-port")?;
        b.send(b"what-port")?;
        let mut a_port = [0; 2];
        let mut b_port = [0; 2];
        assert_eq!(recv(&a, &mut a_port)?, 2);
        assert_eq!(recv(&b, &mut b_port)?, 2);
        assert_ne!(a_port, b_port, "shared upstream UDP port with {streams:?}");

        // Exercise zero-length, MTU-sized, multi-chunk, and max-payload datagrams.
        // Stop cleanly at the host's UDP datagram limit (e.g. macOS default 9216 B).
        let mut buf = vec![0; socket::BUFFER];
        for size in [0, 1, 1400, 9_000, 16_384, 32_000, 65_507] {
            let a_payload: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            let mut b_payload = a_payload.clone();
            if let Some(first) = b_payload.first_mut() {
                *first = b'b';
            }
            if let Err(e) = a.send(&a_payload) {
                if e.raw_os_error() == Some(libc::EMSGSIZE) {
                    break;
                }
                return Err(e);
            }
            b.send(&b_payload)?;

            let n = recv(&a, &mut buf)?;
            assert_eq!(&buf[..n], &a_payload);
            let n = recv(&b, &mut buf)?;
            assert_eq!(&buf[..n], &b_payload);
        }

        // TCP forwarding must keep working alongside active UDP forwarding.
        check_tcp(tunnel.addr, &tcp)?;
        drop(tunnel);

        // When UDP is disabled on the server, TCP continues to work and UDP is rejected.
        let tunnel = Tunnel::start(&certs, upstream, Some(config("both", "tcp")), Some(4))?;
        check_tcp(tunnel.addr, &tcp)?;
        no_reply(&socket::client(tunnel.addr)?, b"disabled")?;
        drop(tunnel);

        // In UDP-only mode, UDP works while no TCP listener is bound on local_addr.
        let tunnel = Tunnel::start(&certs, upstream, Some(config("udp", "udp")), Some(4))?;
        let udp_only = socket::client(tunnel.addr)?;
        socket::handshake(&udp_only)?;
        let tcp_err = std::net::TcpStream::connect(tunnel.addr).unwrap_err();
        assert_eq!(tcp_err.kind(), io::ErrorKind::ConnectionRefused);
    }

    Ok(())
}

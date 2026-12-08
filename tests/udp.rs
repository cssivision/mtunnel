mod support;
#[path = "support/tcp.rs"]
mod tcp;
#[path = "support/udp.rs"]
mod udp;

use std::io::{self, Read, Write};
use std::net::{TcpListener, UdpSocket};
use std::path::Path;
use std::thread;
use std::time::Duration;

use support::{Certificates, Tunnel, UdpConfig, LOOPBACK};

fn recv(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<usize> {
    socket.set_read_timeout(Some(Duration::from_secs(2)))?;
    socket.recv(buf)
}

fn no_reply(socket: &UdpSocket, payload: &[u8]) -> io::Result<()> {
    socket.set_read_timeout(Some(Duration::from_millis(200)))?;
    socket.send(payload)?;
    match socket.recv(&mut [0; 128]) {
        Err(e) if udp::timed_out(&e) => Ok(()),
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

#[test]
fn udp_loopback() -> io::Result<()> {
    let binary = Path::new(env!("CARGO_BIN_EXE_mtunnel"));
    let certs = Certificates::new()?;
    let echo = udp::Echo::start(true)?;
    for streams in [0, 1, 4, 8] {
        let tcp = TcpListener::bind(LOOPBACK)?;
        let config = |enabled_on_server| UdpConfig {
            target: echo.addr,
            streams,
            idle: 1,
            limit: 2,
            enabled_on_server,
        };
        let tunnel = Tunnel::start(
            binary,
            &certs,
            tcp.local_addr()?,
            Some(config(true)),
            Some(4),
        )?;
        let a = udp::client(tunnel.addr)?;
        let b = udp::client(tunnel.addr)?;
        let c = udp::client(tunnel.addr)?;
        udp::handshake(&a)?;
        udp::handshake(&b)?;
        a.send(b"what-port")?;
        b.send(b"what-port")?;
        let mut a_port = [0; 2];
        let mut b_port = [0; 2];
        assert_eq!(recv(&a, &mut a_port)?, 2);
        assert_eq!(recv(&b, &mut b_port)?, 2);
        assert_ne!(a_port, b_port, "shared upstream UDP port in mode {streams}");
        let mut buf = vec![0; udp::BUFFER];
        for size in [0, 1, 1400, 16_384, 32_000, 65_507] {
            let a_payload: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
            let mut b_payload = a_payload.clone();
            if let Some(first) = b_payload.first_mut() {
                *first = b'b';
            }
            a.send(&a_payload)?;
            b.send(&b_payload)?;
            let n = recv(&a, &mut buf)?;
            assert_eq!(&buf[..n], &a_payload);
            let n = recv(&b, &mut buf)?;
            assert_eq!(&buf[..n], &b_payload);
        }
        no_reply(&c, b"must-drop")?;
        // Let the two admitted peers expire before admitting the third.
        thread::sleep(Duration::from_millis(2200));
        udp::handshake(&c)?;
        check_tcp(tunnel.addr, &tcp)?;
        drop(tunnel);
        let tunnel = Tunnel::start(
            binary,
            &certs,
            tcp.local_addr()?,
            Some(config(false)),
            Some(4),
        )?;
        check_tcp(tunnel.addr, &tcp)?;
        no_reply(&udp::client(tunnel.addr)?, b"disabled")?;
    }
    Ok(())
}

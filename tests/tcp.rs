mod support;
#[path = "support/tcp.rs"]
mod tcp;

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;

use support::{Certificates, Tunnel, LOOPBACK};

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
    let binary = Path::new(env!("CARGO_BIN_EXE_mtunnel"));
    let upstream = TcpListener::bind(LOOPBACK)?;
    let certs = Certificates::new()?;
    let tunnel = Tunnel::start(binary, &certs, upstream.local_addr()?, None, Some(4))?;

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

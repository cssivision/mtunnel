use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use socket2::SockRef;

use super::tunnel::LOOPBACK;

pub const BUFFER: usize = 65_536;

fn bind(addr: SocketAddr) -> io::Result<UdpSocket> {
    let socket = UdpSocket::bind(addr)?;
    SockRef::from(&socket).set_recv_buffer_size(1024 * 1024)?;
    Ok(socket)
}

pub fn timed_out(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

/// Background loopback UDP echo server with optional upstream source-port reporting.
pub struct Echo {
    pub addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Echo {
    #[allow(dead_code)] // Used by UDP benchmarks.
    pub fn start(report_port: bool) -> io::Result<Self> {
        Self::start_on(LOOPBACK.into(), report_port)
    }

    pub fn start_on(addr: SocketAddr, report_port: bool) -> io::Result<Self> {
        let socket = bind(addr)?;
        let addr = socket.local_addr()?;
        socket.set_read_timeout(Some(Duration::from_millis(100)))?;
        socket.set_write_timeout(Some(Duration::from_millis(100)))?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();

        let thread = thread::spawn(move || {
            let mut buf = vec![0; BUFFER];
            while !stopped.load(Ordering::Relaxed) {
                match socket.recv_from(&mut buf) {
                    Ok((n, peer)) => {
                        let reply = if report_port && &buf[..n] == b"what-port" {
                            socket.send_to(&peer.port().to_be_bytes(), peer)
                        } else {
                            socket.send_to(&buf[..n], peer)
                        };
                        if let Err(e) = reply {
                            eprintln!("UDP echo send: {e}");
                        }
                    }
                    Err(e) if timed_out(&e) || e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        eprintln!("UDP echo receive: {e}");
                        break;
                    }
                }
            }
        });

        Ok(Self {
            addr,
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Echo {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.thread.take().unwrap().join();
    }
}

pub fn client(addr: SocketAddr) -> io::Result<UdpSocket> {
    let socket = bind(LOOPBACK.into())?;
    socket.connect(addr)?;
    Ok(socket)
}

pub fn handshake(socket: &UdpSocket) -> io::Result<()> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut buf = [0; 8];
    socket.set_read_timeout(Some(Duration::from_millis(150)))?;

    while Instant::now() < deadline {
        let nonce = NEXT.fetch_add(1, Ordering::Relaxed).to_be_bytes();
        socket.send(&nonce)?;
        match socket.recv(&mut buf) {
            Ok(n) if buf[..n] == nonce => return Ok(()),
            Ok(_) => {}
            Err(e) if timed_out(&e) || e.kind() == io::ErrorKind::ConnectionRefused => {}
            Err(e) => return Err(e),
        }
    }

    Err(io::Error::other(
        "UDP tunnel did not echo the warmup payload",
    ))
}

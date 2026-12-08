use std::fs::{self, DirBuilder, File};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

pub const LOOPBACK: (Ipv4Addr, u16) = (Ipv4Addr::LOCALHOST, 0);

/// Temporary directory holding embedded `localhost` TLS certificates and test configs.
pub struct Certificates(PathBuf);

impl Certificates {
    pub fn new() -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("mtunnel-test-{}-{id}", std::process::id()));
            match DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => break Self(path),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        };
        // The loopback-only certificate and public test key are embedded so
        // tests need neither OpenSSL nor a system trust store.
        fs::write(
            dir.0.join("cert.pem"),
            include_bytes!("tls/localhost-cert.pem"),
        )?;
        fs::write(
            dir.0.join("key.pem"),
            include_bytes!("tls/localhost-test-key.pem"),
        )?;
        Ok(dir)
    }
}

impl Drop for Certificates {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// UDP tunnel parameters passed to [`Tunnel::start`] for integration tests and benchmarks.
pub struct UdpConfig {
    pub target: SocketAddr,
    pub streams: Option<usize>,
    pub idle: u64,
    pub limit: usize,
    pub enabled_on_server: bool,
}

/// Spawned `mtunnel` child process configured with both client and server on loopback.
pub struct Tunnel {
    pub addr: SocketAddr,
    child: Child,
    log: PathBuf,
}

impl Tunnel {
    pub fn start(
        certs: &Certificates,
        tcp_target: SocketAddr,
        udp: Option<UdpConfig>,
        workers: Option<usize>,
    ) -> io::Result<Self> {
        let binary = Path::new(env!("CARGO_BIN_EXE_mtunnel")).canonicalize()?;
        let front = TcpListener::bind(LOOPBACK)?;
        let server = TcpListener::bind(LOOPBACK)?;
        let addr = front.local_addr()?;
        let server_addr = server.local_addr()?;

        let (mut client_udp, mut server_udp) = (String::new(), String::new());
        if let Some(udp) = udp {
            // Check that this TCP port can be used as a UDP port as well.
            std::net::UdpSocket::bind(addr)?;
            client_udp = format!(
                "udp_local_addr = \"{addr}\"\nudp_idle_secs = {}\nudp_max_sessions = {}",
                udp.idle, udp.limit,
            );
            if let Some(streams) = udp.streams {
                client_udp.push_str(&format!("\nudp_streams = {streams}"));
            }
            if udp.enabled_on_server {
                server_udp = format!(
                    "udp_remote_addr = \"{}\"\nudp_idle_secs = {}\nudp_max_sessions = {}",
                    udp.target, udp.idle, udp.limit,
                );
            }
        }

        let config = format!(
            "[client]\nlocal_addr = \"{addr}\"\nremote_addr = \"{server_addr}\"\n\
             domain_name = \"localhost\"\nca_certificate = \"cert.pem\"\n{client_udp}\n\
             [server]\nlocal_addr = \"{server_addr}\"\nremote_addr = \"{tcp_target}\"\n\
             server_cert = \"cert.pem\"\nserver_key = \"key.pem\"\n{server_udp}\n",
        );
        fs::write(certs.0.join("mtunnel.toml"), config)?;

        let log = certs.0.join("mtunnel.log");
        let output = File::create(&log)?;
        let mut command = Command::new(binary);
        command
            .current_dir(&certs.0)
            .args(["-c", "mtunnel.toml"])
            .stdout(Stdio::from(output.try_clone()?))
            .stderr(Stdio::from(output));
        if let Some(workers) = workers {
            command.env("AWAK_WORKERS", workers.to_string());
        }

        // The CLI binds its own sockets; release both reservations just before spawn.
        drop((front, server));
        let mut tunnel = Self {
            addr,
            child: command.spawn()?,
            log,
        };

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = tunnel.child.try_wait()? {
                return Err(tunnel.start_error(format!("mtunnel exited: {status}")));
            }
            if TcpStream::connect_timeout(&server_addr, Duration::from_millis(100)).is_ok() {
                return Ok(tunnel);
            }
            if Instant::now() >= deadline {
                return Err(tunnel.start_error("mtunnel not ready"));
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn start_error(&self, message: impl std::fmt::Display) -> io::Error {
        io::Error::other(format!(
            "{message}\n{}",
            fs::read_to_string(&self.log).unwrap_or_default()
        ))
    }

    #[allow(dead_code)] // Only benchmarks report process metrics.
    pub fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if thread::panicking() {
            eprintln!("{}", fs::read_to_string(&self.log).unwrap_or_default());
        }
    }
}

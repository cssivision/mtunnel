use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use futures_rustls::rustls::{self, pki_types::ServerName};
use futures_util::future::try_join;

use crate::{config, tcp, tls, udp, Connection};

#[derive(Clone)]
struct Dialer {
    tls_config: Arc<rustls::ClientConfig>,
    remote_addr: SocketAddr,
    server_name: ServerName<'static>,
}

impl Dialer {
    fn connect(self) -> Connection {
        Connection::new(self.tls_config, self.remote_addr, self.server_name)
    }
}

enum Listener {
    Tcp(tcp::Client),
    Udp(udp::Client),
}

impl Listener {
    async fn listen(self, conn: Connection) -> io::Result<()> {
        match self {
            Self::Tcp(tcp) => tcp.listen(conn).await,
            Self::Udp(udp) => udp.listen(conn).await,
        }
    }
}

pub struct Client {
    dialer: Dialer,
    listeners: Vec<Listener>,
}

impl Client {
    pub fn new(cfg: &config::Client) -> io::Result<Self> {
        let tls_config = Arc::new(tls::client(cfg)?);
        let remote_addr = cfg.remote_addr.parse().map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid remote_addr {:?}: {e}", cfg.remote_addr),
            )
        })?;
        let server_name = ServerName::try_from(cfg.domain_name.as_str())
            .map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid domain_name {:?}: {e}", cfg.domain_name),
                )
            })?
            .to_owned();
        let listeners = match cfg.mode {
            config::Mode::Tcp => vec![Listener::Tcp(tcp::Client::from_config(cfg))],
            config::Mode::Udp => vec![Listener::Udp(udp::Client::from_config(cfg)?)],
            config::Mode::Both => vec![
                Listener::Tcp(tcp::Client::from_config(cfg)),
                Listener::Udp(udp::Client::from_config(cfg)?),
            ],
        };

        Ok(Self {
            dialer: Dialer {
                tls_config,
                remote_addr,
                server_name,
            },
            listeners,
        })
    }

    pub async fn listen(self) -> io::Result<()> {
        // Run TCP and UDP on separate HTTP/2 connections and tasks so heavy UDP traffic cannot starve TCP streams.
        let mut tasks = self
            .listeners
            .into_iter()
            .map(|listener| {
                let dialer = self.dialer.clone();
                awak::spawn(async move { listener.listen(dialer.connect()).await })
            })
            .collect::<Vec<_>>()
            .into_iter();

        match (tasks.next(), tasks.next()) {
            (Some(first), Some(second)) => {
                try_join(first, second).await?;
                Ok(())
            }
            (Some(only), None) => only.await,
            (None, _) => Ok(()),
        }
    }
}

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Top-level TOML configuration; may enable a client, a server, or both.
#[derive(Serialize, Deserialize, Debug)]
pub struct Config {
    pub client: Option<Client>,
    pub server: Option<Server>,
}

/// Client-side tunnel settings for TCP listening, TLS/HTTP2 uplink, and optional UDP forwarding.
#[derive(Serialize, Deserialize, Debug)]
pub struct Client {
    pub local_addr: SocketAddr,
    pub remote_addr: String,
    pub domain_name: String,
    pub ca_certificate: String,
    #[serde(default)]
    pub buffer_size: Option<usize>,
    /// Local UDP bind address; enables UDP forwarding when set.
    pub udp_local_addr: Option<SocketAddr>,
    /// Number of pooled HTTP/2 streams used for multiplexed UDP forwarding.
    pub udp_streams: Option<usize>,
    /// Seconds of inactivity before an idle client UDP session is evicted.
    pub udp_idle_secs: Option<u64>,
    /// Maximum number of concurrent UDP client peer sessions.
    pub udp_max_sessions: Option<usize>,
}

/// Server-side tunnel settings for TLS termination and upstream TCP/UDP targets.
#[derive(Serialize, Deserialize, Debug)]
pub struct Server {
    pub local_addr: SocketAddr,
    pub remote_addr: String,
    pub server_cert: String,
    pub server_key: String,
    #[serde(default)]
    pub buffer_size: Option<usize>,
    /// Comma-separated upstream UDP target addresses; enables server-side UDP forwarding when set.
    pub udp_remote_addr: Option<String>,
    /// Seconds of inactivity before an idle upstream UDP socket is closed.
    pub udp_idle_secs: Option<u64>,
    /// Maximum number of concurrent upstream UDP sessions across all lanes.
    pub udp_max_sessions: Option<usize>,
}

impl Server {
    /// Parses comma-separated upstream UDP targets from `udp_remote_addr`.
    pub(crate) fn udp_targets(&self) -> io::Result<Vec<SocketAddr>> {
        self.udp_remote_addr
            .as_deref()
            .map(|addrs| {
                addrs
                    .split(',')
                    .map(|addr| {
                        addr.trim().parse().map_err(|e| {
                            io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("invalid udp_remote_addr {addr:?}: {e}"),
                            )
                        })
                    })
                    .collect()
            })
            .unwrap_or_else(|| Ok(Vec::new()))
    }

    pub fn remote_socket_addrs(&self) -> Vec<SocketAddr> {
        self.remote_addr
            .split(',')
            .map(|v| v.parse())
            .filter(|v| {
                if let Err(e) = v {
                    log::error!("invalid addr: {}", e);
                    false
                } else {
                    true
                }
            })
            .map(|v| v.unwrap())
            .collect()
    }
}

impl Config {
    pub fn new<P: AsRef<Path>>(path: P) -> io::Result<Config> {
        if path.as_ref().exists() {
            let contents = fs::read_to_string(path)?;
            let config = match toml::from_str(&contents) {
                Ok(c) => c,
                Err(e) => {
                    log::error!("{}", e);
                    return Err(io::Error::other(e));
                }
            };

            return Ok(config);
        }
        Err(io::Error::other(format!(
            "{:?} not exist",
            path.as_ref().to_str()
        )))
    }
}

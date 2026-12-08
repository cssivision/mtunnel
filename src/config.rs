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
    pub udp_local_addr: Option<SocketAddr>,
    pub udp_streams: Option<usize>,
    pub udp_idle_secs: Option<u64>,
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
    pub udp_remote_addr: Option<String>,
    pub udp_idle_secs: Option<u64>,
    pub udp_max_sessions: Option<usize>,
}

impl Server {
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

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

/// Transport mode enabled on the client's `local_addr` listener.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Tcp,
    Udp,
    Both,
}

/// Client-side tunnel settings for TCP listening, TLS/HTTP2 uplink, and optional UDP forwarding.
#[derive(Serialize, Deserialize, Debug)]
pub struct Client {
    pub local_addr: SocketAddr,
    pub remote_addr: String,
    pub domain_name: String,
    pub ca_certificate: String,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default)]
    pub buffer_size: Option<usize>,
    /// Number of pooled HTTP/2 streams used for multiplexed UDP forwarding.
    pub udp_streams: Option<usize>,
    /// Seconds of inactivity before an idle client UDP session is evicted.
    pub udp_idle_secs: Option<u64>,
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

#[cfg(test)]
mod tests {
    use super::{Config, Mode};

    fn parse_client_mode(extra: &str) -> Result<Mode, toml::de::Error> {
        let raw = format!(
            "[client]\nlocal_addr = \"127.0.0.1:8080\"\nremote_addr = \"127.0.0.1:8081\"\n\
             domain_name = \"localhost\"\nca_certificate = \"cert.pem\"\n{extra}"
        );
        let cfg: Config = toml::from_str(&raw)?;
        Ok(cfg.client.unwrap().mode)
    }

    #[test]
    fn client_mode_defaults_to_tcp_and_accepts_tcp_udp_both() {
        assert_eq!(parse_client_mode("").unwrap(), Mode::Tcp);
        assert_eq!(parse_client_mode("mode = \"tcp\"").unwrap(), Mode::Tcp);
        assert_eq!(parse_client_mode("mode = \"udp\"").unwrap(), Mode::Udp);
        assert_eq!(parse_client_mode("mode = \"both\"").unwrap(), Mode::Both);
        assert!(parse_client_mode("mode = \"quic\"").is_err());
    }

    #[test]
    fn example_config_parses() {
        let cfg = Config::new("config.toml").unwrap();
        assert_eq!(cfg.client.unwrap().mode, Mode::Tcp);
    }
}

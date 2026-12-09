use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::Path;

use serde::{Deserialize, Serialize};

const DEFAULT_UDP_STREAMS: usize = 4;
const MAX_UDP_STREAMS: usize = 64;

/// Top-level TOML configuration; may enable a client, a server, or both.
#[derive(Serialize, Deserialize, Debug)]
pub struct Config {
    pub client: Option<Client>,
    pub server: Option<Server>,
}

/// Transport mode enabled on the client listener or server upstream forwarding.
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
    /// Number of pooled HTTP/2 streams used for multiplexed UDP forwarding.
    pub udp_streams: Option<usize>,
}

impl Client {
    pub(crate) fn udp_streams(&self) -> io::Result<usize> {
        match self.udp_streams.unwrap_or(DEFAULT_UDP_STREAMS) {
            streams @ 1..=MAX_UDP_STREAMS => Ok(streams),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("udp_streams must be between 1 and {MAX_UDP_STREAMS}"),
            )),
        }
    }
}

/// Server-side tunnel settings for TLS termination and upstream TCP/UDP targets.
#[derive(Serialize, Deserialize, Debug)]
pub struct Server {
    pub local_addr: SocketAddr,
    pub remote_addr: String,
    pub server_cert: String,
    pub server_key: String,
    #[serde(default)]
    pub mode: Mode,
}

impl Server {
    /// Parses comma-separated upstream target addresses from `remote_addr`.
    pub(crate) fn targets(&self) -> io::Result<Vec<SocketAddr>> {
        self.remote_addr
            .split(',')
            .map(|addr| {
                let addr = addr.trim();
                addr.parse().map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("invalid remote_addr {addr:?}: {e}"),
                    )
                })
            })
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
    use std::io;

    use super::{Client, Config, Mode, Server};

    fn parse_client(extra: &str) -> Result<Client, toml::de::Error> {
        let raw = format!(
            "[client]\nlocal_addr = \"127.0.0.1:8080\"\nremote_addr = \"127.0.0.1:8081\"\n\
             domain_name = \"localhost\"\nca_certificate = \"cert.pem\"\n{extra}"
        );
        let cfg: Config = toml::from_str(&raw)?;
        Ok(cfg.client.unwrap())
    }

    fn parse_server(extra: &str) -> Result<Server, toml::de::Error> {
        let raw = format!(
            "[server]\nlocal_addr = \"127.0.0.1:8081\"\nremote_addr = \"127.0.0.1:8082\"\n\
             server_cert = \"cert.pem\"\nserver_key = \"key.pem\"\n{extra}"
        );
        let cfg: Config = toml::from_str(&raw)?;
        Ok(cfg.server.unwrap())
    }

    fn parse_client_mode(extra: &str) -> Result<Mode, toml::de::Error> {
        Ok(parse_client(extra)?.mode)
    }

    fn parse_server_mode(extra: &str) -> Result<Mode, toml::de::Error> {
        Ok(parse_server(extra)?.mode)
    }

    #[test]
    fn mode_defaults_to_tcp_and_accepts_tcp_udp_both() {
        for parse in [parse_client_mode, parse_server_mode] {
            assert_eq!(parse("").unwrap(), Mode::Tcp);
            assert_eq!(parse("mode = \"tcp\"").unwrap(), Mode::Tcp);
            assert_eq!(parse("mode = \"udp\"").unwrap(), Mode::Udp);
            assert_eq!(parse("mode = \"both\"").unwrap(), Mode::Both);
            assert!(parse("mode = \"quic\"").is_err());
        }
    }

    #[test]
    fn udp_streams_defaults_to_four_and_requires_a_positive_bounded_count() {
        assert_eq!(parse_client("").unwrap().udp_streams().unwrap(), 4);
        for streams in [1, 4, 8, 64] {
            let cfg = parse_client(&format!("udp_streams = {streams}")).unwrap();
            assert_eq!(cfg.udp_streams().unwrap(), streams);
        }
        for streams in [0, 65] {
            let cfg = parse_client(&format!("udp_streams = {streams}")).unwrap();
            let err = cfg.udp_streams().unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[test]
    fn example_config_parses() {
        let cfg = Config::new("config.toml").unwrap();
        assert_eq!(cfg.client.unwrap().mode, Mode::Tcp);
        assert_eq!(cfg.server.unwrap().mode, Mode::Tcp);
    }
}

use std::io;
use std::sync::Arc;

use awak::net::TcpListener;
use futures_rustls::rustls::pki_types::ServerName;

use super::{tls, until_either, Connection};
use crate::{config, tcp, udp};

pub async fn run(config: config::Client) -> io::Result<()> {
    let tls_config = Arc::new(tls::client(&config)?);
    let remote_addr = config.remote_addr.parse().expect("invalid remote addr");
    let domain_name = ServerName::try_from(config.domain_name.as_str())
        .expect("invalid domain name")
        .to_owned();

    match config.mode {
        config::Mode::Tcp => {
            let listener = TcpListener::bind(&config.local_addr).await?;
            let buffer_size = tcp::copy_buffer_size(config.buffer_size);
            let h2 = Connection::new(tls_config, remote_addr, domain_name);
            tcp::run_client(listener, h2, buffer_size).await
        }
        config::Mode::Udp => {
            let udp = udp::Client::bind(&config)?;
            let h2 = Connection::new(tls_config, remote_addr, domain_name);
            udp::run_client(udp, h2).await
        }
        config::Mode::Both => {
            let listener = TcpListener::bind(&config.local_addr).await?;
            let buffer_size = tcp::copy_buffer_size(config.buffer_size);
            let udp = udp::Client::bind(&config)?;
            let tcp_h2 = Connection::new(tls_config.clone(), remote_addr, domain_name.clone());
            let udp_h2 = Connection::new(tls_config, remote_addr, domain_name);
            let tcp = tcp::run_client(listener, tcp_h2, buffer_size);
            // Run UDP on a separate HTTP/2 connection so heavy UDP traffic cannot starve TCP streams.
            until_either(tcp, udp::run_client(udp, udp_h2)).await
        }
    }
}

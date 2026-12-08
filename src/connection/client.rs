use std::io;
use std::sync::Arc;

use awak::net::TcpListener;
use futures_rustls::rustls::pki_types::ServerName;

use super::{tls, until_either, Connection};
use crate::{config, tcp, udp};

pub async fn run(config: config::Client) -> io::Result<()> {
    let tls_config = Arc::new(tls::client(&config)?);
    let listener = TcpListener::bind(&config.local_addr).await?;
    let remote_addr = config.remote_addr.parse().expect("invalid remote addr");
    let domain_name = ServerName::try_from(config.domain_name.as_str())
        .expect("invalid domain name")
        .to_owned();
    let buffer_size = tcp::copy_buffer_size(config.buffer_size);

    let udp = udp::Client::bind(&config)?;
    let h2 = Connection::new(tls_config.clone(), remote_addr, domain_name.clone());
    let tcp = tcp::run_client(listener, h2, buffer_size);

    // Run UDP on a separate HTTP/2 connection so heavy UDP traffic cannot starve TCP streams.
    if let Some(udp) = udp {
        let h2 = Connection::new(tls_config, remote_addr, domain_name);
        until_either(tcp, udp::run_client(udp, h2)).await
    } else {
        tcp.await
    }
}

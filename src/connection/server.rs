use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use awak::net::{TcpListener, TcpStream};
use awak::time::timeout;
use futures_rustls::{server::TlsStream, TlsAcceptor};
use http::{Response, StatusCode};
use tokio_util::compat::FuturesAsyncReadCompatExt;

use super::tls;
use crate::{config, tcp, udp};

pub use crate::tcp::server::CONNECT_TIMEOUT;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(1);
const DEFAULT_CONN_WINDOW: u32 = 1024 * 1024 * 8; // 8mb
const DEFAULT_STREAM_WINDOW: u32 = 1024 * 1024; // 1mb
const ACCEPT_TLS_TIMEOUT: Duration = Duration::from_secs(3);

pub async fn run(cfg: config::Server) -> io::Result<()> {
    let config = tls::server(&cfg)?;
    let listener = TcpListener::bind(&cfg.local_addr).await?;
    let tls_acceptor = TlsAcceptor::from(Arc::new(config));
    let remote_addrs = cfg.remote_socket_addrs();
    let udp = udp::Backend::from_config(&cfg)?;
    let buffer_size = tcp::copy_buffer_size(cfg.buffer_size);

    loop {
        let (stream, addr) = listener.accept().await?;
        let _ = stream.set_nodelay(true);
        log::debug!("accept tcp from {:?}", addr);

        let tls_acceptor = tls_acceptor.clone();
        let remote_addrs = remote_addrs.clone();
        let udp = udp.clone();

        awak::spawn(async move {
            match timeout(ACCEPT_TLS_TIMEOUT, tls_acceptor.accept(stream)).await {
                Ok(stream) => match stream {
                    Ok(stream) => {
                        if let Err(e) = proxy(stream, remote_addrs, buffer_size, udp).await {
                            log::error!("proxy h2 connection fail: {:?}", e);
                        }
                    }
                    Err(e) => {
                        log::error!("accept stream err {:?}", e);
                    }
                },
                Err(e) => {
                    log::error!("accept stream timeout err {:?}", e);
                }
            }
        })
        .detach();
    }
}

async fn proxy(
    stream: TlsStream<TcpStream>,
    addrs: Vec<SocketAddr>,
    buffer_size: usize,
    udp_backend: Option<udp::Backend>,
) -> io::Result<()> {
    let mut h2 = timeout(
        HANDSHAKE_TIMEOUT,
        h2::server::Builder::new()
            .initial_connection_window_size(DEFAULT_CONN_WINDOW)
            .initial_window_size(DEFAULT_STREAM_WINDOW)
            .handshake(stream.compat()),
    )
    .await
    .map_err(io::Error::other)?
    .map_err(io::Error::other)?;

    let mut tcp = tcp::Backend::new(addrs, buffer_size);

    while let Some(request) = h2.accept().await {
        let (request, mut respond) = request.map_err(io::Error::other)?;

        // Dispatch pooled UDP control streams by header; all other requests are TCP tunnels.
        if let Some(header) = request.headers().get(udp::HEADER) {
            let result = match &udp_backend {
                Some(backend) if header == udp::POOLED => {
                    backend.accept(request.into_body(), respond)
                }
                _ => respond
                    .send_response(
                        Response::builder()
                            .status(StatusCode::NOT_IMPLEMENTED)
                            .body(())
                            .unwrap(),
                        true,
                    )
                    .map(|_| ())
                    .map_err(udp::h2_error),
            };
            if let Err(e) = result {
                log::debug!("UDP stream rejected: {e}");
            }
            continue;
        }

        tcp.accept(request, respond)?;
    }

    Ok(())
}

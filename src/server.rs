use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use awak::net::{TcpListener, TcpStream};
use awak::time::timeout;
use bytes::Bytes;
use futures_rustls::{server::TlsStream, TlsAcceptor};
use h2::server::SendResponse;
use http::{Request, Response, StatusCode};
use tokio_util::compat::FuturesAsyncReadCompatExt;

use crate::{config, tcp, tls, udp};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(1);
const DEFAULT_CONN_WINDOW: u32 = 1024 * 1024 * 8; // 8mb
const DEFAULT_STREAM_WINDOW: u32 = 1024 * 1024; // 1mb
const DEFAULT_MAX_FRAME_SIZE: u32 = 1024 * 64; // 64kb
const ACCEPT_TLS_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) trait Forward {
    fn forward(&self, recv: h2::RecvStream, respond: SendResponse<Bytes>) -> io::Result<()>;
}

#[derive(Clone)]
pub struct Server {
    local_addr: SocketAddr,
    tls_acceptor: TlsAcceptor,
    tcp: Option<tcp::Forwarder>,
    udp: Option<udp::Forwarder>,
}

impl Server {
    pub fn new(cfg: &config::Server) -> io::Result<Self> {
        let tls_acceptor = TlsAcceptor::from(Arc::new(tls::server(cfg)?));
        let (tcp, udp) = match cfg.mode {
            config::Mode::Tcp => (Some(tcp::Forwarder::from_config(cfg)?), None),
            config::Mode::Udp => (None, Some(udp::Forwarder::from_config(cfg)?)),
            config::Mode::Both => (
                Some(tcp::Forwarder::from_config(cfg)?),
                Some(udp::Forwarder::from_config(cfg)?),
            ),
        };
        Ok(Self {
            local_addr: cfg.local_addr,
            tls_acceptor,
            tcp,
            udp,
        })
    }

    pub async fn serve(&self) -> io::Result<()> {
        let listener = TcpListener::bind(self.local_addr).await?;

        loop {
            let (stream, addr) = listener.accept().await?;
            let _ = stream.set_nodelay(true);
            log::debug!("accept tcp from {:?}", addr);
            let server = self.clone();

            awak::spawn(async move {
                match timeout(ACCEPT_TLS_TIMEOUT, server.tls_acceptor.accept(stream)).await {
                    Ok(Ok(stream)) => {
                        if let Err(e) = server.dispatch(stream).await {
                            log::error!("dispatch h2 connection fail: {:?}", e);
                        }
                    }
                    Ok(Err(e)) => log::error!("accept stream err {:?}", e),
                    Err(e) => log::error!("accept stream timeout err {:?}", e),
                }
            })
            .detach();
        }
    }

    async fn dispatch(&self, stream: TlsStream<TcpStream>) -> io::Result<()> {
        let mut h2 = timeout(
            HANDSHAKE_TIMEOUT,
            h2::server::Builder::new()
                .initial_connection_window_size(DEFAULT_CONN_WINDOW)
                .initial_window_size(DEFAULT_STREAM_WINDOW)
                .max_frame_size(DEFAULT_MAX_FRAME_SIZE)
                .handshake(stream.compat()),
        )
        .await
        .map_err(io::Error::other)?
        .map_err(io::Error::other)?;

        while let Some(request) = h2.accept().await {
            let (request, respond) = request.map_err(io::Error::other)?;
            self.forward(request, respond)?;
        }
        Ok(())
    }

    fn forward(
        &self,
        request: Request<h2::RecvStream>,
        mut respond: SendResponse<Bytes>,
    ) -> io::Result<()> {
        let forwarder: Option<&dyn Forward> =
            match (request.headers().get(udp::HEADER), &self.tcp, &self.udp) {
                (None, Some(tcp), _) => Some(tcp),
                (Some(header), _, Some(udp)) if header == udp::POOLED => Some(udp),
                _ => None,
            };

        match forwarder {
            Some(forwarder) => forwarder.forward(request.into_body(), respond),
            None => {
                let _ = respond.send_response(
                    Response::builder()
                        .status(StatusCode::NOT_IMPLEMENTED)
                        .body(())
                        .unwrap(),
                    true,
                );
                Ok(())
            }
        }
    }
}

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use awak::net::{TcpListener, TcpStream};
use bytes::Bytes;
use futures_rustls::{
    rustls::{self, pki_types::ServerName},
    server::TlsStream,
    TlsAcceptor,
};
use mtunnel::connection::Connection;
use tokio_util::compat::{Compat, FuturesAsyncReadCompatExt};

const CERT: &[u8] = include_bytes!("tls/localhost-cert.pem");
const KEY: &[u8] = include_bytes!("tls/localhost-test-key.pem");

/// Local TLS + HTTP/2 test peer for testing [`Connection`] directly without spawning `mtunnel`.
pub struct Peer {
    listener: TcpListener,
    addr: SocketAddr,
    acceptor: TlsAcceptor,
    client_config: Arc<rustls::ClientConfig>,
}

impl Peer {
    pub async fn bind() -> io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (mut pem_cert, mut pem_key) = (CERT, KEY);
        let certs = rustls_pemfile::certs(&mut pem_cert).collect::<io::Result<Vec<_>>>()?;
        let key = rustls_pemfile::private_key(&mut pem_key)?
            .ok_or_else(|| io::Error::other("missing test key"))?;
        let server_config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs.clone(), key)
            .map_err(io::Error::other)?;
        let mut roots = rustls::RootCertStore::empty();
        for cert in certs {
            roots.add(cert).map_err(io::Error::other)?;
        }
        let client_config = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Self {
            listener,
            addr,
            acceptor: TlsAcceptor::from(Arc::new(server_config)),
            client_config: Arc::new(client_config),
        })
    }

    pub fn client(&self) -> Connection {
        Connection::new(
            self.client_config.clone(),
            self.addr,
            ServerName::try_from("localhost").unwrap(),
        )
    }

    pub async fn accept(
        &self,
    ) -> io::Result<h2::server::Connection<Compat<TlsStream<TcpStream>>, Bytes>> {
        let (tcp, _) = self.listener.accept().await?;
        tcp.set_nodelay(true)?;
        let tls = self.acceptor.accept(tcp).await?;
        h2::server::handshake(tls.compat())
            .await
            .map_err(io::Error::other)
    }
}

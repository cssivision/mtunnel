use std::future::{poll_fn, Future};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::Duration;

use awak::net::TcpStream;
use awak::time::{delay_for, timeout};
use bytes::Bytes;
use futures_channel::{mpsc, oneshot};
use futures_io::{AsyncRead, AsyncWrite};
use futures_rustls::{client::TlsStream, rustls, rustls::pki_types::ServerName, TlsConnector};
use futures_util::sink::SinkExt;
use futures_util::stream::Stream as _;
use h2::client::{self as h2_client, SendRequest};
use h2::{Reason, StreamId};
use http::Request;
use tokio_util::compat::*;

pub mod args;
pub mod client;
pub mod config;
pub mod server;
mod tcp;
mod udp;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const DELAY_MS: &[u64] = &[50, 75, 100, 250, 500, 750, 1000];
const DEFAULT_CONN_WINDOW: u32 = 1024 * 1024 * 16; // 16mb
const DEFAULT_STREAM_WINDOW: u32 = 1024 * 1024 * 2; // 2mb
const DEFAULT_MAX_FRAME_SIZE: u32 = 1024 * 64; // 64kb

type ClientTx = (
    Request<()>,
    oneshot::Sender<(h2_client::ResponseFuture, h2::SendStream<Bytes>)>,
);

/// Reconnecting HTTP/2 client connection handle shared across tunnel tasks.
#[derive(Clone)]
pub struct Connection(Arc<Inner>);

/// Shared state backing [`Connection`], holding dial parameters and the stream request sender.
pub struct Inner {
    tls_config: Arc<rustls::ClientConfig>,
    addr: SocketAddr,
    server_name: ServerName<'static>,
    tx: mpsc::Sender<ClientTx>,
}

impl Connection {
    pub fn new(
        tls_config: Arc<rustls::ClientConfig>,
        addr: SocketAddr,
        server_name: ServerName<'static>,
    ) -> Connection {
        let (tx, rx) = mpsc::channel(100);
        let conn = Connection(Arc::new(Inner {
            tls_config,
            addr,
            server_name,
            tx,
        }));
        awak::spawn(conn.clone().main_loop(rx)).detach();
        conn
    }

    async fn main_loop(mut self, mut rx: mpsc::Receiver<ClientTx>) {
        loop {
            let (h2, conn) = self.connect().await;
            self.recv_send_loop(h2, conn, &mut rx).await;
        }
    }

    async fn recv_send_loop(
        &mut self,
        mut h2: SendRequest<Bytes>,
        mut conn: h2_client::Connection<Compat<TlsStream<TcpStream>>, Bytes>,
        mut rx: &mut mpsc::Receiver<ClientTx>,
    ) {
        poll_fn(|cx| {
            if let Poll::Ready(v) = Pin::new(&mut conn).poll(cx) {
                log::error!("underly connection close {:?}", v);
                return Poll::Ready(());
            }

            loop {
                if let Err(e) = ready!(h2.poll_ready(cx)) {
                    log::error!("poll ready error {}", e);
                    return Poll::Ready(());
                }

                match ready!(Pin::new(&mut rx).poll_next(cx)) {
                    None => unreachable!(),
                    Some((request, req_tx)) => {
                        if req_tx.is_canceled() {
                            continue;
                        }
                        log::debug!("recv new stream request");
                        match h2.send_request(request, false) {
                            Err(e) => {
                                log::error!("send request error {:?}", e);
                                return Poll::Ready(());
                            }
                            Ok(v) => {
                                if let Err((_, mut send)) = req_tx.send(v) {
                                    send.send_reset(h2::Reason::CANCEL);
                                }
                            }
                        }
                    }
                }
            }
        })
        .await
    }

    pub async fn new_stream(&mut self) -> io::Result<Stream> {
        let (send, response) = self.request(Request::new(())).await?;
        Ok(Stream::new(send, response.into_body()))
    }

    pub(crate) async fn request(
        &self,
        request: Request<()>,
    ) -> io::Result<(h2::SendStream<Bytes>, http::Response<h2::RecvStream>)> {
        let (tx, rx) = oneshot::channel();
        self.0
            .tx
            .clone()
            .send((request, tx))
            .await
            .map_err(|e| io::Error::other(format!("new stream request err: {e}")))?;
        let (response, send_stream) = rx
            .await
            .map_err(|e| io::Error::other(format!("new stream response err: {e}")))?;

        let response = response
            .await
            .map_err(|e| io::Error::other(format!("recv stream err: {e}")))?;
        Ok((send_stream, response))
    }

    async fn connect(
        &self,
    ) -> (
        SendRequest<Bytes>,
        h2_client::Connection<Compat<TlsStream<TcpStream>>, Bytes>,
    ) {
        let mut sleeps = 0;

        loop {
            let fut = async move {
                let tls_connector = TlsConnector::from(self.0.tls_config.clone());
                let stream =
                    timeout(DEFAULT_CONNECT_TIMEOUT, TcpStream::connect(self.0.addr)).await??;
                let _ = stream.set_nodelay(true);
                let tls_stream = tls_connector
                    .connect(self.0.server_name.clone(), stream)
                    .await?;
                h2_client::Builder::new()
                    .initial_connection_window_size(DEFAULT_CONN_WINDOW)
                    .initial_window_size(DEFAULT_STREAM_WINDOW)
                    .max_frame_size(DEFAULT_MAX_FRAME_SIZE)
                    .handshake(tls_stream.compat())
                    .await
                    .map_err(io::Error::other)
            };

            match fut.await {
                Ok((s, c)) => {
                    return (s, c);
                }
                Err(e) => {
                    log::error!("reconnect err: {:?} fail: {:?}", self.0.addr, e);
                    let delay = DELAY_MS.get(sleeps as usize).unwrap_or(&1000);
                    sleeps += 1;
                    delay_for(Duration::from_millis(*delay)).await;
                }
            }
        }
    }
}

/// Bidirectional `AsyncRead` + `AsyncWrite` stream backed by an HTTP/2 stream pair.
pub struct Stream {
    pub send_stream: SendStream,
    pub recv_stream: RecvStream,
}

impl Stream {
    pub fn new(s1: h2::SendStream<Bytes>, s2: h2::RecvStream) -> Stream {
        Stream {
            send_stream: SendStream::new(s1),
            recv_stream: RecvStream::new(s2),
        }
    }

    pub(crate) fn send_reset(&mut self, reason: Reason) {
        self.send_stream.send_reset(reason);
    }

    pub fn stream_id(&self) -> StreamId {
        self.send_stream.inner.stream_id()
    }
}

/// Receive half of a [`Stream`], buffering leftover bytes from the current `DATA` frame.
pub struct RecvStream {
    inner: h2::RecvStream,
    buf: Bytes,
    read_closed: bool,
}

impl RecvStream {
    fn new(s: h2::RecvStream) -> RecvStream {
        RecvStream {
            inner: s,
            buf: Bytes::new(),
            read_closed: false,
        }
    }

    pub fn poll_data(&mut self, cx: &mut Context<'_>) -> Poll<Option<io::Result<Bytes>>> {
        self.inner
            .poll_data(cx)
            .map_err(|e| io::Error::other(format!("poll_data err: {:?}", e.to_string())))
    }

    fn release_capacity(&mut self, size: usize) -> io::Result<()> {
        self.inner
            .flow_control()
            .release_capacity(size)
            .map_err(io::Error::other)
    }
}

/// Send half of a [`Stream`], managing HTTP/2 capacity reservation and reset checks.
pub struct SendStream {
    inner: h2::SendStream<Bytes>,
}

impl SendStream {
    fn new(s: h2::SendStream<Bytes>) -> SendStream {
        SendStream { inner: s }
    }

    fn send_data(&mut self, data: Bytes, end_of_stream: bool) -> io::Result<()> {
        self.inner.send_data(data, end_of_stream).map_err(|e| {
            io::Error::other(format!(
                "poll_write err: {:?}, end_of_stream {}",
                e.to_string(),
                end_of_stream
            ))
        })
    }

    fn reserve_capacity(&mut self, capacity: usize) {
        self.inner.reserve_capacity(capacity);
    }

    fn poll_capacity(&mut self, cx: &mut Context<'_>) -> Poll<Option<io::Result<usize>>> {
        if self.inner.capacity() > 0 {
            return Poll::Ready(Some(Ok(self.inner.capacity())));
        }
        self.inner.poll_capacity(cx).map_err(io::Error::other)
    }

    fn poll_reset(&mut self, cx: &mut Context) -> Poll<io::Result<Reason>> {
        self.inner.poll_reset(cx).map_err(io::Error::other)
    }

    pub(crate) fn send_reset(&mut self, reason: Reason) {
        self.inner.send_reset(reason);
    }
}

impl AsyncRead for Stream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        loop {
            if !self.recv_stream.buf.is_empty() {
                let n = self.recv_stream.buf.len().min(buf.len());
                buf[..n].copy_from_slice(&self.recv_stream.buf.split_to(n));
                return Poll::Ready(Ok(n));
            }
            if !self.recv_stream.read_closed {
                if let Some(data) = ready!(self.recv_stream.poll_data(cx)) {
                    let data = data?;
                    self.recv_stream.release_capacity(data.len())?;
                    self.recv_stream.buf = data;
                } else {
                    self.recv_stream.read_closed = self.recv_stream.inner.is_end_stream();
                }
            }
            if self.recv_stream.read_closed && self.recv_stream.buf.is_empty() {
                return Poll::Ready(Ok(0));
            }
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.send_stream.reserve_capacity(buf.len());
        match ready!(self.send_stream.poll_capacity(cx)) {
            Some(v) => v?,
            None => return Poll::Ready(Err(io::Error::other("poll capacity unexpectedly closed"))),
        };

        if let Poll::Ready(reason) = self.send_stream.poll_reset(cx)? {
            log::debug!("stream received RST_STREAM: {:?}", reason);
            return Poll::Ready(Err(io::Error::other(format!(
                "stream reset for reason: {reason:?}",
            ))));
        }

        self.send_stream
            .send_data(Bytes::copy_from_slice(buf), false)?;
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.send_stream.reserve_capacity(0);
        self.send_stream.send_data(Bytes::default(), true)?;
        Poll::Ready(Ok(()))
    }
}

pub(crate) mod tls {
    use std::fs::File;
    use std::io::{self, BufReader};

    use futures_rustls::{
        rustls,
        rustls::pki_types::{CertificateDer, PrivateKeyDer},
    };
    use rustls_pemfile::{certs, pkcs8_private_keys, rsa_private_keys};

    use crate::config;

    pub(crate) fn client(cfg: &config::Client) -> io::Result<rustls::ClientConfig> {
        let mut root_cert_store = rustls::RootCertStore::empty();
        let mut pem = BufReader::new(File::open(&cfg.ca_certificate)?);
        for cert in rustls_pemfile::certs(&mut pem) {
            root_cert_store.add(cert?).unwrap();
        }
        let config = rustls::ClientConfig::builder()
            .with_root_certificates(root_cert_store)
            .with_no_client_auth();
        Ok(config)
    }

    pub(crate) fn server(cfg: &config::Server) -> io::Result<rustls::ServerConfig> {
        let key = load_keys(cfg.server_key.clone())?;
        let certs = load_certs(cfg.server_cert.clone())?;
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
        Ok(config)
    }

    fn load_certs(path: String) -> io::Result<Vec<CertificateDer<'static>>> {
        certs(&mut BufReader::new(File::open(path)?)).collect()
    }

    fn load_keys(path: String) -> io::Result<PrivateKeyDer<'static>> {
        if let Some(key) = pkcs8_private_keys(&mut BufReader::new(File::open(&path)?)).next() {
            return key.map(Into::into);
        }
        if let Some(key) = rsa_private_keys(&mut BufReader::new(File::open(path)?)).next() {
            return key.map(Into::into);
        }
        Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid key"))
    }
}

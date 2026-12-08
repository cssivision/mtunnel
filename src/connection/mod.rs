use std::future::{poll_fn, Future};
use std::io;
use std::net::SocketAddr;
use std::pin::{pin, Pin};
use std::sync::Arc;
use std::task::{ready, Poll};
use std::time::Duration;

use awak::net::TcpStream;
use awak::time::{delay_for, timeout};
use bytes::Bytes;
use futures_channel::{mpsc, oneshot};
use futures_rustls::{client::TlsStream, rustls, rustls::pki_types::ServerName, TlsConnector};
use futures_util::future::{select, Either};
use futures_util::sink::SinkExt;
use futures_util::stream::Stream;
use h2::client::{self as h2_client, SendRequest};
use http::Request;
use tokio_util::compat::*;

pub mod client;
pub mod server;
pub(crate) mod stream;
mod tls;

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const DELAY_MS: &[u64] = &[50, 75, 100, 250, 500, 750, 1000];
const DEFAULT_CONN_WINDOW: u32 = 1024 * 1024 * 16; // 16mb
const DEFAULT_STREAM_WINDOW: u32 = 1024 * 1024 * 2; // 2mb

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

    pub async fn new_stream(&mut self) -> io::Result<crate::Stream> {
        let (send, response) = self.request(Request::new(())).await?;
        Ok(crate::Stream::new(send, response.into_body()))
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

pub(crate) async fn until_either<A, B, T>(a: A, b: B) -> T
where
    A: Future<Output = T>,
    B: Future<Output = T>,
{
    match select(pin!(a), pin!(b)).await {
        Either::Left((result, _)) | Either::Right((result, _)) => result,
    }
}

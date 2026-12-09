use std::io;
use std::net::SocketAddr;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

use awak::{net::TcpStream, time::timeout};
use bytes::Bytes;
use h2::server::SendResponse;
use http::Response;

use crate::{config, server::Forward, Stream};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Shared server-side TCP forwarder selecting upstream targets round-robin across streams.
#[derive(Clone)]
pub(crate) struct Forwarder(Arc<Upstream>);

struct Upstream {
    targets: Vec<SocketAddr>,
    next: AtomicUsize,
}

impl Forwarder {
    pub(crate) fn from_config(cfg: &config::Server) -> io::Result<Self> {
        Ok(Self(Arc::new(Upstream {
            targets: cfg.targets()?,
            next: AtomicUsize::new(0),
        })))
    }
}

impl Forward for Forwarder {
    fn forward(&self, recv: h2::RecvStream, mut respond: SendResponse<Bytes>) -> io::Result<()> {
        let idx = self.0.next.fetch_add(1, Ordering::Relaxed) % self.0.targets.len();
        let addr = self.0.targets[idx];

        log::debug!("accept h2 stream");
        let send_stream = respond
            .send_response(Response::new(()), false)
            .map_err(io::Error::other)?;

        log::debug!("proxy {:?} to {}", respond.stream_id(), addr);
        awak::spawn(async move {
            match timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
                Ok(stream) => {
                    match stream {
                        Ok(stream) => {
                            let _ = stream.set_nodelay(true);
                            super::relay(stream, Stream::new(send_stream, recv)).await;
                        }
                        Err(e) => {
                            log::error!("connect to {} err {:?}", addr, e);
                        }
                    };
                }
                Err(e) => {
                    respond.send_reset(h2::Reason::CANCEL);
                    log::error!("connect to {} err {:?}", addr, e);
                }
            }
        })
        .detach();

        Ok(())
    }
}

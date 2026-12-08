use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use awak::{net::TcpStream, time::timeout};
use bytes::Bytes;
use h2::server::SendResponse;
use http::{Request, Response, StatusCode};

use crate::Stream;

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Upstream selection is shared by the TCP streams of one HTTP/2 connection.
pub(crate) struct Backend {
    addrs: Vec<SocketAddr>,
    buffer_size: usize,
    next: usize,
}

impl Backend {
    pub(crate) fn new(addrs: Vec<SocketAddr>, buffer_size: usize) -> Self {
        Self {
            addrs,
            buffer_size,
            next: 0,
        }
    }

    pub(crate) fn accept(
        &mut self,
        request: Request<h2::RecvStream>,
        mut respond: SendResponse<Bytes>,
    ) -> io::Result<()> {
        if self.addrs.is_empty() {
            let _ = respond.send_response(
                Response::builder()
                    .status(StatusCode::SERVICE_UNAVAILABLE)
                    .body(())
                    .unwrap(),
                true,
            );
            return Ok(());
        }

        self.next = self.next.wrapping_add(1);
        let addr = self.addrs[self.next % self.addrs.len()];
        let buffer_size = self.buffer_size;

        log::debug!("accept h2 stream");
        let recv_stream = request.into_body();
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
                            super::proxy(
                                stream,
                                Stream::new(send_stream, recv_stream),
                                buffer_size,
                            )
                            .await;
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

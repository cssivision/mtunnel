use std::time::Duration;

use awak::net::TcpStream;
use awak::util::{copy_bidirectional_with_sizes, IdleTimeout};

use crate::Stream;

mod client;
mod server;

pub(crate) use client::Client;
pub(crate) use server::Forwarder;

const DEFAULT_CHECK_INTERVAL: Duration = Duration::from_secs(3);
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Per-direction TCP copy buffer size: 16 KiB, matching one default HTTP/2 DATA frame.
/// Larger buffers only cost memory (four buffers per proxied connection across both hosts).
const COPY_BUFFER_SIZE: usize = 16 * 1024;

pub async fn relay(mut socket: TcpStream, mut stream: Stream) {
    match IdleTimeout::new(
        copy_bidirectional_with_sizes(&mut socket, &mut stream, COPY_BUFFER_SIZE),
        DEFAULT_IDLE_TIMEOUT,
        DEFAULT_CHECK_INTERVAL,
    )
    .await
    {
        Ok(v) => match v {
            Ok((n1, n2)) => {
                log::debug!("proxy local => remote: {}, remote => local: {}", n1, n2);
            }
            Err(e) => {
                log::error!("copy_bidirectional err: {:?}", e);
                stream.send_reset(h2::Reason::CANCEL);
            }
        },
        Err(_) => {
            log::error!("copy_bidirectional idle timeout");
        }
    }
}

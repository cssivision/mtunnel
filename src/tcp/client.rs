use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use awak::net::TcpListener;
use awak::time::timeout;

use crate::{config, Connection};

pub(crate) struct Client {
    local_addr: SocketAddr,
}

impl Client {
    pub(crate) fn from_config(config: &config::Client) -> Self {
        Self {
            local_addr: config.local_addr,
        }
    }

    pub(crate) async fn listen(self, h2: Connection) -> io::Result<()> {
        let listener = TcpListener::bind(self.local_addr).await?;
        loop {
            let (socket, addr) = listener.accept().await?;
            let _ = socket.set_nodelay(true);
            log::debug!("accept tcp from {:?}", addr);

            let mut h2 = h2.clone();
            awak::spawn(async move {
                log::debug!("new h2 stream");
                match timeout(Duration::from_secs(3), h2.new_stream()).await {
                    Ok(Ok(stream)) => {
                        log::debug!("proxy to {:?}", stream.stream_id());
                        super::relay(socket, stream).await;
                    }
                    Ok(Err(e)) => log::error!("proxy error {:?}", e),
                    Err(e) => log::error!("proxy error {:?}", e),
                }
            })
            .detach();
        }
    }
}

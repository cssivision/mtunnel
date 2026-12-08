use std::io;
use std::time::Duration;

use awak::net::{TcpListener, TcpStream};
use awak::time::timeout;

use crate::connection::Connection;

pub(crate) async fn run(
    listener: TcpListener,
    h2: Connection,
    buffer_size: usize,
) -> io::Result<()> {
    loop {
        let (stream, addr) = listener.accept().await?;
        log::debug!("accept tcp from {:?}", addr);
        let h2 = h2.clone();
        awak::spawn(async move {
            if let Err(e) = proxy(stream, h2, buffer_size).await {
                log::error!("proxy error {:?}", e);
            }
        })
        .detach();
    }
}

async fn proxy(socket: TcpStream, mut h2: Connection, buffer_size: usize) -> io::Result<()> {
    let _ = socket.set_nodelay(true);
    log::debug!("new h2 stream");
    let stream = timeout(Duration::from_secs(3), h2.new_stream()).await??;
    log::debug!("proxy to {:?}", stream.stream_id());
    super::proxy(socket, stream, buffer_size).await;
    Ok(())
}

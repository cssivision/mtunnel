use std::future::pending;
use std::io;

use mtunnel::args::parse_args;
use mtunnel::{client::Client, server::Server};

fn main() -> io::Result<()> {
    env_logger::init();

    awak::block_on(async {
        let cfg = parse_args("mtunnel").expect("invalid config");
        log::info!("config: \n{}", toml::ser::to_string_pretty(&cfg).unwrap());

        if let Some(cfg) = cfg.client {
            let client = Client::new(&cfg)?;
            awak::spawn(async move {
                if let Err(err) = client.listen().await {
                    log::error!("client fail: {:?}", err);
                }
            })
            .detach();
        }

        if let Some(cfg) = cfg.server {
            let server = Server::new(&cfg)?;
            awak::spawn(async move {
                if let Err(err) = server.serve().await {
                    log::error!("server fail: {:?}", err);
                }
            })
            .detach();
        }
        let () = pending().await;
        Ok(())
    })
}

pub mod args;
pub mod config;
pub mod connection;
mod tcp;
mod udp;

pub use connection::{client, server, stream::Stream};
pub use tcp::{copy_buffer_size, proxy, DEFAULT_COPY_BUFFER_SIZE};

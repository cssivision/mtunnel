# mtunnel 
[![Build](https://github.com/cssivision/mtunnel/workflows/build/badge.svg)](
https://github.com/cssivision/mtunnel/actions)
[![crate](https://img.shields.io/crates/v/mtunnel.svg)](https://crates.io/crates/mtunnel)
[![License](http://img.shields.io/badge/license-mit-blue.svg)](https://github.com/cssivision/mtunnel/blob/master/LICENSE)

A fixed-target TCP and optional UDP proxy over HTTP/2 + TLS.

## UDP forwarding

Set `udp_local_addr` on the client and `udp_remote_addr` on the server in
addition to the existing settings. Both are opt-in. The UDP listener can use the
same numeric port as TCP. An upstream list is comma-separated; a session stays
on its chosen upstream socket until it expires.

- `udp_streams` defaults to 4, with a supported range of `1..=64`. UDP sessions
  share that many streams on a separate HTTP/2 connection from TCP. Each session
  still has its own upstream UDP socket. If an existing UDP config specifies
  `udp_streams = 0`, remove the setting or use a positive value.
- `udp_idle_secs` defaults to 60 on each side. `udp_max_sessions` defaults to
  1024 on each side; the server limit is shared across tunnel connections.
- UDP preserves datagram boundaries (0–65,507 bytes). For admitted sessions,
  the proxy waits on full queues and temporarily unwritable sockets instead
  of dropping datagrams it has read. This can delay other sessions and fill
  kernel receive buffers, where packets can still be lost before the proxy
  reads them. Session admission limits still apply, and reconnects do not
  replay datagrams. TCP retransmission can delay all streams on the same
  connection.

Both ends need a mtunnel build that supports pooled UDP. This is a private
mtunnel protocol; it is not SOCKS5 UDP or CONNECT-UDP. Existing TCP-only TOML
configurations require no changes. See [config.toml](config.toml) for examples.

See [tests/README.md](tests/README.md) for tests and benchmarks.

# Licenses

All source code is licensed under the [MIT License](https://github.com/cssivision/mtunnel/blob/master/LICENSE).

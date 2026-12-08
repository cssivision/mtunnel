# Tests and benchmarks

[`tcp/`](tcp/) and [`udp/`](udp/) each contain a `main.rs` for loopback
integration tests and a `bench.rs` for performance tests. UDP's internal unit
tests are in [`udp/unit.rs`](udp/unit.rs), and shared test helpers live in
[`support/`](support/). All tests and benchmarks use the Cargo-built
mtunnel and locally started peers on loopback. They do not need external
services, OpenSSL, or the system trust store. The embedded `localhost` TLS
fixture is test-only and valid for exactly 100 years (2025-01-01 to 2125-01-01
UTC).

Run these commands from the repository root.
Both benchmarks print a terminal table with the median across runs for each
case. A `-` means the metric is unavailable or not measured for that case.

## Functional tests

```sh
cargo test
cargo test --test tcp
cargo test --test udp
```

The TCP-only loopback test checks bidirectional forwarding and isolation
between simultaneous connections.

## UDP benchmark

```sh
cargo bench --bench udp
```

Each run compares the application's four-stream pool with native UDP on the
same loopback workloads. The table puts their rows next to each other for each
workload. Use `-- --pool N` to change the pool size; native UDP is still included.
Results include actual send and echo rates, loss, and RTT percentiles; on
Linux they also include mtunnel CPU, RSS, and open descriptors. Run
`cargo bench --bench udp -- --help` for all options.

## TCP benchmark

```sh
cargo bench --bench tcp
```

This measures upload and download throughput, round-trip latency, and time to
first reply on a new connection, with UDP disabled. Run
`cargo bench --bench tcp -- --help` for all options.

To isolate HTTP/2 stream opening from TCP proxying and TLS handshakes:

```sh
cargo bench --bench tcp -- --open-streams --runs 9 --connections 12000 --parallel 32 --workers 4
```

This opens streams on a single warmed TLS connection to a local HTTP/2 peer.
It reports completed opens per second and p50/p99 time to response headers,
with one caller and with `--parallel` concurrent callers.

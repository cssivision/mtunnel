mod common;
#[path = "../support/mod.rs"]
mod support;

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Barrier, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use common::{
    arguments, binary, invalid, json, medians, percentiles, process_metrics, value, Metrics,
};
use getopts::Options;
use support::{Certificates, Tunnel, LOOPBACK};

const MIB: usize = 1024 * 1024;
static BLOCK: [u8; MIB] = [0; MIB];
const PING: [u8; 64] = [b'p'; 64];
const TIMEOUT: Duration = Duration::from_secs(15);

fn configure(socket: &TcpStream) -> io::Result<()> {
    socket.set_nodelay(true)?;
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.set_write_timeout(Some(TIMEOUT))
}

fn client(addr: SocketAddr) -> io::Result<TcpStream> {
    let socket = TcpStream::connect_timeout(&addr, TIMEOUT)?;
    configure(&socket)?;
    Ok(socket)
}

fn check_reply<const N: usize>(socket: &mut TcpStream, expected: &[u8; N]) -> io::Result<()> {
    let mut actual = [0; N];
    socket.read_exact(&mut actual)?;
    if &actual != expected {
        return Err(io::Error::other(format!(
            "unexpected TCP reply: {actual:?}"
        )));
    }
    Ok(())
}

fn send_body(socket: &mut TcpStream, size: usize) -> io::Result<()> {
    for _ in 0..size / BLOCK.len() {
        socket.write_all(&BLOCK)?;
    }
    socket.write_all(&BLOCK[..size % BLOCK.len()])
}

fn read_body(socket: &mut TcpStream, mut size: usize) -> io::Result<()> {
    let mut buf = vec![0; size.min(BLOCK.len())];
    while size > 0 {
        let chunk = size.min(buf.len());
        socket.read_exact(&mut buf[..chunk])?;
        size -= chunk;
    }
    Ok(())
}

fn session(mut socket: TcpStream) -> io::Result<()> {
    configure(&socket)?;
    let mut mode = [0; 1];
    socket.read_exact(&mut mode)?;
    if mode == *b"E" {
        let mut buf = [0; 65_536];
        loop {
            let n = socket.read(&mut buf)?;
            if n == 0 {
                return Ok(());
            }
            socket.write_all(&buf[..n])?;
        }
    }
    let mut bytes = [0; 8];
    socket.read_exact(&mut bytes)?;
    let size = usize::try_from(u64::from_be_bytes(bytes)).map_err(invalid)?;
    socket.write_all(b"R")?;
    match mode[0] {
        b'U' => read_body(&mut socket, size)?,
        b'D' => {
            check_reply(&mut socket, b"G")?;
            send_body(&mut socket, size)?;
        }
        _ => return Err(invalid("unexpected TCP test mode")),
    }
    socket.write_all(b"K")
}

struct Upstream {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    accept: Option<JoinHandle<()>>,
}

impl Upstream {
    fn start(workers: usize) -> io::Result<Self> {
        let listener = TcpListener::bind(LOOPBACK)?;
        let addr = listener.local_addr()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let accept = thread::spawn(move || {
            let (tx, rx) = mpsc::sync_channel(workers);
            let rx = Mutex::new(rx);
            thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| loop {
                        let next = rx.lock().unwrap().recv();
                        let Ok(socket) = next else { break };
                        if let Err(e) = session(socket) {
                            eprintln!("TCP upstream: {e}");
                        }
                    });
                }
                for result in listener.incoming() {
                    if stopped.load(Ordering::Relaxed) {
                        break;
                    }
                    match result {
                        Ok(socket) => {
                            if tx.send(socket).is_err() {
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                        Err(e) => {
                            eprintln!("TCP upstream accept: {e}");
                            break;
                        }
                    }
                }
                drop(tx);
            });
        });
        Ok(Self {
            addr,
            stop,
            accept: Some(accept),
        })
    }
}

impl Drop for Upstream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect_timeout(&self.addr, TIMEOUT);
        let _ = self.accept.take().unwrap().join();
    }
}

fn warm_echo(addr: SocketAddr) -> io::Result<TcpStream> {
    let mut socket = client(addr)?;
    let mut setup = [b'E'; 65];
    setup[1..].copy_from_slice(&PING);
    socket.write_all(&setup)?;
    check_reply(&mut socket, &PING)?;
    Ok(socket)
}

fn wait_ready(addr: SocketAddr) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match warm_echo(addr) {
            Ok(_) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e),
        }
    }
}

fn transfer(addr: SocketAddr, count: usize, total: usize, upload: bool) -> io::Result<f64> {
    let size = total / count;
    let mut sockets = Vec::with_capacity(count);
    let mut header = [if upload { b'U' } else { b'D' }; 9];
    header[1..].copy_from_slice(&(size as u64).to_be_bytes());
    for _ in 0..count {
        let mut socket = client(addr)?;
        socket.write_all(&header)?;
        check_reply(&mut socket, b"R")?;
        sockets.push(socket);
    }
    let gate = Barrier::new(count);
    thread::scope(|scope| -> io::Result<f64> {
        let handles: Vec<_> = sockets
            .into_iter()
            .map(|mut socket| {
                let gate = &gate;
                scope.spawn(move || -> io::Result<_> {
                    gate.wait();
                    let start = Instant::now();
                    if upload {
                        send_body(&mut socket, size)?;
                    } else {
                        socket.write_all(b"G")?;
                        read_body(&mut socket, size)?;
                    }
                    check_reply(&mut socket, b"K")?;
                    Ok((start, Instant::now()))
                })
            })
            .collect();
        let mut first = None::<Instant>;
        let mut last = None::<Instant>;
        for handle in handles {
            let (start, end) = handle
                .join()
                .map_err(|_| io::Error::other("TCP transfer thread panicked"))??;
            first = Some(first.map_or(start, |p| p.min(start)));
            last = Some(last.map_or(end, |p| p.max(end)));
        }
        Ok((size * count) as f64
            / MIB as f64
            / last.unwrap().duration_since(first.unwrap()).as_secs_f64())
    })
}

fn latency(addr: SocketAddr, requests: usize, connect: bool) -> io::Result<Metrics> {
    let mut samples = Vec::with_capacity(requests);
    if connect {
        for _ in 0..requests {
            let start = Instant::now();
            let _socket = warm_echo(addr)?;
            samples.push(start.elapsed());
        }
    } else {
        let mut socket = warm_echo(addr)?;
        for _ in 0..requests {
            let start = Instant::now();
            socket.write_all(&PING)?;
            check_reply(&mut socket, &PING)?;
            samples.push(start.elapsed());
        }
    }
    percentiles(&mut samples)
}

fn object(metrics: &Metrics) -> String {
    let fields = json(metrics);
    format!("{{{}}}", fields.trim_start_matches(','))
}

fn main() -> io::Result<()> {
    let mut options = Options::new();
    options.optopt(
        "",
        "baseline",
        "path to the baseline mtunnel build (required)",
        "PATH",
    );
    options.optopt("", "binary", "override current mtunnel binary", "PATH");
    options.optopt("", "runs", "number of repetitions (default: 5)", "N");
    options.optopt("", "mib", "aggregate MiB per bulk case (default: 256)", "N");
    options.optopt(
        "",
        "parallel",
        "number of streams in parallel case (default: 8)",
        "N",
    );
    options.optopt("", "requests", "warm round trips (default: 1500)", "N");
    options.optopt("", "connections", "new connections (default: 250)", "N");
    options.optopt(
        "",
        "workers",
        "AWAK_WORKERS override for both processes",
        "N",
    );
    options.optopt(
        "",
        "max-regression-pct",
        "fail if any throughput or RTT median worsens more",
        "PERCENT",
    );
    let Some(args) = arguments(options, "TCP-only benchmark")? else {
        return Ok(());
    };
    let baseline = binary(Some(
        args.opt_str("baseline")
            .ok_or_else(|| invalid("--baseline is required"))?,
    ))?;
    let current = binary(args.opt_str("binary"))?;
    let runs = value(&args, "runs")?.unwrap_or(5_usize);
    let total = value(&args, "mib")?
        .unwrap_or(256_usize)
        .checked_mul(MIB)
        .ok_or_else(|| invalid("--mib is too large"))?;
    let parallel = value(&args, "parallel")?.unwrap_or(8);
    let requests = value(&args, "requests")?.unwrap_or(1500);
    let connections = value(&args, "connections")?.unwrap_or(250);
    let workers = value(&args, "workers")?;
    let threshold = value::<f64>(&args, "max-regression-pct")?;
    if runs == 0
        || total == 0
        || !(2..=32).contains(&parallel)
        || requests == 0
        || connections == 0
        || workers == Some(0)
        || threshold.is_some_and(|pct| !pct.is_finite() || pct < 0.0)
    {
        return Err(invalid("invalid TCP benchmark parameters"));
    }

    let certs = Certificates::new()?;
    let upstream = Upstream::start(parallel + 2)?;
    let mut samples = BTreeMap::<String, [Vec<Metrics>; 2]>::new();
    let modes = [("baseline", baseline), ("current", current)];
    for run in 0..runs {
        for offset in 0..2 {
            let mode = (run + offset) % 2;
            let (label, binary) = &modes[mode];
            let tunnel = Tunnel::start(binary, &certs, upstream.addr, None, workers)?;
            wait_ready(tunnel.addr)?;
            let mut report = |case: String, result| {
                println!(
                    "{{\"run\":{},\"mode\":{label:?},\"case\":{case:?}{}}}",
                    run + 1,
                    json(&result)
                );
                samples.entry(case).or_default()[mode].push(result);
            };
            for count in [1, parallel] {
                for upload in [true, false] {
                    let before = process_metrics(tunnel.pid());
                    let speed = transfer(tunnel.addr, count, total, upload)?;
                    let mut result = Metrics::from([("mib_s", speed)]);
                    if let (Some(before), Some(after)) = (before, process_metrics(tunnel.pid())) {
                        result.insert("cpu_ms", after.cpu_ms - before.cpu_ms);
                    }
                    let direction = if upload { "upload" } else { "download" };
                    report(format!("{count} streams {direction}"), result);
                }
            }
            report("64-byte RTT".into(), latency(tunnel.addr, requests, false)?);
            report(
                "new TCP connection + first reply".into(),
                latency(tunnel.addr, connections, true)?,
            );
        }
    }
    let mut failures = Vec::new();
    for (case, [old_runs, new_runs]) in samples {
        let old = medians(&old_runs);
        let new = medians(&new_runs);
        let delta: Metrics = new
            .iter()
            .filter_map(|(&key, value)| {
                let base = *old.get(key)?;
                (base > 0.0).then(|| (key, (value / base - 1.0) * 100.0))
            })
            .collect();
        println!(
            "{{\"summary\":\"median\",\"case\":{case:?},\"baseline\":{},\"current\":{},\"delta_pct\":{}}}",
            object(&old), object(&new), object(&delta),
        );
        if let Some(threshold) = threshold {
            for (key, delta) in delta {
                if key != "cpu_ms"
                    && (if key.ends_with("_us") { delta } else { -delta }) > threshold
                {
                    failures.push(format!("{case} {key}: {delta:+.2}%"));
                }
            }
        }
    }
    if !failures.is_empty() {
        return Err(io::Error::other(format!(
            "TCP regression threshold exceeded: {}",
            failures.join("; ")
        )));
    }
    Ok(())
}

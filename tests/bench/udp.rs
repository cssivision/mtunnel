mod common;
#[path = "../support/mod.rs"]
mod support;
#[path = "../support/udp.rs"]
mod udp;

use std::collections::BTreeMap;
use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use common::{
    arguments, binary, invalid, json, list, medians, percentiles, process_metrics, value, Metrics,
};
use getopts::Options;
use support::{Certificates, Tunnel, UdpConfig};

#[derive(Clone, Copy)]
struct Mode {
    streams: usize,
    workers: Option<usize>,
}

impl FromStr for Mode {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        let (streams, workers) = s.split_once(':').ok_or(())?;
        let streams = streams.parse().map_err(|_| ())?;
        let workers = workers.parse().map_err(|_| ())?;
        if !(1..=64).contains(&streams) || workers == 0 {
            return Err(());
        }
        Ok(Self {
            streams,
            workers: Some(workers),
        })
    }
}

impl Mode {
    fn label(self) -> String {
        match (self.streams, self.workers) {
            (0, _) => "dedicated".into(),
            (streams, None) => format!("pool-{streams}"),
            (streams, Some(workers)) => format!("pool-{streams}/workers-{workers}"),
        }
    }
}

struct Settings {
    runs: usize,
    seconds: Duration,
    rates: Vec<usize>,
    peers: Vec<usize>,
    churn: usize,
    size: usize,
    burst: Option<usize>,
}

struct Traffic<'a> {
    sockets: &'a [UdpSocket],
    fds: Vec<libc::pollfd>,
    tag: [u8; 8],
    payload: Vec<u8>,
    buf: Vec<u8>,
    sent: Vec<Option<Instant>>,
    rtts: Vec<Duration>,
}

impl<'a> Traffic<'a> {
    fn new(sockets: &'a [UdpSocket], size: usize) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for socket in sockets {
            socket.set_nonblocking(true)?;
        }
        let tag = NEXT.fetch_add(1, Ordering::Relaxed).to_be_bytes();
        let mut payload = vec![0; size];
        payload[..8].copy_from_slice(&tag);
        Ok(Self {
            sockets,
            fds: sockets
                .iter()
                .map(|socket| libc::pollfd {
                    fd: socket.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                })
                .collect(),
            tag,
            payload,
            buf: vec![0; udp::BUFFER],
            sent: Vec::new(),
            rtts: Vec::new(),
        })
    }

    fn send(&mut self) -> io::Result<()> {
        let seq = self.sent.len();
        self.payload[8..16].copy_from_slice(&(seq as u64).to_be_bytes());
        let start = Instant::now();
        self.sockets[seq % self.sockets.len()].send(&self.payload)?;
        self.sent.push(Some(start));
        Ok(())
    }

    fn drain(&mut self, wait: Duration, deadline: Instant) -> io::Result<()> {
        let timeout = wait.as_nanos().div_ceil(1_000_000).min(i32::MAX as u128) as i32;
        // SAFETY: fds points to initialized pollfd entries for live sockets.
        let ready = unsafe {
            libc::poll(
                self.fds.as_mut_ptr(),
                self.fds.len() as libc::nfds_t,
                timeout,
            )
        };
        if ready < 0 {
            let err = io::Error::last_os_error();
            return if err.kind() == io::ErrorKind::Interrupted {
                Ok(())
            } else {
                Err(err)
            };
        }
        if ready == 0 {
            return Ok(());
        }
        for (i, (fd, socket)) in self.fds.iter().zip(self.sockets).enumerate() {
            if fd.revents == 0 {
                continue;
            }
            for _ in 0..64 {
                match socket.recv(&mut self.buf) {
                    Ok(n) if n == self.payload.len() && self.buf[..8] == self.tag => {
                        let seq = u64::from_be_bytes(self.buf[8..16].try_into().unwrap());
                        if let Ok(seq) = usize::try_from(seq) {
                            if seq % self.sockets.len() == i {
                                if let Some(start) = self.sent.get_mut(seq).and_then(Option::take) {
                                    self.rtts.push(start.elapsed());
                                }
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(e),
                }
            }
            if Instant::now() >= deadline {
                break;
            }
        }
        Ok(())
    }
}

fn workload(
    sockets: &[UdpSocket],
    settings: &Settings,
    rate: usize,
    churn: bool,
) -> io::Result<Metrics> {
    let mut traffic = Traffic::new(sockets, if churn { 64 } else { settings.size })?;
    let packets = if churn {
        sockets.len()
    } else {
        (settings.seconds.as_secs_f64() * rate as f64).ceil() as usize
    };
    let burst = settings.burst.unwrap_or_else(|| (rate / 1000).max(1));
    let interval = Duration::try_from_secs_f64(burst as f64 / rate as f64).map_err(invalid)?;
    let start = Instant::now();
    let end = start
        .checked_add(settings.seconds)
        .ok_or_else(|| invalid("duration out of range"))?;
    let mut tick = start;
    while traffic.sent.len() < packets {
        let now = Instant::now();
        if !churn && now >= end {
            break;
        }
        if now < tick {
            let deadline = if churn { tick } else { tick.min(end) };
            traffic.drain(deadline.saturating_duration_since(now), deadline)?;
            continue;
        }
        for _ in 0..burst.min(packets - traffic.sent.len()) {
            traffic.send()?;
        }
        tick = tick
            .checked_add(interval)
            .ok_or_else(|| invalid("burst interval out of range"))?
            .max(now);
        traffic.drain(Duration::ZERO, tick)?;
    }
    let elapsed = start.elapsed().as_secs_f64();
    let deadline = Instant::now() + Duration::from_millis(300);
    while traffic.rtts.len() < traffic.sent.len() && Instant::now() < deadline {
        traffic.drain(deadline.saturating_duration_since(Instant::now()), deadline)?;
    }
    let sent = traffic.sent.len() as f64;
    let echoed = traffic.rtts.len() as f64;
    let mut result = percentiles(&mut traffic.rtts)?;
    result.extend([
        ("sent", sent),
        ("echoed", echoed),
        ("sent_pps", sent / elapsed),
        ("echo_pps", echoed / elapsed),
        ("loss_pct", (sent - echoed) * 100.0 / sent),
    ]);
    Ok(result)
}

fn exercise(
    addr: SocketAddr,
    pid: Option<u32>,
    settings: &Settings,
    mut report: impl FnMut(String, Metrics),
) -> io::Result<()> {
    for count in std::iter::once(1).chain(settings.peers.iter().copied()) {
        let mut sockets = Vec::with_capacity(count);
        for _ in 0..count {
            let socket = udp::client(addr)?;
            udp::handshake(&socket)?;
            sockets.push(socket);
        }
        for &rate in &settings.rates {
            let before = pid.and_then(process_metrics);
            let mut result = workload(&sockets, settings, rate, false)?;
            if let (Some(before), Some(after)) = (before, pid.and_then(process_metrics)) {
                result.extend([
                    ("cpu_ms", after.cpu_ms - before.cpu_ms),
                    ("rss_mib", after.rss_mib),
                    ("fds", after.fds as f64),
                ]);
            }
            report(format!("{count} peers @ {rate} pps"), result);
        }
    }
    if settings.churn > 0 {
        let sockets: Vec<_> = (0..settings.churn)
            .map(|_| udp::client(addr))
            .collect::<io::Result<_>>()?;
        report(
            format!("{} new peers", settings.churn),
            workload(&sockets, settings, 4000, true)?,
        );
    }
    Ok(())
}

fn main() -> io::Result<()> {
    let mut options = Options::new();
    options.optopt("", "binary", "override current mtunnel binary", "PATH");
    options.optopt("", "baseline", "include another mtunnel binary", "PATH");
    options.optopt("", "pool", "number of streams (default: 4)", "N");
    options.optmulti(
        "",
        "pool-workers",
        "replace default modes with these configurations",
        "STREAMS:WORKERS,...",
    );
    options.optopt(
        "",
        "seconds",
        "duration per steady-state case (default: 2)",
        "N",
    );
    options.optopt("", "runs", "number of repetitions (default: 3)", "N");
    options.optmulti(
        "",
        "rates",
        "target packets/s (default: 20000,60000)",
        "N,...",
    );
    options.optmulti(
        "",
        "peers",
        "peer counts in addition to one peer (default: 128)",
        "N,...",
    );
    options.optopt(
        "",
        "churn",
        "new-peer count (default: 512; 0 disables)",
        "N",
    );
    options.optopt(
        "",
        "payload-size",
        "bytes per datagram (default: 1200)",
        "N",
    );
    options.optopt(
        "",
        "burst-packets",
        "datagrams per burst (default: rate / 1000)",
        "N",
    );
    options.optflag("", "direct", "include native UDP");
    let Some(args) = arguments(options, "UDP loopback benchmark")? else {
        return Ok(());
    };
    let current = binary(args.opt_str("binary"))?;
    let baseline = args
        .opt_str("baseline")
        .map(|path| binary(Some(path)))
        .transpose()?;
    let pool = value(&args, "pool")?.unwrap_or(4);
    let mut modes: Vec<Mode> = list(&args, "pool-workers")?;
    if modes.is_empty() {
        modes.extend([
            Mode {
                streams: 0,
                workers: None,
            },
            Mode {
                streams: pool,
                workers: None,
            },
        ]);
    }
    let mut settings = Settings {
        runs: value(&args, "runs")?.unwrap_or(3),
        seconds: Duration::try_from_secs_f64(value(&args, "seconds")?.unwrap_or(2.0))
            .map_err(invalid)?,
        rates: list(&args, "rates")?,
        peers: list(&args, "peers")?,
        churn: value(&args, "churn")?.unwrap_or(512),
        size: value(&args, "payload-size")?.unwrap_or(1200),
        burst: value(&args, "burst-packets")?,
    };
    if settings.rates.is_empty() {
        settings.rates.extend([20_000, 60_000]);
    }
    if settings.peers.is_empty() {
        settings.peers.push(128);
    }
    if !(1..=64).contains(&pool)
        || settings.runs == 0
        || settings.seconds.is_zero()
        || settings.rates.contains(&0)
        || settings.peers.iter().any(|&count| count <= 1)
        || !(16..=65_507).contains(&settings.size)
        || settings.burst == Some(0)
    {
        return Err(invalid("invalid UDP benchmark parameters"));
    }
    let limit = settings.peers.iter().try_fold(
        settings
            .churn
            .checked_add(8)
            .ok_or_else(|| invalid("too many peers"))?,
        |sum, &peers| {
            sum.checked_add(peers)
                .ok_or_else(|| invalid("too many peers"))
        },
    )?;

    let mut variants: Vec<(String, Option<(&PathBuf, Mode)>)> = Vec::new();
    for mode in modes {
        let label = mode.label();
        if let Some(baseline) = &baseline {
            variants.push((format!("baseline/{label}"), Some((baseline, mode))));
            variants.push((format!("current/{label}"), Some((&current, mode))));
        } else {
            variants.push((label, Some((&current, mode))));
        }
    }
    if args.opt_present("direct") {
        variants.push(("direct".into(), None));
    }
    let certs = Certificates::new()?;
    let echo = udp::Echo::start(false)?;
    let mut samples: BTreeMap<(String, String), Vec<Metrics>> = BTreeMap::new();
    for run in 0..settings.runs {
        for index in 0..variants.len() {
            let order = if run % 2 == 0 {
                index
            } else {
                variants.len() - 1 - index
            };
            let (label, variant) = &variants[(order + run / 2) % variants.len()];
            let tunnel = variant
                .map(|(binary, mode)| {
                    Tunnel::start(
                        binary,
                        &certs,
                        "127.0.0.1:1".parse().unwrap(),
                        Some(UdpConfig {
                            target: echo.addr,
                            streams: mode.streams,
                            idle: 60,
                            limit,
                            enabled_on_server: true,
                        }),
                        mode.workers,
                    )
                })
                .transpose()?;
            let addr = tunnel.as_ref().map_or(echo.addr, |t| t.addr);
            exercise(
                addr,
                tunnel.as_ref().map(Tunnel::pid),
                &settings,
                |case, result| {
                    println!(
                        "{{\"run\":{},\"mode\":{label:?},\"case\":{case:?}{}}}",
                        run + 1,
                        json(&result)
                    );
                    samples
                        .entry((label.clone(), case))
                        .or_default()
                        .push(result);
                },
            )?;
        }
    }
    for ((label, case), results) in samples {
        println!(
            "{{\"summary\":\"median\",\"mode\":{label:?},\"case\":{case:?}{}}}",
            json(&medians(&results))
        );
    }
    Ok(())
}

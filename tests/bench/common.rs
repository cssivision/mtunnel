use std::collections::BTreeMap;
use std::fmt::Display;
use std::io;
use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use getopts::{Matches, Options};

pub type Metrics = BTreeMap<&'static str, f64>;

pub fn arguments(mut options: Options, label: &str) -> io::Result<Option<Matches>> {
    let args: Vec<_> = std::env::args()
        .skip(1)
        .filter(|arg| arg != "--test")
        .collect();
    // Cargo also invokes harness-free benches during `cargo test --all-targets`.
    if args.is_empty() {
        return Ok(None);
    }
    options.optflag("", "bench", "run the benchmark (passed by cargo bench)");
    options.optflag("h", "help", "show this help");
    let matches = options.parse(args).map_err(invalid)?;
    if matches.opt_present("help") {
        print!("{}", options.usage(label));
        return Ok(None);
    }
    if !matches.free.is_empty() {
        return Err(invalid(format!("unexpected arguments: {:?}", matches.free)));
    }
    Ok(Some(matches))
}

pub fn invalid(message: impl Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.to_string())
}

fn parse<T: FromStr>(s: &str, name: &str) -> io::Result<T> {
    s.parse()
        .map_err(|_| invalid(format!("invalid --{name} value: {s}")))
}

pub fn value<T: FromStr>(args: &Matches, name: &str) -> io::Result<Option<T>> {
    args.opt_str(name).map(|s| parse(&s, name)).transpose()
}

#[allow(dead_code)] // Only the UDP benchmark accepts lists.
pub fn list<T: FromStr>(args: &Matches, name: &str) -> io::Result<Vec<T>> {
    args.opt_strs(name)
        .iter()
        .flat_map(|group| group.split(','))
        .map(|s| parse(s, name))
        .collect()
}

pub fn binary(path: Option<String>) -> io::Result<PathBuf> {
    let path = PathBuf::from(path.as_deref().unwrap_or(env!("CARGO_BIN_EXE_mtunnel")));
    path.canonicalize()
        .map_err(|e| invalid(format!("cannot open {}: {e}", path.display())))
}

pub fn percentiles(samples: &mut [Duration]) -> io::Result<Metrics> {
    if samples.is_empty() {
        return Err(io::Error::other("no matched replies"));
    }
    samples.sort_unstable();
    let micros =
        |percent: usize| samples[(samples.len() * percent).div_ceil(100) - 1].as_secs_f64() * 1e6;
    Ok(Metrics::from([
        ("p50_us", micros(50)),
        ("p99_us", micros(99)),
    ]))
}

pub fn medians(samples: &[Metrics]) -> Metrics {
    samples[0]
        .keys()
        .filter_map(|&key| {
            let mut values: Vec<_> = samples
                .iter()
                .filter_map(|sample| sample.get(key).copied())
                .collect();
            if values.len() != samples.len() {
                return None;
            }
            values.sort_by(f64::total_cmp);
            let middle = values.len() / 2;
            Some((key, (values[middle] + values[(values.len() - 1) / 2]) / 2.0))
        })
        .collect()
}

pub fn json(metrics: &Metrics) -> String {
    // All keys are fixed ASCII metric names and values are finite.
    metrics
        .iter()
        .map(|(key, value)| format!(",{key:?}:{value:.3}"))
        .collect()
}

pub struct ProcessMetrics {
    pub cpu_ms: f64,
    #[allow(dead_code)] // Only UDP reports RSS and descriptors.
    pub rss_mib: f64,
    #[allow(dead_code)]
    pub fds: usize,
}

pub fn process_metrics(pid: u32) -> Option<ProcessMetrics> {
    let proc = format!("/proc/{pid}");
    let stat = std::fs::read_to_string(format!("{proc}/stat")).ok()?;
    let fields: Vec<_> = stat.rsplit_once(')')?.1.split_whitespace().collect();
    // SAFETY: sysconf takes a constant query selector and no pointers.
    let (ticks, page) = unsafe {
        (
            libc::sysconf(libc::_SC_CLK_TCK),
            libc::sysconf(libc::_SC_PAGESIZE),
        )
    };
    if ticks <= 0 || page <= 0 {
        return None;
    }
    let cpu: f64 = fields.get(11)?.parse::<f64>().ok()? + fields.get(12)?.parse::<f64>().ok()?;
    let rss: f64 = fields.get(21)?.parse().ok()?;
    Some(ProcessMetrics {
        cpu_ms: cpu * 1000.0 / ticks as f64,
        rss_mib: rss * page as f64 / (1024.0 * 1024.0),
        fds: std::fs::read_dir(format!("{proc}/fd")).ok()?.count(),
    })
}

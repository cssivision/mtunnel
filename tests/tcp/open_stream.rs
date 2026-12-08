use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::task::Poll;
use std::time::{Duration, Instant};

use awak::time::timeout;
use futures_io::AsyncWrite;
use mtunnel::connection::Connection;

use crate::bench_support::{percentiles, Metrics, Report};
use crate::h2_peer::Peer;

const TIMEOUT: Duration = Duration::from_secs(3);

async fn open(connection: &mut Connection) -> io::Result<Duration> {
    let start = Instant::now();
    let mut stream = timeout(TIMEOUT, connection.new_stream()).await??;
    let elapsed = start.elapsed();
    poll_fn(|cx| Pin::new(&mut stream).poll_close(cx)).await?;
    Ok(elapsed)
}

async fn measure(connection: &Connection, count: usize, parallel: usize) -> io::Result<Metrics> {
    let start = Instant::now();
    let tasks: Vec<_> = (0..parallel)
        .map(|worker| {
            let mut connection = connection.clone();
            awak::spawn(async move {
                let mut samples = Vec::with_capacity(count.div_ceil(parallel));
                for _ in (worker..count).step_by(parallel) {
                    samples.push(open(&mut connection).await?);
                }
                Ok::<_, io::Error>(samples)
            })
        })
        .collect();
    let mut samples = Vec::with_capacity(count);
    for task in tasks {
        samples.extend(task.await?);
    }
    let rate = count as f64 / start.elapsed().as_secs_f64();
    let mut metrics = percentiles(&mut samples)?;
    metrics.insert("streams_s", rate);
    Ok(metrics)
}

pub fn bench(runs: usize, count: usize, parallel: usize, workers: Option<usize>) -> io::Result<()> {
    if let Some(workers) = workers {
        std::env::set_var("AWAK_WORKERS", workers.to_string());
    }
    awak::block_on(async {
        let peer = Peer::bind().await?;
        let mut connection = peer.client();
        let _server = awak::spawn(async move {
            let mut h2 = peer.accept().await?;
            let mut bodies = Vec::<h2::RecvStream>::new();
            while let Some(request) = poll_fn(|cx| {
                bodies.retain_mut(|body| loop {
                    match body.poll_data(cx) {
                        Poll::Pending => break true,
                        Poll::Ready(Some(Ok(_))) => continue,
                        Poll::Ready(_) => break false,
                    }
                });
                h2.poll_accept(cx)
            })
            .await
            {
                let (request, mut respond) = request.map_err(io::Error::other)?;
                respond
                    .send_response(http::Response::new(()), true)
                    .map_err(io::Error::other)?;
                bodies.push(request.into_body());
            }
            Ok::<_, io::Error>(())
        });
        // Exclude TCP, TLS and HTTP/2 handshakes and let both workloads warm up.
        open(&mut connection).await?;
        let mut report = Report::new(runs);
        for parallel in [1, parallel] {
            measure(&connection, 256, parallel).await?;
        }
        for run in 0..runs {
            report.start_run(run + 1);
            for parallel in [1, parallel] {
                report.record(
                    "current",
                    format!("{parallel} concurrent opens"),
                    measure(&connection, count, parallel).await?,
                );
            }
        }
        report.finish(
            "HTTP/2 stream opening over a warm TLS connection",
            false,
            &[
                ("streams_s", "Streams/s", 0),
                ("p50_us", "p50 us", 1),
                ("p99_us", "p99 us", 1),
            ],
        );
        Ok(())
    })
}

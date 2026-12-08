use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use awak::{
    net::UdpSocket,
    time::{interval, timeout},
};
use bytes::BytesMut;
use futures_channel::mpsc;

use super::{
    frame::{write_loop, Reader},
    poll_enqueue, pool_streams, Activity, Burst, Datagram, InFlight, Limits, QueuedDatagram,
    HEADER, MAX_PAYLOAD, POOLED, POOL_QUEUE, RECV_SIZE,
};
use crate::{
    config,
    connection::{until_either, Connection},
};

type LaneFlows = Arc<Mutex<HashMap<u64, LaneFlow>>>;

const RECV_BATCH: usize = 32;
const RECV_ARENA_SIZE: usize = 64 * 1024;

/// Bound client-side UDP listener and pooling parameters.
pub(crate) struct Client {
    socket: UdpSocket,
    limits: Limits,
    streams: usize,
}

impl Client {
    pub(crate) fn bind(config: &config::Client) -> io::Result<Option<Self>> {
        let Some(addr) = config.udp_local_addr else {
            return Ok(None);
        };
        let limits = Limits::new(config.udp_idle_secs, config.udp_max_sessions)?;
        let streams = pool_streams(config.udp_streams)?;
        Ok(Some(Self {
            socket: UdpSocket::bind(addr)?,
            limits,
            streams,
        }))
    }
}

/// Per-lane reply lookup entry avoiding global [`State`] locking on outbound replies.
struct LaneFlow {
    peer: SocketAddr,
    activity: Arc<Activity>,
}

/// Active client UDP session bound to a specific pooled HTTP/2 lane.
struct Flow {
    id: u64,
    lane: u64,
    activity: Arc<Activity>,
}

/// Pooled HTTP/2 stream sender paired with its sharded reply table.
struct Lane {
    tx: mpsc::Sender<QueuedDatagram>,
    flows: LaneFlows,
}

/// Client-side routing table mapping local peer addresses onto pooled lanes.
struct State {
    peers: HashMap<SocketAddr, Flow>,
    lanes: HashMap<u64, Lane>,
    pool: Vec<Option<u64>>,
    next_id: u64,
}

impl State {
    fn remove_lane(&mut self, id: u64) {
        if self.lanes.remove(&id).is_some() {
            if let Some(slot) = self.pool.iter_mut().find(|slot| **slot == Some(id)) {
                *slot = None;
            }

            // Drop sessions pinned to the closed lane so new packets allocate a fresh session ID.
            self.peers.retain(|_, flow| flow.lane != id);
        }
    }

    fn route(
        &mut self,
        peer: SocketAddr,
        limit: usize,
        spawn: impl FnOnce(u64, mpsc::Receiver<QueuedDatagram>, LaneFlows),
    ) -> Option<(u64, u64, InFlight)> {
        if let Some(flow) = self.peers.get(&peer) {
            return Some((flow.id, flow.lane, flow.activity.busy()));
        }
        if self.peers.len() >= limit {
            return None;
        }

        let id = self.next_id;
        self.next_id = id.wrapping_add(1);

        // Assign the session to a pooled lane slot, spawning the lane lazily if empty.
        let slot = (id % self.pool.len() as u64) as usize;
        let lane = match self.pool[slot] {
            Some(lane) => lane,
            None => {
                let (tx, rx) = mpsc::channel(POOL_QUEUE);
                let lane_flows = Arc::new(Mutex::new(HashMap::new()));
                self.lanes.insert(
                    id,
                    Lane {
                        tx,
                        flows: lane_flows.clone(),
                    },
                );
                self.pool[slot] = Some(id);
                spawn(id, rx, lane_flows);
                id
            }
        };

        let activity = Arc::<Activity>::default();
        let in_flight = activity.busy();
        // Register in the lane's reply table before any outbound packet is queued.
        if let Some(entry) = self.lanes.get(&lane) {
            entry.flows.lock().unwrap().insert(
                id,
                LaneFlow {
                    peer,
                    activity: Arc::clone(&activity),
                },
            );
        }
        self.peers.insert(peer, Flow { id, lane, activity });
        Some((id, lane, in_flight))
    }
}

pub(crate) async fn run(client: Client, connection: Connection) -> io::Result<()> {
    let Client {
        socket,
        limits,
        streams,
    } = client;
    let socket = Arc::new(socket);

    let state = Arc::new(Mutex::new(State {
        peers: HashMap::new(),
        lanes: HashMap::new(),
        pool: vec![None; streams],
        next_id: 0,
    }));

    // Inbound loop: batch ready UDP datagrams, route once under the state lock, and enqueue.
    let receive = async {
        let mut buf = vec![0; RECV_SIZE];
        let mut arena = BytesMut::with_capacity(RECV_ARENA_SIZE);
        let mut batch = Vec::with_capacity(RECV_BATCH);
        let mut overflow = Vec::new();
        let mut burst = Burst::default();

        loop {
            burst.step().await;
            batch.clear();

            // Wait for at least one packet, then drain already-queued packets without blocking.
            std::future::poll_fn(|cx| {
                while batch.len() < RECV_BATCH {
                    match socket.poll_recv_from(cx, &mut buf) {
                        Poll::Ready(Ok((len, peer))) => {
                            if len <= MAX_PAYLOAD {
                                if arena.capacity() < len {
                                    arena.reserve(RECV_ARENA_SIZE.max(len));
                                }
                                arena.extend_from_slice(&buf[..len]);
                                batch.push((peer, arena.split().freeze()));
                            }
                        }
                        Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                        Poll::Pending if batch.is_empty() => return Poll::Pending,
                        Poll::Pending => break,
                    }
                }
                Poll::Ready(Ok(()))
            })
            .await?;

            overflow.clear();

            // Route and non-blockingly enqueue the whole batch under a single state lock.
            {
                let mut s = state.lock().unwrap();
                for (peer, payload) in batch.drain(..) {
                    let Some((id, lane_id, in_flight)) =
                        s.route(peer, limits.sessions, |id, rx, lane_flows| {
                            let state = Arc::downgrade(&state);
                            let connection = connection.clone();
                            let socket = Arc::clone(&socket);

                            awak::spawn(async move {
                                if let Err(e) = run_lane(connection, socket, lane_flows, rx).await {
                                    log::debug!("UDP client lane ended: {e}");
                                }
                                if let Some(state) = state.upgrade() {
                                    state.lock().unwrap().remove_lane(id);
                                }
                            })
                            .detach();
                        })
                    else {
                        continue;
                    };

                    let queued = QueuedDatagram {
                        packet: Datagram { id, payload },
                        in_flight,
                    };

                    // Preserve per-lane FIFO ordering if an earlier packet in this batch overflowed.
                    if overflow
                        .iter()
                        .any(|(pending_lane, _)| *pending_lane == lane_id)
                    {
                        overflow.push((lane_id, queued));
                        continue;
                    }

                    let Some(lane) = s.lanes.get_mut(&lane_id) else {
                        continue;
                    };
                    if let Err(err) = lane.tx.try_send(queued) {
                        if err.is_full() {
                            overflow.push((lane_id, err.into_inner()));
                        } else {
                            log::debug!("UDP client lane {lane_id} closed");
                            s.remove_lane(lane_id);
                        }
                    }
                }
            }

            // Fall back to async waiting only for packets that hit a full lane queue.
            for (lane_id, queued) in overflow.drain(..) {
                let mut pending = Some(queued);
                let result = std::future::poll_fn(|cx| {
                    let mut s = state.lock().unwrap();
                    let Some(lane) = s.lanes.get_mut(&lane_id) else {
                        return Poll::Ready(Err(io::Error::other("UDP lane closed")));
                    };
                    poll_enqueue(&mut lane.tx, &mut pending, cx).map_err(|err| {
                        s.remove_lane(lane_id);
                        io::Error::other(err)
                    })
                })
                .await;

                if let Err(e) = result {
                    log::debug!("UDP client packet for lane {lane_id}: {e}");
                }
            }
        }
    };

    // Idle eviction loop: drop inactive peer->session mappings without closing shared lanes.
    let sweep = async {
        let mut ticks = interval(limits.sweep());
        let mut evicted: Vec<(u64, u64, LaneFlows)> = Vec::new();
        loop {
            ticks.tick().await;
            evicted.clear();

            {
                let mut state = state.lock().unwrap();
                let State { peers, lanes, .. } = &mut *state;
                peers.retain(|_, flow| {
                    if flow.activity.is_idle(limits.idle) {
                        if let Some(lane) = lanes.get(&flow.lane) {
                            evicted.push((flow.lane, flow.id, lane.flows.clone()));
                        }
                        false
                    } else {
                        true
                    }
                });
            }

            // Remove expired IDs from per-lane shards outside the main state lock.
            if !evicted.is_empty() {
                evicted.sort_unstable_by_key(|(lane_id, ..)| *lane_id);
                let mut idx = 0;
                while idx < evicted.len() {
                    let lane_id = evicted[idx].0;
                    let mut map = evicted[idx].2.lock().unwrap();
                    while idx < evicted.len() && evicted[idx].0 == lane_id {
                        map.remove(&evicted[idx].1);
                        idx += 1;
                    }
                }
            }
        }
    };

    until_either(receive, sweep).await
}

async fn run_lane(
    connection: Connection,
    socket: Arc<UdpSocket>,
    flows: LaneFlows,
    rx: mpsc::Receiver<QueuedDatagram>,
) -> io::Result<()> {
    let mut request = http::Request::new(());
    request
        .headers_mut()
        .insert(HEADER, http::HeaderValue::from_static(POOLED));

    let (mut send, response) =
        timeout(Duration::from_secs(3), connection.request(request)).await??;
    if !response.status().is_success()
        || response
            .headers()
            .get(HEADER)
            .is_none_or(|value| value != POOLED)
    {
        send.send_reset(h2::Reason::CANCEL);
        return Err(io::Error::other("server did not accept UDP protocol"));
    }

    let mut reader = Reader::new(response.into_body());
    let receive = async {
        let mut burst = Burst::default();
        while let Some(packet) = reader.next().await? {
            burst.step().await;

            // Lookup only touches this lane's shard, avoiding global state contention.
            let destination = {
                let flows = flows.lock().unwrap();
                flows
                    .get(&packet.id)
                    .map(|flow| (flow.peer, flow.activity.busy()))
            };

            if let Some((peer, _in_flight)) = destination {
                if let Err(e) = socket.send_to(&packet.payload, peer).await {
                    log::debug!("UDP client reply to {peer}: {e}");
                }
            }
        }
        Ok(())
    };

    let result = until_either(write_loop(&mut send, rx), receive).await;
    send.send_reset(h2::Reason::CANCEL);
    result
}

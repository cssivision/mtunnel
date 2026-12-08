use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Weak};
use std::task::Poll;
use std::time::Duration;

use awak::{
    net::UdpSocket,
    time::{interval, timeout},
};
use bytes::Bytes;
use futures_channel::mpsc;
use futures_util::stream::StreamExt;

use super::{
    enqueue,
    frame::{write_loop, Reader},
    poll_enqueue, pool_streams, Activity, Burst, Datagram, InFlight, Limits, QueuedDatagram,
    CLIENT_REPLY_QUEUE, HEADER, MAX_PAYLOAD, POOLED, POOL_QUEUE, RECV_SIZE,
};
use crate::{
    config,
    connection::{until_either, Connection},
};

type Reply = (SocketAddr, Bytes, InFlight);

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

/// Active client UDP session bound to a specific pooled HTTP/2 lane.
struct Flow {
    peer: SocketAddr,
    lane: u64,
    activity: Arc<Activity>,
}

/// Client-side routing table mapping local peer addresses and session IDs onto pooled lanes.
struct State {
    peers: HashMap<SocketAddr, u64>,
    flows: HashMap<u64, Flow>,
    lanes: HashMap<u64, mpsc::Sender<QueuedDatagram>>,
    pool: Vec<Option<u64>>,
    next_id: u64,
}

impl State {
    fn remove_flow(&mut self, id: u64) {
        if let Some(flow) = self.flows.remove(&id) {
            self.peers.remove(&flow.peer);
        }
    }

    fn remove_lane(&mut self, id: u64) {
        if self.lanes.remove(&id).is_some() {
            if let Some(slot) = self.pool.iter_mut().find(|slot| **slot == Some(id)) {
                *slot = None;
            }

            // Drop sessions pinned to the closed lane so new packets allocate a fresh session ID.
            self.flows.retain(|_, flow| {
                if flow.lane == id {
                    self.peers.remove(&flow.peer);
                    false
                } else {
                    true
                }
            });
        }
    }

    fn route(
        &mut self,
        peer: SocketAddr,
        limit: usize,
        spawn: impl FnOnce(u64, mpsc::Receiver<QueuedDatagram>),
    ) -> Option<(u64, &Flow)> {
        if let Some(&id) = self.peers.get(&peer) {
            return Some((id, &self.flows[&id]));
        }
        if self.flows.len() >= limit {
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
                self.lanes.insert(id, tx);
                self.pool[slot] = Some(id);
                spawn(id, rx);
                id
            }
        };

        self.peers.insert(peer, id);
        let flow = self
            .flows
            .entry(id)
            .insert_entry(Flow {
                peer,
                lane,
                activity: Arc::default(),
            })
            .into_mut();
        Some((id, flow))
    }
}

pub(crate) async fn run(client: Client, connection: Connection) -> io::Result<()> {
    let Client {
        socket,
        limits,
        streams,
    } = client;

    let state = Arc::new(Mutex::new(State {
        peers: HashMap::new(),
        flows: HashMap::new(),
        lanes: HashMap::new(),
        pool: vec![None; streams],
        next_id: 0,
    }));
    let (reply_tx, mut reply_rx) = mpsc::channel::<Reply>(CLIENT_REPLY_QUEUE);

    // Inbound loop: read local UDP datagrams, map each peer to a pooled lane, and enqueue.
    let receive = async {
        let mut buf = vec![0; RECV_SIZE];
        let mut burst = Burst::default();

        loop {
            burst.step().await;
            let (len, peer) = socket.recv_from(&mut buf).await?;
            if len > MAX_PAYLOAD {
                continue;
            }

            let mut lane_id = 0;
            let mut pending = None;
            let result = std::future::poll_fn(|cx| {
                // Keep one producer per lane; do not hold the state lock
                // while waiting for queue capacity.
                let mut s = state.lock().unwrap();
                if pending.is_none() {
                    let Some((id, flow)) = s.route(peer, limits.sessions, |id, rx| {
                        let state = Arc::downgrade(&state);
                        let connection = connection.clone();
                        let replies = reply_tx.clone();

                        awak::spawn(async move {
                            if let Err(e) = run_lane(connection, &state, id, rx, replies).await {
                                log::debug!("UDP client lane ended: {e}");
                            }
                            if let Some(state) = state.upgrade() {
                                state.lock().unwrap().remove_lane(id);
                            }
                        })
                        .detach();
                    }) else {
                        return Poll::Ready(Ok(()));
                    };

                    lane_id = flow.lane;
                    pending = Some(QueuedDatagram {
                        packet: Datagram {
                            id,
                            payload: Bytes::copy_from_slice(&buf[..len]),
                        },
                        in_flight: flow.activity.busy(),
                    });
                }

                let Some(tx) = s.lanes.get_mut(&lane_id) else {
                    return Poll::Ready(Err(io::Error::other("UDP lane closed")));
                };
                poll_enqueue(tx, &mut pending, cx).map_err(|err| {
                    s.remove_lane(lane_id);
                    io::Error::other(err)
                })
            })
            .await;

            if let Err(e) = result {
                log::debug!("UDP client packet for lane {lane_id}: {e}");
            }
        }
    };

    // Outbound loop: deliver decoded replies back to their originating local peer.
    let deliver = async {
        let mut burst = Burst::default();
        while let Some((peer, payload, _in_flight)) = reply_rx.next().await {
            burst.step().await;
            if let Err(e) = socket.send_to(&payload, peer).await {
                log::debug!("UDP client reply to {peer}: {e}");
            }
        }
        Ok(())
    };

    // Idle eviction loop: drop inactive peer->session mappings without closing shared lanes.
    let sweep = async {
        let mut ticks = interval(limits.sweep());
        loop {
            ticks.tick().await;
            let mut state = state.lock().unwrap();
            let expired: Vec<_> = state
                .flows
                .iter()
                .filter(|(_, flow)| flow.activity.is_idle(limits.idle))
                .map(|(&id, _)| id)
                .collect();
            for id in expired {
                state.remove_flow(id);
            }
        }
    };

    until_either(receive, until_either(deliver, sweep)).await
}

async fn run_lane(
    connection: Connection,
    state: &Weak<Mutex<State>>,
    lane: u64,
    rx: mpsc::Receiver<QueuedDatagram>,
    mut replies: mpsc::Sender<Reply>,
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

            let Some(state) = state.upgrade() else { break };
            let destination = {
                let state = state.lock().unwrap();
                state
                    .flows
                    .get(&packet.id)
                    .filter(|flow| flow.lane == lane)
                    .map(|flow| (flow.peer, flow.activity.busy()))
            };

            if let Some((peer, in_flight)) = destination {
                enqueue(&mut replies, (peer, packet.payload, in_flight))
                    .await
                    .map_err(io::Error::other)?;
            }
        }
        Ok(())
    };

    let result = until_either(write_loop(&mut send, rx), receive).await;
    send.send_reset(h2::Reason::CANCEL);
    result
}

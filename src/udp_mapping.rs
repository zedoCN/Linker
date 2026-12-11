use std::{
    collections::HashMap,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, atomic::Ordering::Relaxed},
    time::Duration,
};

use anyhow::{Result, ensure};
use tokio::{
    net::UdpSocket,
    sync::mpsc,
    task::JoinSet,
    time::{Instant, sleep_until, timeout},
};

use crate::tunnel::Stats;

const MAX_ASSOCIATIONS: usize = 64;
const MAX_MEMBER_ASSOCIATIONS: u32 = 128;
const LOCAL_SEND_TIMEOUT: Duration = Duration::from_millis(100);

pub(crate) enum Side {
    Host(SocketAddr),
    Guest(Arc<UdpSocket>),
}

pub(crate) struct Packet {
    pub flow: u64,
    pub payload: Vec<u8>,
}

/// Owns the live-association gauge even if a room is revoked or replaced.
struct Association(Arc<Stats>);

impl Association {
    fn acquire(stats: &Arc<Stats>) -> Option<Self> {
        stats
            .udp_associations
            .fetch_update(Relaxed, Relaxed, |count| {
                (count < MAX_MEMBER_ASSOCIATIONS).then_some(count + 1)
            })
            .ok()?;
        Some(Self(Arc::clone(stats)))
    }
}

impl Drop for Association {
    fn drop(&mut self) {
        self.0.udp_associations.fetch_sub(1, Relaxed);
    }
}

pub(crate) async fn run(
    side: Side,
    mapping: usize,
    max_payload: usize,
    idle: Duration,
    inbound: mpsc::Receiver<Packet>,
    outbound: mpsc::Sender<Packet>,
    stats: Arc<Stats>,
) -> Result<()> {
    ensure!(
        max_payload <= usize::from(crate::mapping::MAX_UDP_PAYLOAD) && !idle.is_zero(),
        "UDP 映射配置无效"
    );
    match side {
        Side::Host(target) => {
            host(target, mapping, max_payload, idle, inbound, outbound, stats).await
        }
        Side::Guest(listener) => {
            guest(
                listener,
                mapping,
                max_payload,
                idle,
                inbound,
                outbound,
                stats,
            )
            .await
        }
    }
}

struct GuestFlow {
    id: u64,
    expires: Instant,
    _association: Association,
}

async fn guest(
    socket: Arc<UdpSocket>,
    mapping: usize,
    max_payload: usize,
    idle: Duration,
    mut inbound: mpsc::Receiver<Packet>,
    outbound: mpsc::Sender<Packet>,
    stats: Arc<Stats>,
) -> Result<()> {
    let mut by_source = HashMap::<SocketAddr, GuestFlow>::new();
    let mut by_id = HashMap::<u64, SocketAddr>::new();
    let mut next_id = 1u64;
    let mut expiry = None::<Instant>;
    let mut buffer = vec![0; max_payload + 1];
    loop {
        tokio::select! {
            _ = outbound.closed() => return Ok(()),
            _ = async {
                match expiry {
                    Some(at) => sleep_until(at).await,
                    None => std::future::pending().await,
                }
            } => {
                let now = Instant::now();
                by_source.retain(|_, flow| {
                    if flow.expires <= now {
                        by_id.remove(&flow.id);
                        false
                    } else {
                        true
                    }
                });
                expiry = by_source.values().map(|flow| flow.expires).min();
            }
            received = socket.recv_from(&mut buffer) => {
                let Some((size, source)) = checked_receive(received, &stats)? else { continue; };
                if size > max_payload {
                    stats.udp_oversize.fetch_add(1, Relaxed);
                    continue;
                }
                let now = Instant::now();
                if by_source.get(&source).is_some_and(|flow| flow.expires <= now)
                    && let Some(expired) = by_source.remove(&source)
                {
                    by_id.remove(&expired.id);
                }
                let deadline = now + idle;
                let at_capacity = by_source.len() >= MAX_ASSOCIATIONS;
                let id = match by_source.entry(source) {
                    std::collections::hash_map::Entry::Occupied(mut entry) => {
                        let flow = entry.get_mut();
                        flow.expires = deadline;
                        flow.id
                    }
                    std::collections::hash_map::Entry::Vacant(entry) if !at_capacity => {
                        let Some(association) = Association::acquire(&stats) else {
                            stats.udp_dropped.fetch_add(1, Relaxed);
                            continue;
                        };
                        let id = next_id;
                        next_id = next_id.checked_add(1).ok_or_else(|| anyhow::anyhow!("UDP 来源标识耗尽"))?;
                        by_id.insert(id, source);
                        entry.insert(GuestFlow { id, expires: deadline, _association: association });
                        id
                    }
                    _ => {
                        stats.udp_dropped.fetch_add(1, Relaxed);
                        continue;
                    }
                };
                expiry = Some(expiry.map_or(deadline, |at| at.min(deadline)));
                queue(&outbound, Packet { flow: id, payload: buffer[..size].to_vec() }, &stats);
            }
            packet = inbound.recv() => {
                let Some(packet) = packet else { return Ok(()); };
                if packet.payload.len() > max_payload {
                    stats.udp_oversize.fetch_add(1, Relaxed);
                    continue;
                }
                let Some(&source) = by_id.get(&packet.flow) else {
                    stats.udp_dropped.fetch_add(1, Relaxed);
                    continue;
                };
                let now = Instant::now();
                let flow = by_source.get_mut(&source).expect("UDP association reverse lookup");
                if flow.expires <= now {
                    stats.udp_dropped.fetch_add(1, Relaxed);
                    continue;
                }
                let result = timeout(LOCAL_SEND_TIMEOUT.min(idle), socket.send_to(&packet.payload, source)).await;
                if matches!(result, Ok(Ok(size)) if size == packet.payload.len()) {
                    stats.delivered(mapping, packet.payload.len());
                    flow.expires = Instant::now() + idle;
                } else {
                    stats.udp_dropped.fetch_add(1, Relaxed);
                }
            }
        }
    }
}

async fn host(
    target: SocketAddr,
    mapping: usize,
    max_payload: usize,
    idle: Duration,
    mut inbound: mpsc::Receiver<Packet>,
    outbound: mpsc::Sender<Packet>,
    stats: Arc<Stats>,
) -> Result<()> {
    let mut flows = HashMap::<u64, mpsc::Sender<Packet>>::new();
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            _ = outbound.closed() => return Ok(()),
            _ = tasks.join_next(), if !tasks.is_empty() => {
                flows.retain(|_, input| !input.is_closed());
            }
            packet = inbound.recv() => {
                let Some(packet) = packet else { return Ok(()); };
                if packet.payload.len() > max_payload {
                    stats.udp_oversize.fetch_add(1, Relaxed);
                    continue;
                }
                if packet.flow == 0 {
                    stats.udp_dropped.fetch_add(1, Relaxed);
                    continue;
                }
                if flows.get(&packet.flow).is_some_and(mpsc::Sender::is_closed) {
                    flows.remove(&packet.flow);
                }
                let at_capacity = flows.len() >= MAX_ASSOCIATIONS;
                let input = match flows.entry(packet.flow) {
                    std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                    std::collections::hash_map::Entry::Vacant(entry) if !at_capacity => {
                        let Some(association) = Association::acquire(&stats) else {
                            stats.udp_dropped.fetch_add(1, Relaxed);
                            continue;
                        };
                        let (input, receiver) = mpsc::channel(8);
                        let output = outbound.clone();
                        let flow = packet.flow;
                        tasks.spawn(async move {
                            let stats = &association.0;
                            if run_host_flow(target, (mapping, flow), max_payload, idle, receiver, output, stats)
                                .await.is_err()
                            {
                                stats.udp_dropped.fetch_add(1, Relaxed);
                            }
                        });
                        entry.insert(input)
                    }
                    _ => {
                        stats.udp_dropped.fetch_add(1, Relaxed);
                        continue;
                    }
                };
                queue(input, packet, &stats);
            }
        }
    }
}

async fn run_host_flow(
    target: SocketAddr,
    (mapping, flow): (usize, u64),
    max_payload: usize,
    idle: Duration,
    mut inbound: mpsc::Receiver<Packet>,
    outbound: mpsc::Sender<Packet>,
    stats: &Stats,
) -> Result<()> {
    let bind = if target.is_ipv4() {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
    } else {
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
    };
    let socket = UdpSocket::bind(bind).await?;
    socket.connect(target).await?;
    let mut buffer = vec![0; max_payload + 1];
    let mut expires = Instant::now() + idle;
    loop {
        tokio::select! {
            _ = sleep_until(expires) => return Ok(()),
            packet = inbound.recv() => {
                let Some(packet) = packet else { return Ok(()); };
                let result = timeout(LOCAL_SEND_TIMEOUT.min(idle), socket.send(&packet.payload)).await;
                match result {
                    Ok(Ok(size)) if size == packet.payload.len() => {
                        stats.delivered(mapping, size);
                        expires = Instant::now() + idle;
                    }
                    Ok(Err(error)) => return Err(error.into()),
                    _ => { stats.udp_dropped.fetch_add(1, Relaxed); }
                }
            }
            size = socket.recv(&mut buffer) => {
                let Some(size) = checked_receive(size, stats)? else { continue; };
                if size > max_payload {
                    stats.udp_oversize.fetch_add(1, Relaxed);
                    continue;
                }
                expires = Instant::now() + idle;
                queue(&outbound, Packet { flow, payload: buffer[..size].to_vec() }, stats);
            }
        }
    }
}

fn checked_receive<T>(result: std::io::Result<T>, stats: &Stats) -> std::io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        // Winsock reports WSAEMSGSIZE when a datagram exceeds the receive buffer.
        Err(error) if cfg!(windows) && error.raw_os_error() == Some(10040) => {
            stats.udp_oversize.fetch_add(1, Relaxed);
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn queue(outbound: &mpsc::Sender<Packet>, packet: Packet, stats: &Stats) {
    if outbound.try_send(packet).is_err() {
        stats.udp_dropped.fetch_add(1, Relaxed);
    }
}

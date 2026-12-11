use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::mpsc,
    task::{AbortHandle, JoinHandle, JoinSet},
    time::{Instant, MissedTickBehavior, interval, timeout},
};

use crate::{
    mapping::{HostMapping, LocalMapping, MappingOffer, RoomMappings},
    relay::{RelayLink, RelayPath, RelayRead, RelayWrite},
    relay_datagram::DatagramCircuit,
    secure::SecureChannel,
    udp_crypto::{DatagramCrypto, OVERHEAD},
    udp_mapping::{self, Packet, Side},
};

const CHUNK: usize = 8192;
const MAX_STREAMS: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

pub(crate) type Channel = SecureChannel<RelayRead, RelayWrite>;

#[derive(Serialize, Deserialize)]
pub(crate) enum Message {
    Join {
        credential: [u8; 16],
        udp_seed: [u8; 32],
    },
    Offer {
        mappings: Vec<MappingOffer>,
        udp_seed: [u8; 32],
    },
    Prepared,
    Accepted(u32),
    Denied,
    Open {
        id: u32,
        mapping: u8,
    },
    Data(u32, Vec<u8>),
    End(u32),
    Reset(u32),
    Ping {
        id: u64,
        relay_rtt_us: u64,
        relay_path: RelayPath,
        received: u64,
    },
    Pong(u64),
}

pub(crate) async fn send(channel: &mut Channel, message: &Message) -> Result<()> {
    write(&mut channel.writer, message).await
}

pub(crate) async fn receive(channel: &mut Channel) -> Result<Message> {
    Ok(postcard::from_bytes(&channel.reader.receive().await?)?)
}

async fn write(
    writer: &mut crate::secure::SecureWriter<RelayWrite>,
    message: &Message,
) -> Result<()> {
    timeout(IO_TIMEOUT, writer.send(&postcard::to_stdvec(message)?)).await?
}

#[derive(Default)]
pub(crate) struct Stats {
    sent: AtomicU64,
    pub(crate) received: AtomicU64,
    rtt_us: AtomicU64,
    remote_relay_rtt_us: AtomicU64,
    remote_relay_path: AtomicU32,
    remote_received: AtomicU64,
    connections: AtomicU32,
    udp_budget: AtomicU32,
    pub(crate) udp_associations: AtomicU32,
    pub(crate) udp_oversize: AtomicU64,
    pub(crate) udp_dropped: AtomicU64,
    udp_rejected: AtomicU64,
}

#[derive(Clone, Serialize)]
pub struct Counters {
    pub sent: u64,
    pub received: u64,
    pub rtt_ms: Option<f64>,
    pub remote_relay_rtt_ms: Option<f64>,
    pub remote_relay_path: Option<RelayPath>,
    pub remote_received: Option<u64>,
    pub connections: u32,
    pub udp_budget: Option<u32>,
    pub udp_associations: u32,
    pub udp_oversize: u64,
    pub udp_dropped: u64,
    pub udp_rejected: u64,
}

impl Stats {
    pub(crate) fn snapshot(&self) -> Counters {
        Counters {
            sent: self.sent.load(Relaxed),
            received: self.received.load(Relaxed),
            rtt_ms: millis(self.rtt_us.load(Relaxed)),
            remote_relay_rtt_ms: millis(self.remote_relay_rtt_us.load(Relaxed)),
            remote_relay_path: match self.remote_relay_path.load(Relaxed) {
                1 => Some(RelayPath::Quic),
                2 => Some(RelayPath::Tcp),
                _ => None,
            },
            remote_received: self.remote_received.load(Relaxed).checked_sub(1),
            connections: self.connections.load(Relaxed),
            udp_budget: self.udp_budget.load(Relaxed).checked_sub(1),
            udp_associations: self.udp_associations.load(Relaxed),
            udp_oversize: self.udp_oversize.load(Relaxed),
            udp_dropped: self.udp_dropped.load(Relaxed),
            udp_rejected: self.udp_rejected.load(Relaxed),
        }
    }
}

fn millis(micros: u64) -> Option<f64> {
    (micros != 0).then_some(micros as f64 / 1000.0)
}

fn micros(duration: Duration) -> u64 {
    (duration.as_micros() as u64).max(1)
}

pub(crate) struct Task(pub JoinHandle<()>);

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Pipe {
    input: mpsc::Sender<Option<Vec<u8>>>,
    abort: AbortHandle,
}

pub(crate) async fn run(
    channel: Channel,
    mappings: RoomMappings,
    link: Arc<RelayLink>,
    stats: Arc<Stats>,
    datagrams: DatagramCircuit,
    crypto: DatagramCrypto,
) -> Result<()> {
    tokio::select! {
        result = run_tcp(channel, &mappings, link, Arc::clone(&stats)) => result,
        result = run_udp(&mappings, datagrams, crypto, stats) => result,
    }
}

async fn run_tcp(
    channel: Channel,
    mappings: &RoomMappings,
    link: Arc<RelayLink>,
    stats: Arc<Stats>,
) -> Result<()> {
    let Channel {
        mut reader,
        mut writer,
        ..
    } = channel;
    let (network_tx, mut network_rx) = mpsc::channel(32);
    let _reader = Task(tokio::spawn(async move {
        while let Ok(packet) = reader.receive().await {
            let Ok(message) = postcard::from_bytes(&packet) else {
                break;
            };
            if network_tx.send(message).await.is_err() {
                break;
            }
        }
    }));
    let (outbound, mut output) = mpsc::channel(32);
    let (accepted, mut local) = mpsc::channel(16);
    let mut listeners = JoinSet::new();
    if let RoomMappings::Guest(mappings) = mappings {
        for (mapping, listener) in mappings.iter().enumerate() {
            if let LocalMapping::Tcp(listener) = listener {
                let listener = Arc::clone(listener);
                let accepted = accepted.clone();
                listeners.spawn(async move {
                    while let Ok((socket, _)) = listener.accept().await {
                        if accepted.send((mapping as u8, socket)).await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
    }
    drop(accepted);
    let mut pipes = HashMap::<u32, Pipe>::new();
    let mut tasks = JoinSet::new();
    let mut next_stream = 1u32;
    let mut last_remote_open = 0;
    let mut tick = interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut ping = None::<(u64, Instant)>;
    let mut next_ping = 1u64;

    loop {
        stats.connections.store(pipes.len() as u32, Relaxed);
        tokio::select! {
            Some((mapping, socket)) = local.recv(), if pipes.len() < MAX_STREAMS => {
                let id = next_stream;
                next_stream = next_stream.checked_add(1).ok_or_else(|| anyhow::anyhow!("游戏流标识耗尽"))?;
                write(&mut writer, &Message::Open { id, mapping }).await?;
                pipes.insert(id, start_pipe(&mut tasks, id, async { Ok(socket) }, outbound.clone(), Arc::clone(&stats)));
            }
            message = network_rx.recv() => {
                match message {
                    Some(Message::Ping { id, relay_rtt_us, relay_path, received }) => {
                        stats.remote_relay_rtt_us.store(relay_rtt_us, Relaxed);
                        stats.remote_relay_path.store(match relay_path {
                            RelayPath::Quic => 1,
                            RelayPath::Tcp => 2,
                        }, Relaxed);
                        stats.remote_received.store(received.saturating_add(1), Relaxed);
                        write(&mut writer, &Message::Pong(id)).await?;
                    }
                    Some(Message::Pong(id)) => {
                        if let Some((expected, started)) = ping && expected == id {
                            stats.rtt_us.store(micros(started.elapsed()), Relaxed);
                            ping = None;
                        }
                    }
                    Some(Message::Open { id, mapping }) => {
                        let RoomMappings::Host(mappings) = mappings else { bail!("房主发送了无效的打开流请求"); };
                        let Some(&HostMapping::Tcp { target }) = mappings.get(usize::from(mapping))
                        else { bail!("TCP 映射无效"); };
                        ensure!(id > last_remote_open, "游戏流标识无效");
                        last_remote_open = id;
                        if pipes.len() == MAX_STREAMS {
                            write(&mut writer, &Message::Reset(id)).await?;
                            continue;
                        }
                        pipes.insert(id, start_pipe(
                            &mut tasks,
                            id,
                            async move { Ok(timeout(IO_TIMEOUT, TcpStream::connect(target)).await??) },
                            outbound.clone(),
                            Arc::clone(&stats),
                        ));
                    }
                    Some(Message::Data(id, data)) => {
                        ensure!(!data.is_empty() && data.len() <= CHUNK, "游戏消息长度无效");
                        deliver(&mut pipes, &mut writer, id, Some(data)).await?;
                    }
                    Some(Message::End(id)) => {
                        deliver(&mut pipes, &mut writer, id, None).await?;
                    }
                    Some(Message::Reset(id)) => {
                        if let Some(pipe) = pipes.remove(&id) {
                            pipe.abort.abort();
                        }
                    }
                    None => return Ok(()),
                    _ => bail!("收到不适用的房间消息"),
                }
            }
            message = output.recv() => {
                if let Some(message) = message {
                    write(&mut writer, &message).await?;
                }
            }
            completed = tasks.join_next(), if !tasks.is_empty() => {
                if let Some(Ok((id, result))) = completed
                    && pipes.remove(&id).is_some()
                    && result.is_err()
                {
                    write(&mut writer, &Message::Reset(id)).await?;
                }
            }
            _ = tick.tick() => {
                if let Some((_, started)) = ping {
                    if started.elapsed() < Duration::from_secs(3) {
                        continue;
                    }
                    stats.rtt_us.store(0, Relaxed);
                    stats.remote_received.store(0, Relaxed);
                    stats.remote_relay_rtt_us.store(0, Relaxed);
                    stats.remote_relay_path.store(0, Relaxed);
                }
                write(&mut writer, &Message::Ping {
                    id: next_ping, relay_rtt_us: link.rtt().as_micros() as u64, relay_path: link.path(), received: stats.received.load(Relaxed)
                }).await?;
                ping = Some((next_ping, Instant::now()));
                next_ping = next_ping.wrapping_add(1);
            }
        }
    }
}

async fn deliver(
    pipes: &mut HashMap<u32, Pipe>,
    writer: &mut crate::secure::SecureWriter<RelayWrite>,
    id: u32,
    data: Option<Vec<u8>>,
) -> Result<()> {
    if let Some(pipe) = pipes.get(&id)
        && !matches!(
            timeout(Duration::from_secs(1), pipe.input.send(data)).await,
            Ok(Ok(()))
        )
    {
        pipes.remove(&id).expect("active game stream").abort.abort();
        write(writer, &Message::Reset(id)).await?;
    }
    Ok(())
}

async fn run_udp(
    mappings: &RoomMappings,
    mut datagrams: DatagramCircuit,
    mut crypto: DatagramCrypto,
    stats: Arc<Stats>,
) -> Result<()> {
    let configs: Vec<_> = match mappings {
        RoomMappings::Host(mappings) => mappings
            .iter()
            .map(|mapping| match *mapping {
                HostMapping::Tcp { .. } => None,
                HostMapping::Udp {
                    target,
                    max_payload,
                    idle_seconds,
                } => Some((Side::Host(target), max_payload, idle_seconds)),
            })
            .collect(),
        RoomMappings::Guest(mappings) => mappings
            .iter()
            .map(|mapping| match mapping {
                LocalMapping::Udp(
                    socket,
                    MappingOffer::Udp {
                        max_payload,
                        idle_seconds,
                    },
                ) => Some((Side::Guest(Arc::clone(socket)), *max_payload, *idle_seconds)),
                _ => None,
            })
            .collect(),
    };
    if configs.iter().all(Option::is_none) {
        return std::future::pending().await;
    }

    let (uplink, mut outgoing) = mpsc::channel::<(u8, Packet)>(16);
    let mut inputs = Vec::with_capacity(configs.len());
    let mut tasks = JoinSet::new();
    for (index, config) in configs.into_iter().enumerate() {
        inputs.push(config.map(|(side, max_payload, idle_seconds)| {
            let (input, inbound) = mpsc::channel(16);
            let (outbound, mut output) = mpsc::channel::<Packet>(8);
            let stats = Arc::clone(&stats);
            let uplink = uplink.clone();
            tasks.spawn(async move {
                let forwarding = async {
                    while let Some(packet) = output.recv().await {
                        if uplink.try_send((index as u8, packet)).is_err() {
                            stats.udp_dropped.fetch_add(1, Relaxed);
                        }
                    }
                    Ok(())
                };
                tokio::select! {
                    result = udp_mapping::run(side, usize::from(max_payload), Duration::from_secs(u64::from(idle_seconds)), inbound, outbound, Arc::clone(&stats)) => result,
                    result = forwarding => result,
                }
            });
            input
        }));
    }
    drop(uplink);
    let mut tick = interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                stats.udp_budget.store(datagrams.budget().saturating_sub(OVERHEAD) as u32 + 1, Relaxed);
            }
            message = outgoing.recv() => {
                let Some((mapping, packet)) = message else { bail!("没有可用的 UDP 映射"); };
                if packet.payload.len() + OVERHEAD > datagrams.budget() {
                    stats.udp_oversize.fetch_add(1, Relaxed);
                    continue;
                }
                let frame = crypto.seal(mapping, packet.flow, &packet.payload)?;
                if datagrams.send(&frame) {
                    stats.sent.fetch_add(packet.payload.len() as u64, Relaxed);
                } else {
                    stats.udp_dropped.fetch_add(1, Relaxed);
                }
            }
            frame = datagrams.recv() => {
                let Some(frame) = frame else { bail!("中继 UDP 通道已结束"); };
                let Ok((mapping, flow, payload)) = crypto.open(&frame) else {
                    stats.udp_rejected.fetch_add(1, Relaxed);
                    continue;
                };
                let delivered = inputs.get(usize::from(mapping)).and_then(Option::as_ref)
                    .is_some_and(|sender| sender.try_send(Packet { flow, payload }).is_ok());
                if !delivered {
                    stats.udp_dropped.fetch_add(1, Relaxed);
                }
            }
            task = tasks.join_next() => {
                if let Some(result) = task {
                    result??;
                }
                if tasks.is_empty() {
                    bail!("没有可用的 UDP 映射");
                }
            }
        }
    }
}

fn start_pipe(
    tasks: &mut JoinSet<(u32, Result<()>)>,
    id: u32,
    socket: impl Future<Output = Result<TcpStream>> + Send + 'static,
    output: mpsc::Sender<Message>,
    stats: Arc<Stats>,
) -> Pipe {
    let (input, receiver) = mpsc::channel(16);
    let abort = tasks.spawn(async move {
        let result = match socket.await {
            Ok(socket) => forward_socket(id, socket, output, receiver, stats).await,
            Err(error) => Err(error),
        };
        (id, result)
    });
    Pipe { input, abort }
}

async fn forward_socket(
    id: u32,
    socket: TcpStream,
    output: mpsc::Sender<Message>,
    mut input: mpsc::Receiver<Option<Vec<u8>>>,
    stats: Arc<Stats>,
) -> Result<()> {
    socket.set_nodelay(true)?;
    let (mut reader, mut writer) = socket.into_split();
    let send = async {
        let mut buffer = [0; CHUNK];
        loop {
            let size = reader.read(&mut buffer).await?;
            if size == 0 {
                output.send(Message::End(id)).await?;
                return Ok(());
            }
            output
                .send(Message::Data(id, buffer[..size].to_vec()))
                .await?;
            stats.sent.fetch_add(size as u64, Relaxed);
        }
    };
    let receive = async {
        while let Some(Some(data)) = input.recv().await {
            writer.write_all(&data).await?;
            stats.received.fetch_add(data.len() as u64, Relaxed);
        }
        writer.shutdown().await?;
        Ok(())
    };
    tokio::try_join!(send, receive).map(|_: ((), ())| ())
}

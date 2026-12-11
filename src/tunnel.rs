use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex, OnceLock,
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
    codec::{Payload, UDP_RAW_HEADER},
    mapping::{HostMapping, LocalMapping, MAX_MAPPINGS, MappingOffer, RoomMappings},
    relay::{Budget, Policy, RelayLink, RelayPath, RelayRead, RelayWrite},
    relay_datagram::{DatagramCircuit, DatagramMetrics, ID_LEN, SendFailure},
    secure::SecureChannel,
    udp_crypto::{DatagramCrypto, OVERHEAD},
    udp_mapping::{self, Packet, Side},
};

const MAX_STREAMS: usize = 32;
const TCP_OUTBOUND_QUEUE: usize = 4;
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
    Data(u32, Payload),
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

#[derive(Clone, Serialize)]
pub struct ProbeDelivery {
    pub samples: usize,
    pub within_50_ms: usize,
    pub within_100_ms: usize,
    pub within_200_ms: usize,
}

#[derive(Default)]
struct ProbeHistory(VecDeque<Option<Duration>>);

impl ProbeHistory {
    fn record(&mut self, rtt: Option<Duration>) {
        if self.0.len() == 60 {
            self.0.pop_front();
        }
        self.0.push_back(rtt);
    }

    fn snapshot(&self) -> ProbeDelivery {
        let within = |ms| {
            self.0
                .iter()
                .flatten()
                .filter(|&&d| d <= Duration::from_millis(ms))
                .count()
        };
        ProbeDelivery {
            samples: self.0.len(),
            within_50_ms: within(50),
            within_100_ms: within(100),
            within_200_ms: within(200),
        }
    }
}

#[derive(Default)]
pub(crate) struct Stats {
    probes: Mutex<ProbeHistory>,
    sent: AtomicU64,
    received: AtomicU64,
    rtt_us: AtomicU64,
    remote_relay_rtt_us: AtomicU64,
    remote_relay_path: AtomicU32,
    remote_received: AtomicU64,
    connections: AtomicU32,
    datagram_metrics: OnceLock<Arc<DatagramMetrics>>,
    udp_budget: AtomicU32,
    pub(crate) udp_associations: AtomicU32,
    pub(crate) udp_oversize: AtomicU64,
    pub(crate) udp_dropped: AtomicU64,
    udp_rejected: AtomicU64,
    udp_limited: AtomicU64,
    uplink_kib: AtomicU32,
    mapping_count: AtomicU32,
    mappings: [MappingStats; MAX_MAPPINGS],
}

#[derive(Clone, Serialize)]
pub struct Counters {
    pub probe_delivery: ProbeDelivery,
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
    pub udp_send_full: u64,
    pub udp_receive_full: u64,
    pub circuit_tag: Option<String>,
    pub udp_rejected: u64,
    pub udp_limited: u64,
    pub uplink_kib: u32,
    pub mappings: Vec<MappingCounters>,
}

#[derive(Default)]
struct MappingStats {
    tx_input_bytes: AtomicU64,
    tx_encoded_bytes: AtomicU64,
    rx_payload_bytes: AtomicU64,
    compressed_frames: AtomicU64,
    compression_ns: AtomicU64,
    decompression_ns: AtomicU64,
}

#[derive(Clone, Serialize)]
pub struct MappingCounters {
    pub tx_input_bytes: u64,
    pub tx_encoded_bytes: u64,
    pub rx_payload_bytes: u64,
    pub compressed_frames: u64,
    pub compression_ns: u64,
    pub decompression_ns: u64,
}

impl MappingStats {
    fn snapshot(&self) -> MappingCounters {
        MappingCounters {
            tx_input_bytes: self.tx_input_bytes.load(Relaxed),
            tx_encoded_bytes: self.tx_encoded_bytes.load(Relaxed),
            rx_payload_bytes: self.rx_payload_bytes.load(Relaxed),
            compressed_frames: self.compressed_frames.load(Relaxed),
            compression_ns: self.compression_ns.load(Relaxed),
            decompression_ns: self.decompression_ns.load(Relaxed),
        }
    }
}

impl Stats {
    fn transferred(&self, mapping: usize, raw: usize, encoded: usize, compressed: bool) {
        self.sent.fetch_add(raw as u64, Relaxed);
        let counts = &self.mappings[mapping];
        counts.tx_input_bytes.fetch_add(raw as u64, Relaxed);
        counts.tx_encoded_bytes.fetch_add(encoded as u64, Relaxed);
        if compressed {
            counts.compressed_frames.fetch_add(1, Relaxed);
        }
    }

    pub(crate) fn delivered(&self, mapping: usize, bytes: usize) {
        self.received.fetch_add(bytes as u64, Relaxed);
        self.mappings[mapping]
            .rx_payload_bytes
            .fetch_add(bytes as u64, Relaxed);
    }

    pub(crate) fn snapshot(&self) -> Counters {
        let metrics = self.datagram_metrics.get();
        let udp_send_full = metrics.map_or(0, |m| m.send_full.load(Relaxed));
        let udp_receive_full = metrics.map_or(0, |m| m.receive_full.load(Relaxed));
        Counters {
            probe_delivery: self.probes.lock().expect("probe history").snapshot(),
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
            udp_dropped: self.udp_dropped.load(Relaxed) + udp_send_full + udp_receive_full,
            udp_send_full,
            udp_receive_full,
            circuit_tag: metrics.map(|m| m.tag.clone()),
            udp_rejected: self.udp_rejected.load(Relaxed),
            udp_limited: self.udp_limited.load(Relaxed),
            uplink_kib: self.uplink_kib.load(Relaxed),
            mappings: self.mappings[..self.mapping_count.load(Relaxed) as usize]
                .iter()
                .map(MappingStats::snapshot)
                .collect(),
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

#[derive(Clone, Copy)]
struct PipeConfig {
    mapping: usize,
    offer: MappingOffer,
    send_limit: usize,
}

struct Pipe {
    input: mpsc::Sender<Option<Payload>>,
    abort: AbortHandle,
}

pub(crate) async fn run(
    channel: Channel,
    mappings: RoomMappings,
    link: Arc<RelayLink>,
    stats: Arc<Stats>,
    datagrams: DatagramCircuit,
    crypto: DatagramCrypto,
    uplink_kib: Option<u32>,
) -> Result<()> {
    stats.uplink_kib.store(uplink_kib.unwrap_or(0), Relaxed);
    let budget = uplink_kib.map(|rate| {
        Budget::new(Policy {
            rate: rate * 1024,
            priority: 60,
            max_age: Duration::ZERO,
        })
    });
    let mapping_count = match &mappings {
        RoomMappings::Host(mappings) => mappings.len(),
        RoomMappings::Guest(mappings) => mappings.len(),
    };
    stats.mapping_count.store(mapping_count as u32, Relaxed);
    stats
        .datagram_metrics
        .get_or_init(|| Arc::clone(&datagrams.metrics));
    tokio::select! {
        result = run_tcp(channel, &mappings, link, Arc::clone(&stats), budget.as_ref()) => result,
        result = run_udp(&mappings, datagrams, crypto, stats, budget.as_ref()) => result,
    }
}

// Keep a dequeued message across select! cancellations. Inbound data and
// control messages remain serviceable while an outbound block waits for credit.
async fn paced_message(
    output: &mut mpsc::Receiver<Message>,
    pending: &mut Option<Message>,
    budget: Option<&Budget>,
) -> Option<Message> {
    if pending.is_none() {
        *pending = output.recv().await;
    }
    if let (Some(budget), Some(Message::Data(_, payload))) = (budget, pending.as_ref()) {
        // Upper bound for the Noise tag, length, variant and stream id.
        budget.reliable(payload.encoded_len() + 24).await;
    }
    pending.take()
}

async fn run_tcp(
    channel: Channel,
    mappings: &RoomMappings,
    link: Arc<RelayLink>,
    stats: Arc<Stats>,
    budget: Option<&Budget>,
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
    let (outbound, mut output) = mpsc::channel(TCP_OUTBOUND_QUEUE);
    let (accepted, mut local) = mpsc::channel(16);
    let send_limit = budget.map_or(usize::MAX, Budget::chunk);
    let mut listeners = JoinSet::new();
    if let RoomMappings::Guest(mappings) = mappings {
        for (mapping, listener) in mappings.iter().enumerate() {
            if let LocalMapping::Tcp(listener, offer) = listener {
                let listener = Arc::clone(listener);
                let config = PipeConfig {
                    mapping,
                    offer: *offer,
                    send_limit,
                };
                let accepted = accepted.clone();
                listeners.spawn(async move {
                    while let Ok((socket, _)) = listener.accept().await {
                        if accepted.send((config, socket)).await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
    }
    drop(accepted);
    let mut pending = None;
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
            Some((config, socket)) = local.recv(), if pipes.len() < MAX_STREAMS => {
                let id = next_stream;
                next_stream = next_stream.checked_add(1).ok_or_else(|| anyhow::anyhow!("游戏流标识耗尽"))?;
                write(&mut writer, &Message::Open { id, mapping: config.mapping as u8 }).await?;
                pipes.insert(id, start_pipe(&mut tasks, id, config, async { Ok(socket) }, outbound.clone(), Arc::clone(&stats)));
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
                            let rtt = started.elapsed();
                            stats.probes.lock().expect("probe history").record(Some(rtt));
                            stats.rtt_us.store(micros(rtt), Relaxed);
                            ping = None;
                        }
                    }
                    Some(Message::Open { id, mapping }) => {
                        let RoomMappings::Host(mappings) = mappings else { bail!("房主发送了无效的打开流请求"); };
                        let Some(host_map @ HostMapping::Tcp { target, .. }) = mappings.get(usize::from(mapping))
                        else { bail!("TCP 映射无效"); };
                        let target = *target;
                        let config = PipeConfig { mapping: usize::from(mapping), offer: host_map.offer(), send_limit };
                        ensure!(id > last_remote_open, "游戏流标识无效");
                        last_remote_open = id;
                        if pipes.len() == MAX_STREAMS {
                            write(&mut writer, &Message::Reset(id)).await?;
                            continue;
                        }
                        pipes.insert(id, start_pipe(
                            &mut tasks,
                            id,
                            config,
                            async move { Ok(timeout(IO_TIMEOUT, TcpStream::connect(target)).await??) },
                            outbound.clone(),
                            Arc::clone(&stats),
                        ));
                    }
                    Some(Message::Data(id, data)) => {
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
            message = paced_message(&mut output, &mut pending, budget) => {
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
                    stats.probes.lock().expect("probe history").record(None);
                    stats.rtt_us.store(0, Relaxed);
                    stats.remote_received.store(0, Relaxed);
                    stats.remote_relay_rtt_us.store(0, Relaxed);
                    stats.remote_relay_path.store(0, Relaxed);
                }
                let started = Instant::now();
                write(&mut writer, &Message::Ping {
                    id: next_ping, relay_rtt_us: link.rtt().as_micros() as u64, relay_path: link.path(), received: stats.received.load(Relaxed)
                }).await?;
                ping = Some((next_ping, started));
                next_ping = next_ping.wrapping_add(1);
            }
        }
    }
}

async fn deliver(
    pipes: &mut HashMap<u32, Pipe>,
    writer: &mut crate::secure::SecureWriter<RelayWrite>,
    id: u32,
    data: Option<Payload>,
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
    budget: Option<&Budget>,
) -> Result<()> {
    let configs: Vec<_> = match mappings {
        RoomMappings::Host(mappings) => mappings
            .iter()
            .map(|mapping| match *mapping {
                HostMapping::Tcp { .. } => None,
                HostMapping::Udp { target, .. } => Some((Side::Host(target), mapping.offer())),
            })
            .collect(),
        RoomMappings::Guest(mappings) => mappings
            .iter()
            .map(|mapping| match mapping {
                LocalMapping::Udp(socket, offer) => Some((Side::Guest(Arc::clone(socket)), *offer)),
                LocalMapping::Tcp(..) => None,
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
        inputs.push(config.map(|(side, offer)| {
            let MappingOffer::Udp { idle_seconds, .. } = offer else { unreachable!("UDP offer"); };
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
                    result = udp_mapping::run(side, index, offer.payload_limit(), Duration::from_secs(u64::from(idle_seconds)), inbound, outbound, Arc::clone(&stats)) => result,
                    result = forwarding => result,
                }
            });
            (input, offer)
        }));
    }
    drop(uplink);
    let mut tick = interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                stats.udp_budget.store(datagrams.budget().saturating_sub(OVERHEAD + UDP_RAW_HEADER) as u32 + 1, Relaxed);
            }
            message = outgoing.recv() => {
                let Some((mapping, packet)) = message else { bail!("没有可用的 UDP 映射"); };
                let index = usize::from(mapping);
                let (_, offer) = inputs[index].as_ref().expect("outgoing UDP mapping");
                let raw_len = packet.payload.len();
                let (payload, elapsed) = Payload::encode(packet.payload, offer.compression());
                stats.mappings[index].compression_ns.fetch_add(elapsed, Relaxed);
                let body = postcard::to_stdvec(&payload)?;
                if body.len() + OVERHEAD > datagrams.budget() {
                    stats.udp_oversize.fetch_add(1, Relaxed);
                    continue;
                }
                let frame = crypto.seal(mapping, packet.flow, &body)?;
                if budget.is_some_and(|b| !b.datagram(frame.len() + ID_LEN)) {
                    stats.udp_limited.fetch_add(1, Relaxed);
                    stats.udp_dropped.fetch_add(1, Relaxed);
                    continue;
                }
                match datagrams.send(&frame) {
                    Ok(()) => stats.transferred(index, raw_len, body.len(), payload.is_compressed()),
                    Err(SendFailure::Full) => {} // Already counted at the access queue.
                    Err(SendFailure::Oversize) => { stats.udp_oversize.fetch_add(1, Relaxed); }
                    Err(SendFailure::Unavailable) => { stats.udp_dropped.fetch_add(1, Relaxed); }
                }
            }
            frame = datagrams.recv() => {
                let Some(frame) = frame else { bail!("中继 UDP 通道已结束"); };
                let Ok((mapping, flow, body)) = crypto.open(&frame) else {
                    stats.udp_rejected.fetch_add(1, Relaxed);
                    continue;
                };
                let index = usize::from(mapping);
                let Some((input, offer)) = inputs.get(index).and_then(Option::as_ref) else {
                    stats.udp_rejected.fetch_add(1, Relaxed);
                    continue;
                };
                let Ok((payload, [])) = postcard::take_from_bytes::<Payload>(&body) else {
                    stats.udp_rejected.fetch_add(1, Relaxed);
                    continue;
                };
                let Ok((payload, elapsed)) = payload.decode(offer.compression(), offer.payload_limit()) else {
                    stats.udp_rejected.fetch_add(1, Relaxed);
                    continue;
                };
                stats.mappings[index].decompression_ns.fetch_add(elapsed, Relaxed);
                if input.try_send(Packet { flow, payload }).is_err() {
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
    config: PipeConfig,
    socket: impl Future<Output = Result<TcpStream>> + Send + 'static,
    output: mpsc::Sender<Message>,
    stats: Arc<Stats>,
) -> Pipe {
    let (input, receiver) = mpsc::channel(16);
    let abort = tasks.spawn(async move {
        let result = match socket.await {
            Ok(socket) => forward_socket(id, config, socket, output, receiver, stats).await,
            Err(error) => Err(error),
        };
        (id, result)
    });
    Pipe { input, abort }
}

async fn forward_socket(
    id: u32,
    config: PipeConfig,
    socket: TcpStream,
    output: mpsc::Sender<Message>,
    mut input: mpsc::Receiver<Option<Payload>>,
    stats: Arc<Stats>,
) -> Result<()> {
    socket.set_nodelay(true)?;
    let (mut reader, mut writer) = socket.into_split();
    let limit = config.offer.payload_limit();
    let compression = config.offer.compression();
    let counts = &stats.mappings[config.mapping];
    let send = async {
        let mut buffer = vec![0; limit.min(config.send_limit)];
        loop {
            let size = reader.read(&mut buffer).await?;
            if size == 0 {
                output.send(Message::End(id)).await?;
                return Ok(());
            }
            let (data, elapsed) = Payload::encode(buffer[..size].to_vec(), compression);
            let encoded = data.encoded_len();
            let compressed = data.is_compressed();
            counts.compression_ns.fetch_add(elapsed, Relaxed);
            output.send(Message::Data(id, data)).await?;
            stats.transferred(config.mapping, size, encoded, compressed);
        }
    };
    let receive = async {
        while let Some(Some(data)) = input.recv().await {
            let (data, elapsed) = data.decode(compression, limit)?;
            ensure!(!data.is_empty(), "TCP 数据块为空");
            counts.decompression_ns.fetch_add(elapsed, Relaxed);
            writer.write_all(&data).await?;
            stats.delivered(config.mapping, data.len());
        }
        writer.shutdown().await?;
        Ok(())
    };
    tokio::try_join!(send, receive).map(|_: ((), ())| ())
}

#[test]
fn probe_deadlines_include_timeouts_and_evict_old_samples() {
    let mut history = ProbeHistory::default();
    assert_eq!(history.snapshot().samples, 0);
    for ms in [50, 100, 200, 201] {
        history.record(Some(Duration::from_millis(ms)));
    }
    history.record(None);
    let result = history.snapshot();
    assert_eq!(result.samples, 5);
    assert_eq!(
        (
            result.within_50_ms,
            result.within_100_ms,
            result.within_200_ms
        ),
        (1, 2, 3)
    );
    for _ in 0..56 {
        history.record(None);
    }
    let result = history.snapshot();
    assert_eq!(
        (result.samples, result.within_50_ms, result.within_200_ms),
        (60, 0, 2)
    );
}

#[tokio::test]
async fn interrupted_upload_wait_keeps_data_before_end() {
    let budget = Budget::new(Policy {
        rate: 32 * 1024,
        priority: 60,
        max_age: Duration::ZERO,
    });
    let (tx, mut rx) = mpsc::channel(2);
    tx.try_send(Message::Data(7, Payload::Raw(vec![1; 4096])))
        .unwrap();
    tx.try_send(Message::End(7)).unwrap();
    let mut pending = None;
    budget.reliable(8192).await;
    tokio::select! {
        biased;
        _ = paced_message(&mut rx, &mut pending, Some(&budget)) => panic!("missing backpressure"),
        _ = std::future::ready(()) => {}
    }
    assert!(pending.is_some());
    assert!(
        matches!(paced_message(&mut rx, &mut pending, Some(&budget)).await,
        Some(Message::Data(7, Payload::Raw(data))) if data == vec![1; 4096])
    );
    assert!(matches!(
        paced_message(&mut rx, &mut pending, Some(&budget)).await,
        Some(Message::End(7))
    ));
}

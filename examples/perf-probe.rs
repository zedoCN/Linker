use std::{fs, net::SocketAddr, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use linker::{
    identity::Identity,
    mapping::{Compression, HostMapping, MAX_TCP_CHUNK, MIN_TCP_CHUNK},
    relay::{RelayLimits, RelayPath, WireCounters, quic_endpoint, serve_mixed, tls_server},
    room::{MemberSnapshot, RelayOptions, RelayPolicy, RoomGuest, RoomHost},
};
use rcgen::{CertifiedKey, generate_simple_self_signed};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Semaphore,
    task::JoinSet,
    time::{Instant, sleep_until, timeout},
};

const USAGE: &str = "perf-probe [--path quic|mixed|both] [--corpus repeated|random|both] \
[--limit-kib 1024] [--seconds 2] [--streams 3] [--chunk 8192] \
[--compression off|lz4|both] [--min-bytes 256]\n\
perf-probe --target <TCP 回显地址> [--corpus repeated|random|both] [--seconds 2] [--streams 3]";
const BLOCK_BYTES: usize = 32 * 1024;
const IN_FLIGHT_BLOCKS: usize = 4;
const PING_BYTES: usize = 64;
const PING_INTERVAL: Duration = Duration::from_millis(20);
const IDLE: Duration = Duration::from_secs(1);
const IO_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy)]
enum Path {
    Quic,
    Mixed,
}

impl Path {
    fn name(self) -> &'static str {
        match self {
            Self::Quic => "quic/quic",
            Self::Mixed => "quic/tcp-tls",
        }
    }

    fn guest_policy(self) -> RelayPolicy {
        match self {
            Self::Quic => RelayPolicy::PreferUdp,
            Self::Mixed => RelayPolicy::TcpOnly,
        }
    }

    fn guest_path(self) -> RelayPath {
        match self {
            Self::Quic => RelayPath::Quic,
            Self::Mixed => RelayPath::Tcp,
        }
    }
}

#[derive(Clone, Copy)]
enum Corpus {
    Repeated,
    Random,
}

impl Corpus {
    fn name(self) -> &'static str {
        match self {
            Self::Repeated => "repeated",
            Self::Random => "random",
        }
    }

    fn block(self, stream: usize) -> Vec<u8> {
        let mut bytes = vec![0; BLOCK_BYTES];
        match self {
            Self::Repeated => {
                for (index, byte) in bytes.iter_mut().enumerate() {
                    *byte = ((stream + index) % 16) as u8;
                }
            }
            Self::Random => {
                // Fixed SplitMix64 stream makes the high-entropy workload reproducible.
                let mut state = stream as u64;
                for word in bytes.chunks_exact_mut(8) {
                    state = state.wrapping_add(0x9e3779b97f4a7c15);
                    let mut mixed = state;
                    mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
                    mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d049bb133111eb);
                    word.copy_from_slice(&(mixed ^ (mixed >> 31)).to_be_bytes());
                }
            }
        }
        bytes
    }
}

#[derive(Clone, Copy)]
enum Codec {
    Off,
    Lz4,
}

impl Codec {
    fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Lz4 => "lz4",
        }
    }

    fn policy(self, min_bytes: u16) -> Compression {
        match self {
            Self::Off => Compression::Off,
            Self::Lz4 => Compression::Lz4 { min_bytes },
        }
    }
}

struct Settings {
    target: Option<SocketAddr>,
    paths: Vec<Path>,
    corpora: Vec<Corpus>,
    bandwidth: u32,
    duration: Duration,
    streams: usize,
    chunks: Vec<u16>,
    codecs: Vec<Codec>,
    min_bytes: u16,
}

impl Settings {
    fn parse() -> Result<Option<Self>> {
        let mut settings = Self {
            target: None,
            paths: vec![Path::Quic, Path::Mixed],
            corpora: vec![Corpus::Repeated, Corpus::Random],
            bandwidth: 1024 * 1024,
            duration: Duration::from_secs(2),
            streams: 3,
            chunks: vec![8192],
            codecs: vec![Codec::Off],
            min_bytes: 256,
        };
        let mut args = std::env::args().skip(1);
        let mut local_option = None;
        while let Some(flag) = args.next() {
            if flag == "--help" {
                println!("{USAGE}");
                return Ok(None);
            }
            let value = args.next().context(USAGE)?;
            if matches!(
                flag.as_str(),
                "--path" | "--limit-kib" | "--chunk" | "--compression" | "--min-bytes"
            ) {
                local_option = Some(flag.clone());
            }
            match flag.as_str() {
                "--target" => {
                    let target = value.parse::<SocketAddr>().context("无效的 TCP 回显地址")?;
                    ensure!(
                        target.port() != 0 && !target.ip().is_unspecified(),
                        "TCP 回显地址需指定有效的 IP 和端口"
                    );
                    settings.target = Some(target);
                }
                "--path" => {
                    settings.paths = match value.as_str() {
                        "quic" => vec![Path::Quic],
                        "mixed" => vec![Path::Mixed],
                        "both" => vec![Path::Quic, Path::Mixed],
                        _ => bail!("{USAGE}"),
                    };
                }
                "--corpus" => {
                    settings.corpora = match value.as_str() {
                        "repeated" => vec![Corpus::Repeated],
                        "random" => vec![Corpus::Random],
                        "both" => vec![Corpus::Repeated, Corpus::Random],
                        _ => bail!("{USAGE}"),
                    };
                }
                "--limit-kib" => {
                    let kib = value.parse::<u32>()?;
                    ensure!(
                        (256..=16_384).contains(&kib),
                        "限速需在 256 到 16384 KiB/s 之间"
                    );
                    settings.bandwidth = kib * 1024;
                }
                "--seconds" => {
                    let seconds = value.parse::<u64>()?;
                    ensure!((1..=30).contains(&seconds), "持续时间需在 1 到 30 秒之间");
                    settings.duration = Duration::from_secs(seconds);
                }
                "--chunk" => {
                    let chunks = value
                        .split(',')
                        .map(str::parse)
                        .collect::<std::result::Result<Vec<u16>, _>>()?;
                    ensure!(
                        (1..=4).contains(&chunks.len()),
                        "需指定 1 到 4 个逗号分隔的 TCP 块尺寸"
                    );
                    ensure!(
                        chunks
                            .iter()
                            .all(|n| (MIN_TCP_CHUNK..=MAX_TCP_CHUNK).contains(n)),
                        "TCP 块尺寸需在 {MIN_TCP_CHUNK} 到 {MAX_TCP_CHUNK} 字节之间"
                    );
                    settings.chunks = chunks;
                }
                "--compression" => {
                    settings.codecs = match value.as_str() {
                        "off" => vec![Codec::Off],
                        "lz4" => vec![Codec::Lz4],
                        "both" => vec![Codec::Off, Codec::Lz4],
                        _ => bail!("{USAGE}"),
                    };
                }
                "--min-bytes" => settings.min_bytes = value.parse()?,
                "--streams" => {
                    settings.streams = value.parse()?;
                    ensure!(
                        (2..=8).contains(&settings.streams),
                        "压测并发需在 2 到 8 条之间"
                    );
                }
                _ => bail!("{USAGE}"),
            }
        }
        if let (Some(_), Some(flag)) = (settings.target, local_option) {
            bail!("{flag} 仅适用于本地模拟压测，已有映射的设置请在 Linker 中修改");
        }
        if settings
            .codecs
            .iter()
            .any(|codec| matches!(codec, Codec::Lz4))
        {
            ensure!(
                settings
                    .chunks
                    .iter()
                    .all(|chunk| (1..=*chunk).contains(&settings.min_bytes)),
                "压缩门槛需在 1 字节到最小 TCP 块尺寸之间"
            );
        }
        Ok(Some(settings))
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let Some(settings) = Settings::parse()? else {
        return Ok(());
    };
    if let Some(target) = settings.target {
        println!(
            "scope=target target={target} load_ms={} streams={} ping_bytes={} ping_interval_ms={}",
            settings.duration.as_millis(),
            settings.streams,
            PING_BYTES,
            PING_INTERVAL.as_millis(),
        );
        for &corpus in &settings.corpora {
            let prefix = format!("target={target} corpus={}", corpus.name());
            timeout(
                settings.duration + Duration::from_secs(20),
                measure_target(target, &settings, corpus, &prefix, || Ok(None)),
            )
            .await
            .context("整轮压测超时")??;
        }
        return Ok(());
    }
    println!(
        "scope=loopback relay_limit_Bps_per_direction={} load_ms={} streams={} ping_bytes={} ping_interval_ms={}",
        settings.bandwidth,
        settings.duration.as_millis(),
        settings.streams,
        PING_BYTES,
        PING_INTERVAL.as_millis(),
    );
    for &path in &settings.paths {
        for &corpus in &settings.corpora {
            for &chunk in &settings.chunks {
                for &codec in &settings.codecs {
                    timeout(
                        settings.duration + Duration::from_secs(20),
                        measure(&settings, path, corpus, chunk, codec),
                    )
                    .await
                    .context("整轮压测超时")??;
                }
            }
        }
    }
    Ok(())
}

async fn measure(
    settings: &Settings,
    path: Path,
    corpus: Corpus,
    chunk: u16,
    codec: Codec,
) -> Result<()> {
    let CertifiedKey { cert, signing_key } = generate_simple_self_signed(vec!["127.0.0.1".into()])?;
    let fixture = tempfile::tempdir()?;
    let cert_path = fixture.path().join("cert.pem");
    let key_path = fixture.path().join("key.pem");
    fs::write(&cert_path, cert.pem())?;
    fs::write(&key_path, signing_key.serialize_pem())?;
    let tls = tls_server(&cert_path, &key_path, &[])?;
    let quic = quic_endpoint("127.0.0.1:0".parse()?, tls.clone())?;
    let relay_address = quic.local_addr()?;
    let tcp = TcpListener::bind(relay_address).await?;
    let limits = RelayLimits {
        bytes_per_second_per_direction: settings.bandwidth,
        ..RelayLimits::default()
    };
    let mut tasks = JoinSet::new();
    tasks.spawn(serve_mixed(quic, tcp, tls, limits));
    let server = TcpListener::bind("127.0.0.1:0").await?;
    let target = server.local_addr()?;
    tasks.spawn(echo_server(server));
    let options = RelayOptions {
        trust: vec![cert.der().clone()],
        policy: RelayPolicy::PreferUdp,
        ..Default::default()
    };
    let host = RoomHost::open_mappings(
        Arc::new(Identity::generate()?),
        relay_address.to_string(),
        vec![HostMapping::Tcp {
            target,
            chunk_bytes: chunk,
            compression: codec.policy(settings.min_bytes),
        }],
        None,
        options.clone(),
    )
    .await?;
    let invite = host.invitation()?.context("房间没有可用的邀请")?;
    let guest = RoomGuest::join_with(
        Arc::new(Identity::generate()?),
        &invite,
        0,
        RelayOptions {
            policy: path.guest_policy(),
            ..options
        },
    )
    .await?;
    let prefix = format!(
        "path={} corpus={} chunk_bytes={chunk} compression={} min_bytes={}",
        path.name(),
        corpus.name(),
        codec.name(),
        settings.min_bytes,
    );
    measure_target(guest.address(), settings, corpus, &prefix, || {
        ensure!(
            host.link_snapshot().path == Some(RelayPath::Quic)
                && guest.link_snapshot().path == Some(path.guest_path()),
            "实际线路与压测配置不匹配"
        );
        endpoint_sample(&host, &guest).map(Some)
    })
    .await
}

async fn measure_target(
    target: SocketAddr,
    settings: &Settings,
    corpus: Corpus,
    prefix: &str,
    sample: impl Fn() -> Result<Option<EndpointSample>>,
) -> Result<()> {
    let mut latency_socket = connect(target).await?;
    ping(&mut latency_socket, 0).await?;
    let idle_started = Instant::now();
    let idle_before = sample()?;
    let idle = latency_samples(&mut latency_socket, idle_started + IDLE, 1).await?;
    print_latency(prefix, "idle", idle);
    if let (Some(before), Some(after)) = (idle_before, sample()?) {
        after.print_delta(&before, prefix, "idle")?;
    }

    let mut streams = Vec::with_capacity(settings.streams);
    for _ in 0..settings.streams {
        streams.push(connect(target).await?);
    }
    let started = Instant::now();
    let before = sample()?;
    let deadline = started + settings.duration;
    let mut workers = JoinSet::new();
    for (index, stream) in streams.into_iter().enumerate() {
        workers.spawn(load(stream, index, corpus, deadline));
    }
    let latency = latency_samples(&mut latency_socket, deadline, 1 << 32);
    let collect = async {
        let mut bytes_inside = 0;
        let mut bytes_total = 0;
        while let Some(result) = workers.join_next().await {
            let (inside, total) = result??;
            bytes_inside += inside;
            bytes_total += total;
        }
        Ok::<_, anyhow::Error>((bytes_inside, bytes_total))
    };
    let (loaded, (inside, total)) = tokio::try_join!(latency, collect)?;
    // Exclude the small probe and the drain period from the load-window goodput.
    let goodput = inside as f64 / settings.duration.as_secs_f64();
    print_latency(prefix, "loaded", loaded);
    println!(
        "{prefix} confirmed_payload_B_per_direction={inside} verified_payload_B_per_direction_with_drain={total} goodput_Bps_per_direction={goodput:.0} elapsed_with_drain_ms={}",
        started.elapsed().as_millis(),
    );
    if let (Some(before), Some(after)) = (before, sample()?) {
        after.print_delta(&before, prefix, "loaded_with_drain")?;
    }
    Ok(())
}

struct EndpointSample {
    host_wire: WireCounters,
    guest_wire: WireCounters,
    host_mapping: MemberSnapshot,
    guest_mapping: MemberSnapshot,
}

fn endpoint_sample(host: &RoomHost, guest: &RoomGuest) -> Result<EndpointSample> {
    let guest_mapping = guest.snapshot();
    let host_mapping = host
        .snapshot()
        .into_iter()
        .find(|member| member.id == guest_mapping.id)
        .context("房主缺少压测成员样本")?;
    Ok(EndpointSample {
        host_wire: host.link_snapshot().wire.context("房主线路缺少字节样本")?,
        guest_wire: guest
            .link_snapshot()
            .wire
            .context("加入端线路缺少字节样本")?,
        host_mapping,
        guest_mapping,
    })
}

impl EndpointSample {
    fn print_delta(&self, from: &Self, prefix: &str, state: &str) -> Result<()> {
        for (side, wire_before, wire_after, app_before, app_after) in [
            (
                "host",
                &from.host_wire,
                &self.host_wire,
                &from.host_mapping,
                &self.host_mapping,
            ),
            (
                "guest",
                &from.guest_wire,
                &self.guest_wire,
                &from.guest_mapping,
                &self.guest_mapping,
            ),
        ] {
            let a = app_before
                .counters
                .mappings
                .first()
                .context("缺少压测映射的起始样本")?;
            let b = app_after
                .counters
                .mappings
                .first()
                .context("缺少压测映射的结束样本")?;
            let lost = match (wire_before.lost_packets, wire_after.lost_packets) {
                (Some(a), Some(b)) => delta(a, b)?.to_string(),
                _ => "n/a".into(),
            };
            println!(
                "{prefix} state={state} side={side} wire_sent_B={} wire_received_B={} lost_quic_packets={lost} \
                tx_input_B={} tx_encoded_B={} rx_payload_B={} compressed_frames={} compression_ns={} decompression_ns={}",
                delta(wire_before.sent, wire_after.sent)?,
                delta(wire_before.received, wire_after.received)?,
                delta(a.tx_input_bytes, b.tx_input_bytes)?,
                delta(a.tx_encoded_bytes, b.tx_encoded_bytes)?,
                delta(a.rx_payload_bytes, b.rx_payload_bytes)?,
                delta(a.compressed_frames, b.compressed_frames)?,
                delta(a.compression_ns, b.compression_ns)?,
                delta(a.decompression_ns, b.decompression_ns)?,
            );
        }
        Ok(())
    }
}

fn delta(from: u64, to: u64) -> Result<u64> {
    to.checked_sub(from).context("测量期间累计计数器发生重置")
}

async fn connect(address: SocketAddr) -> Result<TcpStream> {
    let socket = timeout(IO_TIMEOUT, TcpStream::connect(address))
        .await
        .context("无法及时连接本地映射")??;
    socket.set_nodelay(true)?;
    Ok(socket)
}

async fn echo_server(listener: TcpListener) {
    let mut games = JoinSet::new();
    while let Ok((mut socket, _)) = listener.accept().await {
        while games.try_join_next().is_some() {}
        games.spawn(async move {
            socket.set_nodelay(true)?;
            let (mut reader, mut writer) = socket.split();
            tokio::io::copy(&mut reader, &mut writer).await?;
            writer.shutdown().await
        });
    }
}

async fn ping(socket: &mut TcpStream, seq: u64) -> Result<f64> {
    let mut payload = [0x51; PING_BYTES];
    payload[..8].copy_from_slice(&seq.to_be_bytes());
    let mut echoed = [0; PING_BYTES];
    let sent = Instant::now();
    timeout(IO_TIMEOUT, async {
        socket.write_all(&payload).await?;
        socket.read_exact(&mut echoed).await
    })
    .await
    .with_context(|| format!("小包探测 {seq} 没有及时回显"))??;
    let rtt_ms = sent.elapsed().as_secs_f64() * 1000.0;
    ensure!(echoed == payload, "小包探测 {seq} 回显内容错误");
    Ok(rtt_ms)
}

async fn latency_samples(
    socket: &mut TcpStream,
    deadline: Instant,
    mut seq: u64,
) -> Result<Vec<f64>> {
    let mut samples = Vec::new();
    while Instant::now() < deadline {
        let started = Instant::now();
        samples.push(ping(socket, seq).await?);
        seq += 1;
        sleep_until((started + PING_INTERVAL).min(deadline)).await;
    }
    ensure!(!samples.is_empty(), "没有采集到延迟样本");
    Ok(samples)
}

fn print_latency(prefix: &str, state: &str, mut samples: Vec<f64>) {
    samples.sort_unstable_by(f64::total_cmp);
    let count = samples.len();
    let percentile = |percent| samples[(count * percent as usize).div_ceil(100) - 1];
    println!(
        "{prefix} state={state} samples={count} rtt_p50_ms={:.3} rtt_p95_ms={:.3} rtt_max_ms={:.3}",
        percentile(50),
        percentile(95),
        samples[count - 1],
    );
}

async fn load(
    mut socket: TcpStream,
    index: usize,
    corpus: Corpus,
    deadline: Instant,
) -> Result<(u64, u64)> {
    let allows = Semaphore::new(IN_FLIGHT_BLOCKS);
    let mut payload = corpus.block(index);
    let expected = payload.clone();
    let (mut reader, mut writer) = socket.split();
    let send = async {
        let mut seq = 0u64;
        while Instant::now() < deadline {
            let permit = allows.acquire().await?;
            if Instant::now() >= deadline {
                break;
            }
            payload[..8].copy_from_slice(&seq.to_be_bytes());
            writer.write_all(&payload).await?;
            permit.forget();
            seq += 1;
        }
        writer.shutdown().await?;
        Ok::<_, anyhow::Error>(seq)
    };
    let receive = async {
        let mut seq = 0u64;
        let mut inside = 0u64;
        let mut block = vec![0; BLOCK_BYTES];
        while reader.read(&mut block[..1]).await? != 0 {
            reader.read_exact(&mut block[1..]).await?;
            ensure!(
                block[..8] == seq.to_be_bytes() && block[8..] == expected[8..],
                "负载流 {index} 的第 {seq} 块回显错误"
            );
            seq += 1;
            if Instant::now() <= deadline {
                inside += 1;
            }
            allows.add_permits(1);
        }
        Ok::<_, anyhow::Error>((inside, seq))
    };
    let (sent, (inside, received)) = tokio::try_join!(send, receive)?;
    ensure!(
        sent > 0 && sent == received,
        "负载流 {index} 的收发数量不一致"
    );
    Ok((inside * BLOCK_BYTES as u64, received * BLOCK_BYTES as u64))
}

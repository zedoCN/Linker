use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use tokio::{
    net::UdpSocket,
    task::JoinSet,
    time::{Instant, timeout_at},
};

const MAGIC: &[u8; 4] = b"LKUP";
const HEADER: usize = 20;
const MAX_PAYLOAD: usize = 65_507;
const DEFAULT_SIZES: &[usize] = &[20, 21, 64, 257, 1151, 1200];
const USAGE: &str = "udp-probe serve <监听地址> | udp-probe probe <目标地址> [每来源轮数] [单轮超时毫秒] [来源数] [逗号分隔的数据报字节数]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Tag {
    run: u64,
    source: u32,
    sequence: u32,
}

impl Tag {
    fn read(packet: &[u8]) -> Option<Self> {
        let header = packet.get(..HEADER)?;
        (header.get(..4)? == MAGIC).then(|| Self {
            run: u64::from_be_bytes(header[4..12].try_into().expect("tag length")),
            source: u32::from_be_bytes(header[12..16].try_into().expect("tag length")),
            sequence: u32::from_be_bytes(header[16..20].try_into().expect("tag length")),
        })
    }

    fn packet(self, size: usize) -> Vec<u8> {
        let mut packet = Vec::with_capacity(size);
        packet.extend_from_slice(MAGIC);
        packet.extend_from_slice(&self.run.to_be_bytes());
        packet.extend_from_slice(&self.source.to_be_bytes());
        packet.extend_from_slice(&self.sequence.to_be_bytes());
        let mut sample = self.run ^ (u64::from(self.source) << 32) ^ u64::from(self.sequence);
        for _ in HEADER..size {
            sample = sample
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            packet.push((sample >> 32) as u8);
        }
        packet
    }
}

struct Settings {
    rounds: u32,
    budget: Duration,
    sources: u32,
    sizes: Vec<usize>,
}

#[derive(Debug)]
struct Report {
    local: SocketAddr,
    source: u32,
    sent: u32,
    timed_out: u32,
    outdated: u32,
    sent_bytes: usize,
    received_bytes: usize,
    samples: Vec<f64>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let mode = args.next();
    if mode.as_deref() == Some("--help") {
        println!("{USAGE}");
        return Ok(());
    }
    let address: SocketAddr = args.next().context(USAGE)?.parse()?;
    match mode.as_deref() {
        Some("serve") if args.next().is_none() => {
            let socket = UdpSocket::bind(address).await?;
            println!("udp echo listening on {}", socket.local_addr()?);
            echo(&socket, true).await
        }
        Some("probe") => {
            let rounds = args
                .next()
                .map(|value| value.parse())
                .transpose()?
                .unwrap_or(64);
            let milliseconds = args
                .next()
                .map(|value| value.parse())
                .transpose()?
                .unwrap_or(500);
            let sources = args
                .next()
                .map(|value| value.parse())
                .transpose()?
                .unwrap_or(2);
            let sizes = args.next().map_or_else(
                || Ok(DEFAULT_SIZES.to_vec()),
                |list| list.split(',').map(str::parse::<usize>).collect(),
            )?;
            ensure!(args.next().is_none(), "{USAGE}");
            ensure!((1..=10_000).contains(&rounds), "每来源轮数须为 1 到 10000");
            ensure!(
                (1..=60_000).contains(&milliseconds),
                "单轮超时须为 1 到 60000 毫秒"
            );
            ensure!((1..=16).contains(&sources), "来源数须为 1 到 16");
            ensure!(
                !sizes.is_empty()
                    && sizes
                        .iter()
                        .all(|size| (HEADER..=MAX_PAYLOAD).contains(size)),
                "数据报大小须为 {HEADER} 到 {MAX_PAYLOAD} 字节",
            );
            let settings = Settings {
                rounds,
                budget: Duration::from_millis(milliseconds),
                sources,
                sizes,
            };
            let reports = probe(address, &settings, true).await?;
            let mut timed_out = 0;
            for report in reports {
                timed_out += report.timed_out;
                report.print();
            }
            ensure!(timed_out == 0, "{timed_out} 个 UDP 数据报等待回显超时");
            Ok(())
        }
        _ => bail!("{USAGE}"),
    }
}

async fn echo(socket: &UdpSocket, trace: bool) -> Result<()> {
    let mut buffer = vec![0; u16::MAX as usize + 1];
    loop {
        let (length, peer) = socket.recv_from(&mut buffer).await?;
        let data = &buffer[..length];
        let Some(tag) = Tag::read(data) else {
            continue;
        };
        if trace {
            println!(
                "recv peer={peer} run={:016x} source={} seq={} bytes={length}",
                tag.run, tag.source, tag.sequence
            );
        }
        match socket.send_to(data, peer).await {
            Ok(sent) if sent == length && trace => {
                println!(
                    "send peer={peer} run={:016x} source={} seq={} bytes={sent}",
                    tag.run, tag.source, tag.sequence
                );
            }
            Ok(sent) if sent != length => eprintln!("echo peer={peer} tx={sent} expected={length}"),
            Err(error) => eprintln!("echo peer={peer} failed: {error}"),
            _ => {}
        }
    }
}

async fn probe(address: SocketAddr, settings: &Settings, trace: bool) -> Result<Vec<Report>> {
    let mut random = [0; 8];
    getrandom::fill(&mut random).map_err(|error| anyhow::anyhow!("无法生成探测标识：{error}"))?;
    let run = u64::from_be_bytes(random);
    let bind = if address.is_ipv4() {
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))
    } else {
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0))
    };
    let mut sockets = Vec::with_capacity(settings.sources as usize);
    for _ in 0..settings.sources {
        let socket = UdpSocket::bind(bind).await?;
        socket.connect(address).await?;
        sockets.push(socket);
    }
    let mut tasks = JoinSet::new();
    for (source, socket) in sockets.into_iter().enumerate() {
        tasks.spawn(probe_source(
            socket,
            run,
            source as u32,
            settings.rounds,
            settings.sizes.clone(),
            settings.budget,
            trace,
        ));
    }
    let mut reports = Vec::new();
    while let Some(report) = tasks.join_next().await {
        reports.push(report??);
    }
    reports.sort_unstable_by_key(|report| report.source);
    let endpoints: BTreeSet<_> = reports.iter().map(|report| report.local).collect();
    ensure!(
        endpoints.len() == reports.len(),
        "不同探测来源使用了相同套接字地址"
    );
    Ok(reports)
}

async fn probe_source(
    socket: UdpSocket,
    run: u64,
    source: u32,
    rounds: u32,
    sizes: Vec<usize>,
    budget: Duration,
    trace: bool,
) -> Result<Report> {
    let local = socket.local_addr()?;
    let mut report = Report {
        local,
        source,
        sent: 0,
        timed_out: 0,
        outdated: 0,
        sent_bytes: 0,
        received_bytes: 0,
        samples: Vec::with_capacity(rounds as usize),
    };
    let mut buffer = vec![0; u16::MAX as usize + 1];
    for sequence in 0..rounds {
        let tag = Tag {
            run,
            source,
            sequence,
        };
        let request = tag.packet(sizes[sequence as usize % sizes.len()]);
        let started = Instant::now();
        let deadline = started + budget;
        let sent = timeout_at(deadline, socket.send(&request))
            .await
            .context("UDP 发送超时")??;
        ensure!(sent == request.len(), "UDP 数据报发送不完整");
        report.sent += 1;
        report.sent_bytes += sent;
        let received = loop {
            if Instant::now() >= deadline {
                break None;
            }
            let length = match timeout_at(deadline, socket.recv(&mut buffer)).await {
                Ok(result) => result?,
                Err(_) => break None,
            };
            let response = &buffer[..length];
            let replied = Tag::read(response).context("回显缺少完整的 UDP 探测头")?;
            ensure!(
                replied.run == run && replied.source == source,
                "UDP 来源或探测标识不匹配，期望 {tag:?}，收到 {replied:?}",
            );
            ensure!(
                replied.sequence <= sequence,
                "UDP 回显序号超前，期望 {sequence}，收到 {}",
                replied.sequence
            );
            if replied.sequence < sequence {
                ensure!(
                    response == replied.packet(sizes[replied.sequence as usize % sizes.len()]),
                    "迟到或重复的 UDP 数据报内容或长度不匹配，来源 {source}，序号 {}",
                    replied.sequence,
                );
                report.outdated += 1;
                if trace {
                    println!(
                        "source={source} seq={} rx={length} status=late_or_duplicate",
                        replied.sequence
                    );
                }
                continue;
            }
            ensure!(
                response == request,
                "UDP 数据报内容或长度不匹配，来源 {source}，序号 {sequence}，已发 {sent} 字节，收到 {length} 字节",
            );
            break Some(length);
        };
        if let Some(length) = received {
            let elapsed = started.elapsed().as_secs_f64() * 1000.0;
            report.received_bytes += length;
            report.samples.push(elapsed);
            if trace {
                println!(
                    "source={source} seq={sequence} tx={sent} rx={length} rtt_ms={elapsed:.3}"
                );
            }
        } else {
            report.timed_out += 1;
            if trace {
                println!("source={source} seq={sequence} tx={sent} status=timeout");
            }
        }
    }
    report.samples.sort_unstable_by(f64::total_cmp);
    Ok(report)
}

impl Report {
    fn print(&self) {
        print!(
            "source={} bind={} sent={} received={} timeout={} late_or_duplicate={} tx_bytes={} rx_bytes={}",
            self.source,
            self.local,
            self.sent,
            self.samples.len(),
            self.timed_out,
            self.outdated,
            self.sent_bytes,
            self.received_bytes,
        );
        if !self.samples.is_empty() {
            let percentile = |p: usize| self.samples[(self.samples.len() * p).div_ceil(100) - 1];
            print!(
                " p50_ms={:.3} p95_ms={:.3} max_ms={:.3}",
                percentile(50),
                percentile(95),
                percentile(100)
            );
        }
        println!();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(rounds: u32, sources: u32, timeout_ms: u64) -> Settings {
        Settings {
            rounds,
            sources,
            budget: Duration::from_millis(timeout_ms),
            sizes: DEFAULT_SIZES.to_vec(),
        }
    }

    #[tokio::test]
    async fn echo_preserves_datagram_boundaries_across_sources() -> Result<()> {
        let socket = UdpSocket::bind("127.0.0.1:0").await?;
        let address = socket.local_addr()?;
        let server = tokio::spawn(async move { echo(&socket, false).await });
        let reports = probe(address, &settings(12, 3, 1000), false).await?;
        server.abort();
        assert_eq!(reports.len(), 3);
        for (index, report) in reports.iter().enumerate() {
            assert_eq!(report.source, index as u32);
            assert_eq!(report.sent, 12);
            assert_eq!(report.samples.len(), 12);
            assert_eq!(report.timed_out, 0);
            assert_eq!(report.outdated, 0);
            assert_eq!(report.sent_bytes, 2 * DEFAULT_SIZES.iter().sum::<usize>());
            assert_eq!(report.received_bytes, report.sent_bytes);
        }
        Ok(())
    }

    #[tokio::test]
    async fn detects_cross_source_truncation_and_corruption() -> Result<()> {
        for (offset, reason) in [
            (Some(15), "来源或探测标识不匹配"),
            (Some(20), "内容或长度不匹配"),
            (None, "内容或长度不匹配"),
        ] {
            let socket = UdpSocket::bind("127.0.0.1:0").await?;
            let address = socket.local_addr()?;
            let responder = tokio::spawn(async move {
                let mut packet = [0; 256];
                let (length, peer) = socket.recv_from(&mut packet).await?;
                if let Some(offset) = offset {
                    packet[offset] ^= 1;
                    socket.send_to(&packet[..length], peer).await?;
                } else {
                    socket.send_to(&packet[..length - 1], peer).await?;
                }
                Ok::<(), std::io::Error>(())
            });
            let mut config = settings(1, 1, 1000);
            config.sizes = vec![64];
            let error = probe(address, &config, false).await.unwrap_err();
            responder.await??;
            assert!(error.to_string().contains(reason), "{error}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn records_timeout_and_ignores_late_replies() -> Result<()> {
        let socket = UdpSocket::bind("127.0.0.1:0").await?;
        let address = socket.local_addr()?;
        let responder = tokio::spawn(async move {
            let mut first = [0; 256];
            let mut second = [0; 256];
            let (first_length, first_peer) = socket.recv_from(&mut first).await?;
            let (second_length, second_peer) = socket.recv_from(&mut second).await?;
            assert_eq!(first_peer, second_peer);
            socket.send_to(&first[..first_length], first_peer).await?;
            socket
                .send_to(&second[..second_length], second_peer)
                .await?;
            Ok::<(), std::io::Error>(())
        });
        let reports = probe(address, &settings(2, 1, 100), false).await?;
        responder.await??;
        let report = &reports[0];
        assert_eq!(report.timed_out, 1);
        assert_eq!(report.outdated, 1);
        assert_eq!(report.samples.len(), 1);
        assert_eq!(report.received_bytes, DEFAULT_SIZES[1]);
        Ok(())
    }
}

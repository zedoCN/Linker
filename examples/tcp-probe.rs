use std::{net::SocketAddr, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::{Instant, timeout},
};

const SIZES: [usize; 7] = [1, 17, 257, 1151, 8191, 8192, 8193];
const BURST_BYTES: usize = 128 * 1024;
const USAGE: &str = "tcp-probe serve <监听地址> | tcp-probe probe <目标地址> [轮数] [单轮超时毫秒]";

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
            let listener = TcpListener::bind(address).await?;
            println!("echo listening on {}", listener.local_addr()?);
            loop {
                let (socket, peer) = listener.accept().await?;
                tokio::spawn(async move {
                    if let Err(error) = echo(socket, true).await {
                        eprintln!("echo peer={peer} failed: {error}");
                    }
                });
            }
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
            ensure!(args.next().is_none(), "{USAGE}");
            ensure!(
                (1..=10_000).contains(&rounds) && milliseconds > 0,
                "轮数须为 1 到 10000，超时须大于 0"
            );
            probe(address, rounds, Duration::from_millis(milliseconds), true).await
        }
        _ => bail!("{USAGE}"),
    }
}

async fn echo(mut socket: TcpStream, trace: bool) -> Result<()> {
    socket.set_nodelay(true)?;
    let peer = socket.peer_addr()?;
    let mut data = [0; 4096];
    let mut offset = 0usize;
    let started = Instant::now();
    loop {
        let length = socket.read(&mut data).await?;
        if length == 0 {
            socket.shutdown().await?;
            return Ok(());
        }
        if trace {
            println!(
                "recv peer={peer} offset={offset} bytes={length} elapsed_us={}",
                started.elapsed().as_micros()
            );
        }
        socket.write_all(&data[..length]).await?;
        if trace {
            println!(
                "send peer={peer} offset={offset} bytes={length} elapsed_us={}",
                started.elapsed().as_micros()
            );
        }
        offset += length;
    }
}

async fn probe(address: SocketAddr, rounds: usize, budget: Duration, trace: bool) -> Result<()> {
    let mut socket = timeout(budget, TcpStream::connect(address))
        .await
        .context("连接超时")??;
    socket.set_nodelay(true)?;
    let mut offset = 0;
    let mut samples = Vec::with_capacity(rounds);
    for sequence in 0..rounds {
        let size = SIZES[sequence % SIZES.len()];
        let payload = sample_payload(sequence, size);
        let mut received = vec![0; size];
        let started = Instant::now();
        timeout(budget, async {
            socket.write_all(&payload).await?;
            socket.read_exact(&mut received).await
        })
        .await
        .with_context(|| {
            format!(
                "第 {sequence} 轮等待回显超时，字节范围 {offset}..{}",
                offset + size
            )
        })??;
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        ensure!(
            received == payload,
            "第 {sequence} 轮回显内容有差异，字节范围 {offset}..{}",
            offset + size
        );
        if trace {
            println!(
                "seq={sequence} offset={offset} tx={size} rx={} rtt_ms={elapsed:.3}",
                received.len()
            );
        }
        samples.push(elapsed);
        offset += size;
    }
    samples.sort_unstable_by(f64::total_cmp);
    let percentile = |percent: usize| samples[(rounds * percent).div_ceil(100) - 1];
    println!(
        "{address} rounds={rounds} tx={offset} rx={offset} p50_ms={:.3} p95_ms={:.3} max_ms={:.3}",
        percentile(50),
        percentile(95),
        samples[rounds - 1],
    );

    let payload = sample_payload(rounds, BURST_BYTES);
    let mut received = vec![0; BURST_BYTES];
    let (mut reader, mut writer) = socket.split();
    let started = Instant::now();
    timeout(budget, async {
        tokio::try_join!(
            async {
                for chunk in payload.chunks(1151) {
                    writer.write_all(chunk).await?;
                }
                Ok::<(), std::io::Error>(())
            },
            reader.read_exact(&mut received),
        )
    })
    .await
    .context("连续写入期间等待回显超时")??;
    ensure!(received == payload, "连续写入的回显不完整或顺序不正确");
    println!(
        "burst offset={offset} tx={} rx={} elapsed_ms={:.3}",
        payload.len(),
        received.len(),
        started.elapsed().as_secs_f64() * 1000.0
    );
    socket.shutdown().await?;
    Ok(())
}

fn sample_payload(sequence: usize, size: usize) -> Vec<u8> {
    (0..size)
        .map(|index| ((index ^ (index >> 8)).wrapping_add(sequence * 37)) as u8)
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{fs, sync::Arc};

    use linker::{
        identity::Identity,
        relay::{RelayLimits, serve, server_endpoint},
        room::{RoomGuest, RoomHost},
    };
    use rcgen::{CertifiedKey, generate_simple_self_signed};

    use super::*;

    #[tokio::test]
    async fn interactive_writes_stream_without_waiting_for_fin_or_more_data() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let target = listener.local_addr()?;
        let echo_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (socket, _) = listener.accept().await?;
                echo(socket, false).await?;
            }
            Ok::<(), anyhow::Error>(())
        });

        let budget = Duration::from_millis(500);
        probe(target, 64, budget, false).await?;
        let CertifiedKey { cert, signing_key } =
            generate_simple_self_signed(vec!["127.0.0.1".into()])?;
        let fixture = tempfile::tempdir()?;
        let cert_path = fixture.path().join("cert.pem");
        let key_path = fixture.path().join("key.pem");
        fs::write(&cert_path, cert.pem())?;
        fs::write(&key_path, signing_key.serialize_pem())?;
        let endpoint = server_endpoint("127.0.0.1:0".parse()?, &cert_path, &key_path)?;
        let relay_task = tokio::spawn(serve(endpoint.clone(), RelayLimits::default()));
        let trust = [cert.der().clone()];
        let room = RoomHost::open(
            Arc::new(Identity::generate()?),
            endpoint.local_addr()?.to_string(),
            &trust,
            target,
            None,
        )
        .await?;
        let invite = room.invitation()?.context("房间缺少邀请码")?;
        let guest = RoomGuest::join(Arc::new(Identity::generate()?), &invite, &trust, 0).await?;
        probe(guest.address(), 64, budget, false).await?;
        timeout(budget, echo_task).await???;
        assert_eq!(
            room.snapshot()[0].counters.received,
            guest.snapshot().counters.received
        );
        drop(guest);
        drop(room);
        endpoint.close(0u8.into(), b"test done");
        relay_task.await?;
        Ok(())
    }

    #[tokio::test]
    async fn idle_buffer_until_eof_fails_the_probe() -> Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let target = listener.local_addr()?;
        let stalled = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let mut buffered = Vec::new();
            socket.read_to_end(&mut buffered).await?;
            Ok::<(), std::io::Error>(())
        });
        let failure = probe(target, 1, Duration::from_millis(100), false)
            .await
            .unwrap_err();
        assert!(failure.to_string().contains("等待回显超时"), "{failure}");
        stalled.await??;
        Ok(())
    }
}

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use linker::relay::{RelayLimits, certificates, quic_endpoint, serve_mixed, tls_server};
use tokio::net::TcpListener;

const USAGE: &str = "linker-relay <监听地址> <证书.pem> <私钥.pem> [最大接入数] [单方向每秒字节] [--udp-priority 0..90] [--udp-max-age-ms 1..1000] [--allow-client-cert 证书.pem]...";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1).peekable();
    let address = args.next().context(USAGE)?;
    if address == "--help" {
        println!("{USAGE}");
        return Ok(());
    }
    let address = address.to_str().context(USAGE)?.parse()?;
    let cert = PathBuf::from(args.next().context(USAGE)?);
    let key = PathBuf::from(args.next().context(USAGE)?);
    let mut limits = RelayLimits::default();
    if args
        .peek()
        .is_some_and(|arg| !arg.to_string_lossy().starts_with("--"))
    {
        limits.connections = args
            .next()
            .and_then(|value| value.into_string().ok())
            .context(USAGE)?
            .parse()?;
        ensure!(
            (1..=1024).contains(&limits.connections),
            "最大接入数需在 1 到 1024 之间"
        );
    }
    if args
        .peek()
        .is_some_and(|arg| !arg.to_string_lossy().starts_with("--"))
    {
        limits.bytes_per_second_per_direction = args
            .next()
            .and_then(|value| value.into_string().ok())
            .context(USAGE)?
            .parse()?;
        ensure!(
            limits.bytes_per_second_per_direction > 0,
            "单方向每秒字节必须大于零"
        );
    }
    let mut allowlist = Vec::new();
    while let Some(flag) = args.next() {
        let value = args.next().context(USAGE)?;
        match flag.to_str() {
            Some("--allow-client-cert") => allowlist.extend(certificates(&PathBuf::from(value))?),
            Some("--udp-priority") => {
                limits.udp_priority = value.to_str().context(USAGE)?.parse()?;
                ensure!(limits.udp_priority <= 90, "UDP 优先份额须为 0 到 90");
            }
            Some("--udp-max-age-ms") => {
                let ms = value.to_str().context(USAGE)?.parse()?;
                ensure!((1..=1000).contains(&ms), "UDP 排队时限须为 1 到 1000 毫秒");
                limits.udp_max_age = std::time::Duration::from_millis(ms);
            }
            _ => anyhow::bail!(USAGE),
        }
    }
    let tls = tls_server(&cert, &key, &allowlist)?;
    let endpoint = quic_endpoint(address, tls.clone())?;
    let listen = endpoint.local_addr()?;
    let tcp = TcpListener::bind(listen)
        .await
        .context("无法监听中继 TCP 地址")?;
    println!("Linker QUIC 与 TCP/TLS 中继监听 {listen}");
    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        _ = serve_mixed(endpoint.clone(), tcp, tls, limits) => {}
    }
    endpoint.close(0u8.into(), b"shutdown");
    endpoint.wait_idle().await;
    Ok(())
}

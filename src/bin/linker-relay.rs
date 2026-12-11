use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use linker::relay::{RelayLimits, serve, server_endpoint};

const USAGE: &str = "linker-relay <监听地址> <证书.pem> <私钥.pem> [最大接入数] [单方向每秒字节]";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let address = args.next().context(USAGE)?;
    if address == "--help" {
        println!("{USAGE}");
        return Ok(());
    }
    let address = address.to_str().context(USAGE)?.parse()?;
    let cert = PathBuf::from(args.next().context(USAGE)?);
    let key = PathBuf::from(args.next().context(USAGE)?);
    let mut limits = RelayLimits::default();
    if let Some(connections) = args.next() {
        limits.connections = connections.to_str().context(USAGE)?.parse()?;
        ensure!(
            (1..=1024).contains(&limits.connections),
            "最大接入数需在 1 到 1024 之间"
        );
    }
    if let Some(bandwidth) = args.next() {
        limits.bytes_per_second_per_direction = bandwidth.to_str().context(USAGE)?.parse()?;
        ensure!(
            limits.bytes_per_second_per_direction > 0,
            "单方向每秒字节必须大于零"
        );
    }
    ensure!(args.next().is_none(), "{USAGE}");
    let endpoint = server_endpoint(address, &cert, &key)?;
    println!("Linker QUIC 中继监听 {}", endpoint.local_addr()?);
    tokio::select! {
        result = tokio::signal::ctrl_c() => result?,
        _ = serve(endpoint.clone(), limits) => {}
    }
    endpoint.close(0u8.into(), b"shutdown");
    endpoint.wait_idle().await;
    Ok(())
}

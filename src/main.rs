mod web;

use std::{net::Ipv4Addr, path::PathBuf, sync::Arc};

use anyhow::{Context, Result, bail};
use directories::ProjectDirs;
use linker::{
    identity::Identity, relay::certificates, relay_tls::ClientCredentials, room::RelayOptions,
};
use tokio::net::TcpListener;

const USAGE: &str = "linker [--no-open] [--tcp-links 1..4] [--relay 主机:端口] [--relay-ca 证书.pem] [--identity 文件] [--client-cert 证书.pem --client-key 私钥.pem]";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut open_browser = true;
    let mut relay = String::new();
    let mut tcp_links = None;
    let mut extra_ca = None;
    let mut identity = None;
    let mut client_cert = None;
    let mut client_key = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(option) = args.next() {
        match option.to_str() {
            Some("--help") => {
                println!("{USAGE}");
                return Ok(());
            }
            Some("--no-open") => open_browser = false,
            Some("--tcp-links") => {
                let count = args
                    .next()
                    .and_then(|v| v.to_str()?.parse::<u8>().ok())
                    .context(USAGE)?;
                if !(1..=4).contains(&count) {
                    bail!("TCP 连接数须为 1 到 4");
                }
                tcp_links = Some(count);
            }
            Some("--relay") => {
                relay = args
                    .next()
                    .and_then(|value| value.into_string().ok())
                    .context(USAGE)?
            }
            Some("--relay-ca") => extra_ca = Some(PathBuf::from(args.next().context(USAGE)?)),
            Some("--identity") => identity = Some(PathBuf::from(args.next().context(USAGE)?)),
            Some("--client-cert") => client_cert = Some(PathBuf::from(args.next().context(USAGE)?)),
            Some("--client-key") => client_key = Some(PathBuf::from(args.next().context(USAGE)?)),
            _ => bail!("{USAGE}"),
        }
    }
    let identity_path = match identity {
        Some(path) => path,
        None => ProjectDirs::from("top", "zedoCN", "Linker")
            .context("无法确定用户配置目录，请用 --identity 指定")?
            .config_dir()
            .join("device.key"),
    };
    let identity = Arc::new(Identity::load_or_create(&identity_path)?);
    let trust = extra_ca
        .as_deref()
        .map(certificates)
        .transpose()?
        .unwrap_or_default();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let authority = listener.local_addr()?.to_string();
    let credentials = match (client_cert, client_key) {
        (None, None) => None,
        (Some(cert), Some(key)) => Some(Arc::new(ClientCredentials::load(&cert, &key)?)),
        _ => bail!("中继客户端证书和私钥须同时指定"),
    };
    let app = web::router(
        authority.clone(),
        relay,
        identity,
        RelayOptions {
            trust,
            credentials,
            tcp_links,
            ..RelayOptions::default()
        },
    )?;
    let url = format!("http://{authority}/");

    println!("{url}");
    if open_browser && let Err(error) = open::that_detached(&url) {
        eprintln!("无法自动打开浏览器，请手动访问上面的地址。{error}");
    }

    axum::serve(listener, app).await?;
    Ok(())
}

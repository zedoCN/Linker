mod web;

use std::{net::Ipv4Addr, path::PathBuf, sync::Arc};

use anyhow::{Context, Result, bail};
use directories::ProjectDirs;
use linker::{identity::Identity, relay::certificates};
use tokio::net::TcpListener;

const USAGE: &str =
    "linker [--no-open] [--relay 主机:端口] [--relay-ca 证书.pem] [--identity 文件]";

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut open_browser = true;
    let mut relay = String::new();
    let mut extra_ca = None;
    let mut identity = None;
    let mut args = std::env::args_os().skip(1);
    while let Some(option) = args.next() {
        match option.to_str() {
            Some("--help") => {
                println!("{USAGE}");
                return Ok(());
            }
            Some("--no-open") => open_browser = false,
            Some("--relay") => {
                relay = args
                    .next()
                    .and_then(|value| value.into_string().ok())
                    .context(USAGE)?
            }
            Some("--relay-ca") => extra_ca = Some(PathBuf::from(args.next().context(USAGE)?)),
            Some("--identity") => identity = Some(PathBuf::from(args.next().context(USAGE)?)),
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
    let app = web::router(authority.clone(), relay, identity, trust)?;
    let url = format!("http://{authority}/");

    println!("{url}");
    if open_browser && let Err(error) = open::that_detached(&url) {
        eprintln!("无法自动打开浏览器，请手动访问上面的地址。{error}");
    }

    axum::serve(listener, app).await?;
    Ok(())
}

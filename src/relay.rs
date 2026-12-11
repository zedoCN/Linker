use std::{
    collections::{HashMap, hash_map::Entry},
    fs::File,
    io::BufReader,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use axum::http::uri::Authority;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{
    ClientConfig, Connection, Endpoint, RecvStream, SendStream, ServerConfig, TransportConfig,
};
use rustls::{RootCertStore, pki_types::CertificateDer};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::lookup_host,
    sync::Semaphore,
    task::JoinSet,
    time::{Instant, sleep_until, timeout},
};

use crate::identity::random_bytes;

pub type RouteId = [u8; 16];

const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONTROL: usize = 512;
const ALPN: &[u8] = b"linker-relay/1";

#[derive(Serialize, Deserialize)]
enum Request {
    Register,
    Connect(RouteId),
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Registered(RouteId),
    Incoming(RouteId),
    Ready,
    Unavailable,
}

pub struct RelayLink {
    _endpoint: Endpoint,
    connection: Connection,
}

pub struct Registration {
    pub id: RouteId,
    _stream: SendStream,
}

impl RelayLink {
    pub async fn connect(address: &str, extra_ca: &[CertificateDer<'static>]) -> Result<Self> {
        let authority = address
            .parse::<Authority>()
            .context("中继需要主机名和端口")?;
        ensure!(!address.contains('@'), "中继地址格式无效");
        let host = authority.host().trim_matches(['[', ']']);
        let port = authority
            .port_u16()
            .filter(|port| *port != 0)
            .context("中继端口无效")?;
        let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        for cert in extra_ca {
            roots.add(cert.clone()).context("中继信任证书无效")?;
        }
        let mut tls =
            rustls::ClientConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
                .with_root_certificates(roots)
                .with_no_client_auth();
        tls.alpn_protocols.push(ALPN.to_vec());
        let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
        config.transport_config(Arc::new(transport_config(true)));

        timeout(OPEN_TIMEOUT, async {
            let addresses = lookup_host((host, port))
                .await
                .context("无法解析中继地址")?;
            let mut attempts = JoinSet::new();
            for address in addresses.take(8) {
                let bind = match address {
                    SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
                    SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
                };
                if let Ok(mut endpoint) = Endpoint::client(bind) {
                    endpoint.set_default_client_config(config.clone());
                    let connecting = endpoint.connect(address, host)?;
                    attempts.spawn(async move {
                        connecting.await.map(|connection| Self {
                            _endpoint: endpoint,
                            connection,
                        })
                    });
                }
            }
            while let Some(result) = attempts.join_next().await {
                if let Ok(Ok(link)) = result {
                    return Ok(link);
                }
            }
            bail!("无法连接中继或验证其中继证书")
        })
        .await
        .context("连接中继超时")?
    }

    pub async fn register(&self) -> Result<Registration> {
        timeout(OPEN_TIMEOUT, async {
            let (mut send, mut recv) = self.connection.open_bi().await?;
            send_control(&mut send, &Request::Register).await?;
            let Reply::Registered(id) = receive_control(&mut recv).await? else {
                bail!("中继未接受房间路由");
            };
            Ok(Registration { id, _stream: send })
        })
        .await
        .context("注册中继路由超时")?
    }

    pub async fn join(&self, route: RouteId) -> Result<(RecvStream, SendStream)> {
        timeout(OPEN_TIMEOUT, async {
            let (mut send, mut recv) = self.connection.open_bi().await?;
            send_control(&mut send, &Request::Connect(route)).await?;
            ensure!(
                matches!(receive_control(&mut recv).await?, Reply::Ready),
                "房间路由不可用"
            );
            Ok((recv, send))
        })
        .await
        .context("中继连接房间超时")?
    }

    pub async fn accept(&self, registration: &Registration) -> Result<(RecvStream, SendStream)> {
        let (send, mut recv) = self.connection.accept_bi().await?;
        let reply = timeout(OPEN_TIMEOUT, receive_control(&mut recv)).await??;
        ensure!(
            matches!(reply, Reply::Incoming(route) if route == registration.id),
            "收到未知房间线路"
        );
        Ok((recv, send))
    }

    pub fn rtt(&self) -> Duration {
        self.connection.rtt()
    }
}

pub fn certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let mut input = BufReader::new(File::open(path).context("无法打开证书文件")?);
    let certificates = rustls_pemfile::certs(&mut input).collect::<std::io::Result<Vec<_>>>()?;
    ensure!(!certificates.is_empty(), "证书文件中缺少 PEM 证书");
    Ok(certificates)
}

pub fn server_endpoint(bind: SocketAddr, cert: &Path, key: &Path) -> Result<Endpoint> {
    let chain = certificates(cert)?;
    let mut input = BufReader::new(File::open(key).context("无法打开 TLS 私钥文件")?);
    let key = rustls_pemfile::private_key(&mut input)?.context("TLS 文件中缺少私钥")?;
    let mut tls = rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
        .with_no_client_auth()
        .with_single_cert(chain, key)?;
    tls.alpn_protocols.push(ALPN.to_vec());
    let mut config = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    config.transport_config(Arc::new(transport_config(false)));
    Ok(Endpoint::server(config, bind)?)
}

fn transport_config(keep_alive: bool) -> TransportConfig {
    let mut config = TransportConfig::default();
    config
        .max_concurrent_uni_streams(0u8.into())
        .max_concurrent_bidi_streams(32u8.into())
        .stream_receive_window(65_536u32.into());
    if keep_alive {
        config.keep_alive_interval(Some(Duration::from_secs(10)));
    }
    config
}

pub struct RelayLimits {
    pub connections: usize,
    pub bytes_per_second_per_direction: u32,
}

impl Default for RelayLimits {
    fn default() -> Self {
        Self {
            connections: 128,
            bytes_per_second_per_direction: 8 * 1024 * 1024,
        }
    }
}

type Routes = Arc<Mutex<HashMap<RouteId, Connection>>>;

pub async fn serve(endpoint: Endpoint, limits: RelayLimits) {
    let routes = Routes::default();
    let slots = Arc::new(Semaphore::new(limits.connections.clamp(1, 1024)));
    let mut tasks = JoinSet::new();
    while let Some(incoming) = endpoint.accept().await {
        while tasks.try_join_next().is_some() {}
        let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        let routes = Arc::clone(&routes);
        let bandwidth = limits.bytes_per_second_per_direction.max(1);
        tasks.spawn(async move {
            let _permit = permit;
            if let Ok(Ok(connection)) = timeout(OPEN_TIMEOUT, incoming).await {
                handle_connection(connection, routes, bandwidth).await;
            }
        });
    }
    while tasks.join_next().await.is_some() {}
}

async fn handle_connection(connection: Connection, routes: Routes, bandwidth: u32) {
    let mut streams = JoinSet::new();
    while let Ok((send, recv)) = connection.accept_bi().await {
        while streams.try_join_next().is_some() {}
        let connection = connection.clone();
        let routes = Arc::clone(&routes);
        streams.spawn(async move {
            let _ = handle_stream(connection, send, recv, routes, bandwidth).await;
        });
    }
}

async fn handle_stream(
    connection: Connection,
    mut send: SendStream,
    mut recv: RecvStream,
    routes: Routes,
    bandwidth: u32,
) -> Result<()> {
    match timeout(OPEN_TIMEOUT, receive_control(&mut recv)).await?? {
        Request::Register => {
            let route = random_bytes()?;
            {
                let mut active = routes.lock().expect("route registry");
                match active.entry(route) {
                    Entry::Vacant(entry) => entry.insert(connection),
                    Entry::Occupied(_) => bail!("路由号冲突"),
                };
            }
            let _active_route = ActiveRoute { routes, route };
            send_control(&mut send, &Reply::Registered(route)).await?;
            // The registration belongs to this stream and is released when either end closes.
            let _ = recv.read(&mut [0]).await;
        }
        Request::Connect(route) => {
            let target = routes.lock().expect("route registry").get(&route).cloned();
            let Some(target) = target else {
                send_control(&mut send, &Reply::Unavailable).await?;
                send.finish()?;
                return Ok(());
            };
            let Ok(Ok((mut target_send, target_recv))) =
                timeout(OPEN_TIMEOUT, target.open_bi()).await
            else {
                send_control(&mut send, &Reply::Unavailable).await?;
                send.finish()?;
                return Ok(());
            };
            send_control(&mut target_send, &Reply::Incoming(route)).await?;
            send_control(&mut send, &Reply::Ready).await?;
            tokio::try_join!(
                forward(recv, target_send, bandwidth),
                forward(target_recv, send, bandwidth),
            )?;
        }
    }
    Ok(())
}

struct ActiveRoute {
    routes: Routes,
    route: RouteId,
}

impl Drop for ActiveRoute {
    fn drop(&mut self) {
        self.routes
            .lock()
            .expect("route registry")
            .remove(&self.route);
    }
}

async fn forward(mut recv: RecvStream, mut send: SendStream, bandwidth: u32) -> Result<()> {
    let mut buffer = [0; 8192];
    let max_chunk = buffer.len().min(bandwidth as usize);
    let time_for_bytes =
        |bytes: usize| Duration::from_secs_f64(bytes as f64 / f64::from(bandwidth));
    let burst = time_for_bytes(max_chunk);
    let started = Instant::now();
    let mut next_send = started.checked_sub(burst).unwrap_or(started);
    while let Some(size) = recv.read(&mut buffer[..max_chunk]).await? {
        let now = Instant::now();
        // Retain up to one buffer of idle credit. Timer oversleep does not move the schedule.
        next_send = next_send.max(now.checked_sub(burst).unwrap_or(now)) + time_for_bytes(size);
        if next_send > now {
            sleep_until(next_send).await;
        }
        send.write_all(&buffer[..size]).await?;
    }
    send.finish()?;
    Ok(())
}

async fn send_control(stream: &mut SendStream, value: &impl Serialize) -> Result<()> {
    let data = serde_json::to_vec(value)?;
    ensure!(data.len() <= MAX_CONTROL, "中继消息超出长度限制");
    stream.write_u16(u16::try_from(data.len())?).await?;
    stream.write_all(&data).await?;
    Ok(())
}

async fn receive_control<T: DeserializeOwned>(stream: &mut RecvStream) -> Result<T> {
    let size = usize::from(stream.read_u16().await?);
    ensure!(size > 0 && size <= MAX_CONTROL, "中继消息长度无效");
    let mut data = [0; MAX_CONTROL];
    stream.read_exact(&mut data[..size]).await?;
    Ok(serde_json::from_slice(&data[..size])?)
}

mod lanes;
mod schedule;
pub(crate) use schedule::Budget;
pub(crate) use schedule::Policy;

use std::{
    collections::{HashMap, hash_map::Entry},
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use axum::http::uri::Authority;
use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{ClientConfig, Connection, Endpoint, ServerConfig, TransportConfig};
use rustls::pki_types::CertificateDer;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream, lookup_host},
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
    time::{Instant, sleep, timeout},
};
use tokio_rustls::TlsAcceptor;

use crate::{
    identity::random_bytes,
    relay_datagram::{self, DatagramAccess, DatagramCircuit, Ticket},
    relay_mux::TcpMux,
    relay_tls::{self, ClientCredentials},
    wire::TcpCounters,
};

pub use crate::wire::WireCounters;

pub type RouteId = [u8; 16];
pub type RelayRead = Box<dyn AsyncRead + Unpin + Send>;
pub type RelayWrite = Box<dyn AsyncWrite + Unpin + Send + Sync>;
pub type Circuit = (RelayRead, RelayWrite);

pub(crate) struct RoomCircuit {
    pub(crate) read: RelayRead,
    pub(crate) write: RelayWrite,
    pub(crate) datagrams: DatagramCircuit,
}

const OPEN_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_millis(700);
const ROUTE_GRACE: Duration = Duration::from_secs(30);
const MAX_CONTROL: usize = 512;
static NEXT_WIRE_EPOCH: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayPath {
    Quic,
    Tcp,
}

#[derive(Serialize, Deserialize)]
enum Request {
    Register,
    Resume(RouteId, [u8; 32]),
    Connect(RouteId),
    Ping,
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Registered(RouteId, [u8; 32]),
    Incoming(RouteId, Ticket),
    Ready(Ticket),
    Unavailable,
    Pong,
}

#[derive(Clone)]
enum Streams {
    Quic(Connection),
    Tcp(TcpMux),
}

#[derive(Clone)]
struct Access {
    streams: Streams,
    datagrams: DatagramAccess,
}

pub struct RelayLink {
    _endpoint: Option<Endpoint>,
    access: Access,
    rtt_us: AtomicU64,
    wire: WireSource,
    wire_epoch: u64,
}

enum WireSource {
    Quic(Connection),
    Tcp(Vec<Arc<TcpCounters>>),
}

pub struct Registration {
    pub id: RouteId,
    lease: [u8; 32],
    _stream: RelayWrite,
}

impl Access {
    fn quic(connection: Connection) -> Self {
        Self {
            datagrams: DatagramAccess::quic(connection.clone()),
            streams: Streams::Quic(connection),
        }
    }

    async fn tcp(mux: TcpMux, client: bool) -> Result<Self> {
        let (read, write) = if client {
            mux.open().await?
        } else {
            mux.accept().await?
        };
        Ok(Self {
            datagrams: DatagramAccess::framed(read, write, client).await?,
            streams: Streams::Tcp(mux),
        })
    }

    async fn open(&self) -> Result<Circuit> {
        match &self.streams {
            Streams::Quic(connection) => {
                let (send, recv) = connection.open_bi().await?;
                Ok((Box::new(recv), Box::new(send)))
            }
            Streams::Tcp(mux) => mux.open().await,
        }
    }

    async fn accept(&self) -> Result<Circuit> {
        match &self.streams {
            Streams::Quic(connection) => {
                let (send, recv) = connection.accept_bi().await?;
                Ok((Box::new(recv), Box::new(send)))
            }
            Streams::Tcp(mux) => mux.accept().await,
        }
    }
}

pub(crate) fn split(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + Sync + 'static,
) -> Circuit {
    let (read, write) = tokio::io::split(stream);
    (Box::new(read), Box::new(write))
}

impl RelayLink {
    pub async fn connect(address: &str, extra_ca: &[CertificateDer<'static>]) -> Result<Self> {
        Self::connect_on(address, extra_ca, None, RelayPath::Quic).await
    }

    pub async fn connect_on(
        address: &str,
        extra_ca: &[CertificateDer<'static>],
        identity: Option<&ClientCredentials>,
        path: RelayPath,
    ) -> Result<Self> {
        Self::connect_with_links(address, extra_ca, identity, path, 1).await
    }

    pub async fn connect_with_links(
        address: &str,
        extra_ca: &[CertificateDer<'static>],
        identity: Option<&ClientCredentials>,
        path: RelayPath,
        tcp_links: u8,
    ) -> Result<Self> {
        ensure!((1..=4).contains(&tcp_links), "TCP 连接数须为 1 到 4");
        let authority = address
            .parse::<Authority>()
            .context("中继需要主机名和端口")?;
        ensure!(!address.contains('@'), "中继地址格式无效");
        let host = authority.host().trim_matches(['[', ']']).to_owned();
        let port = authority
            .port_u16()
            .filter(|port| *port != 0)
            .context("中继端口无效")?;
        let tls = relay_tls::client_config(extra_ca, identity)?;
        timeout(OPEN_TIMEOUT, async {
            let addresses = lookup_host((host.as_str(), port))
                .await
                .context("无法解析中继地址")?;
            let mut attempts = JoinSet::new();
            for address in addresses.take(8) {
                let host = host.clone();
                let tls = tls.clone();
                attempts.spawn(async move {
                    Self::connect_address(address, host, tls, path, tcp_links).await
                });
            }
            let mut last_failure = None;
            while let Some(result) = attempts.join_next().await {
                match result? {
                    Ok(link) => return Ok(link),
                    Err(error) => last_failure = Some(error),
                }
            }
            Err(last_failure.unwrap_or_else(|| anyhow::anyhow!("中继没有可用地址")))
        })
        .await
        .context("连接中继超时")?
    }

    async fn connect_address(
        address: SocketAddr,
        host: String,
        tls: rustls::ClientConfig,
        path: RelayPath,
        tcp_links: u8,
    ) -> Result<Self> {
        let (_endpoint, access, wire) = match path {
            RelayPath::Quic => {
                let bind = match address {
                    SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
                    SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
                };
                let mut endpoint = Endpoint::client(bind)?;
                let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls)?));
                config.transport_config(Arc::new(transport_config(true)));
                endpoint.set_default_client_config(config);
                let connection = endpoint
                    .connect(address, &host)?
                    .await
                    .context("无法连接 QUIC 中继或验证证书")?;
                (
                    Some(endpoint),
                    Access::quic(connection.clone()),
                    WireSource::Quic(connection),
                )
            }
            RelayPath::Tcp => {
                let (mux, counters) =
                    lanes::connect(address, host, Arc::new(tls), tcp_links).await?;
                (
                    None,
                    Access::tcp(mux, true).await?,
                    WireSource::Tcp(counters),
                )
            }
        };
        Ok(Self {
            _endpoint,
            access,
            rtt_us: AtomicU64::new(0),
            wire,
            wire_epoch: NEXT_WIRE_EPOCH.fetch_add(1, Relaxed),
        })
    }

    pub async fn register(&self) -> Result<Registration> {
        self.register_on(Request::Register).await
    }

    pub async fn resume(&self, previous: &Registration) -> Result<Registration> {
        self.register_on(Request::Resume(previous.id, previous.lease))
            .await
    }

    async fn register_on(&self, request: Request) -> Result<Registration> {
        timeout(OPEN_TIMEOUT, async {
            let (mut recv, mut send) = self.access.open().await?;
            send_control(&mut send, &request).await?;
            let Reply::Registered(id, lease) = receive_control(&mut recv).await? else {
                bail!("中继未接受房间路由");
            };
            Ok(Registration {
                id,
                lease,
                _stream: send,
            })
        })
        .await
        .context("注册中继路由超时")?
    }

    pub async fn join(&self, route: RouteId) -> Result<Circuit> {
        let circuit = self.join_room(route).await?;
        Ok((circuit.read, circuit.write))
    }

    pub(crate) async fn join_room(&self, route: RouteId) -> Result<RoomCircuit> {
        timeout(OPEN_TIMEOUT, async {
            let (mut recv, mut send) = self.access.open().await?;
            send_control(&mut send, &Request::Connect(route)).await?;
            let Reply::Ready(ticket) = receive_control(&mut recv).await? else {
                bail!("房间路由不可用");
            };
            Ok(RoomCircuit {
                read: recv,
                write: send,
                datagrams: self.access.datagrams.circuit(ticket)?,
            })
        })
        .await
        .context("中继连接房间超时")?
    }

    pub async fn accept(&self, registration: &Registration) -> Result<Circuit> {
        let circuit = self.accept_room(registration).await?;
        Ok((circuit.read, circuit.write))
    }

    pub(crate) async fn accept_room(&self, registration: &Registration) -> Result<RoomCircuit> {
        let (mut recv, send) = self.access.accept().await?;
        let Reply::Incoming(route, ticket) =
            timeout(OPEN_TIMEOUT, receive_control(&mut recv)).await??
        else {
            bail!("收到未知房间线路");
        };
        ensure!(route == registration.id, "收到未知房间线路");
        Ok(RoomCircuit {
            read: recv,
            write: send,
            datagrams: self.access.datagrams.circuit(ticket)?,
        })
    }

    pub async fn probe(&self) -> Result<()> {
        let start = Instant::now();
        let result = timeout(PROBE_TIMEOUT, async {
            ensure!(self.access.datagrams.healthy(), "UDP 接入通道已结束");
            let (mut recv, mut send) = self.access.open().await?;
            send_control(&mut send, &Request::Ping).await?;
            ensure!(
                matches!(receive_control(&mut recv).await?, Reply::Pong),
                "中继探测响应无效"
            );
            Ok(())
        })
        .await
        .context("中继线路探测超时");
        let measured = if matches!(result, Ok(Ok(()))) {
            (start.elapsed().as_micros() as u64).max(1)
        } else {
            0
        };
        self.rtt_us.store(measured, Relaxed);
        result?
    }

    pub fn path(&self) -> RelayPath {
        match self.access.streams {
            Streams::Quic(_) => RelayPath::Quic,
            Streams::Tcp(_) => RelayPath::Tcp,
        }
    }

    pub fn rtt(&self) -> Duration {
        Duration::from_micros(self.rtt_us.load(Relaxed))
    }

    /// Counts QUIC datagram payloads or TCP socket bytes below TLS. IP and TCP headers
    /// are excluded, and TCP retransmissions and packet losses are not visible here.
    pub fn wire_counters(&self) -> WireCounters {
        match &self.wire {
            WireSource::Quic(connection) => {
                let stats = connection.stats();
                WireCounters {
                    sent: stats.udp_tx.bytes,
                    received: stats.udp_rx.bytes,
                    sent_packets: Some(stats.path.sent_packets),
                    lost_packets: Some(stats.path.lost_packets),
                }
            }
            WireSource::Tcp(counters) => {
                let mut total = counters[0].snapshot();
                for counter in &counters[1..] {
                    let lane = counter.snapshot();
                    total.sent += lane.sent;
                    total.received += lane.received;
                }
                total
            }
        }
    }

    pub fn tcp_links(&self) -> Option<u8> {
        match &self.wire {
            WireSource::Tcp(counters) => Some(counters.len() as u8),
            WireSource::Quic(_) => None,
        }
    }

    pub fn wire_epoch(&self) -> u64 {
        self.wire_epoch
    }
}

pub use crate::relay_tls::certificates;

pub fn server_endpoint(bind: SocketAddr, cert: &Path, key: &Path) -> Result<Endpoint> {
    quic_endpoint(bind, relay_tls::server_config(cert, key, &[])?)
}

pub fn quic_endpoint(bind: SocketAddr, tls: rustls::ServerConfig) -> Result<Endpoint> {
    let mut config = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls)?));
    config.transport_config(Arc::new(transport_config(false)));
    Ok(Endpoint::server(config, bind)?)
}

pub fn tls_server(
    cert: &Path,
    key: &Path,
    allowlist: &[CertificateDer<'static>],
) -> Result<rustls::ServerConfig> {
    relay_tls::server_config(cert, key, allowlist)
}

fn transport_config(keep_alive: bool) -> TransportConfig {
    let mut config = TransportConfig::default();
    config
        .max_concurrent_uni_streams(0u8.into())
        .max_concurrent_bidi_streams(32u8.into())
        .stream_receive_window(65_536u32.into())
        .datagram_receive_buffer_size(Some(64 * 1024))
        .datagram_send_buffer_size(64 * 1024);
    if keep_alive {
        config.keep_alive_interval(Some(Duration::from_secs(10)));
    }
    config
}

pub struct RelayLimits {
    pub connections: usize,
    pub bytes_per_second_per_direction: u32,
    pub udp_priority: u8,
    pub udp_max_age: Duration,
}

impl Default for RelayLimits {
    fn default() -> Self {
        Self {
            connections: 128,
            bytes_per_second_per_direction: 8 * 1024 * 1024,
            udp_priority: 60,
            udp_max_age: Duration::from_millis(50),
        }
    }
}

type Routes = Arc<Mutex<HashMap<RouteId, Route>>>;

struct Route {
    lease: [u8; 32],
    generation: [u8; 16],
    access: Option<Access>,
    expires: Option<Instant>,
}

enum Incoming {
    Quic(Box<quinn::Incoming>),
    Tcp(TcpStream, TlsAcceptor),
}

pub async fn serve(endpoint: Endpoint, limits: RelayLimits) {
    run_server(endpoint, None, limits).await;
}

pub async fn serve_mixed(
    endpoint: Endpoint,
    listener: TcpListener,
    tls: rustls::ServerConfig,
    limits: RelayLimits,
) {
    run_server(
        endpoint,
        Some((listener, TlsAcceptor::from(Arc::new(tls)))),
        limits,
    )
    .await;
}

async fn run_server(
    endpoint: Endpoint,
    tcp: Option<(TcpListener, TlsAcceptor)>,
    limits: RelayLimits,
) {
    let routes = Routes::default();
    let groups = lanes::Groups::default();
    let slots = Arc::new(Semaphore::new(limits.connections.clamp(1, 1024)));
    let mut tasks = JoinSet::new();
    loop {
        let incoming = tokio::select! {
            packet = endpoint.accept() => packet.map(|quic| Incoming::Quic(Box::new(quic))),
            socket = accept_tcp(tcp.as_ref()) => socket,
            _ = tasks.join_next(), if !tasks.is_empty() => continue,
        };
        let Some(incoming) = incoming else {
            break;
        };
        let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else {
            if let Incoming::Quic(quic) = incoming {
                quic.refuse();
            }
            continue;
        };
        let routes = Arc::clone(&routes);
        let groups = groups.clone();
        let bandwidth = Policy {
            rate: limits.bytes_per_second_per_direction.max(1),
            priority: limits.udp_priority.min(90),
            max_age: limits.udp_max_age,
        };
        tasks.spawn(async move {
            if let Ok(Ok(Some((access, _slots)))) =
                timeout(OPEN_TIMEOUT, incoming.handshake(&groups, permit)).await
            {
                handle_connection(access, routes, bandwidth).await;
            }
        });
    }
    tasks.shutdown().await;
}

async fn accept_tcp(tcp: Option<&(TcpListener, TlsAcceptor)>) -> Option<Incoming> {
    let Some((listener, acceptor)) = tcp else {
        return std::future::pending().await;
    };
    loop {
        match listener.accept().await {
            Ok((socket, _)) => return Some(Incoming::Tcp(socket, acceptor.clone())),
            Err(error) => {
                eprintln!("中继 TCP 暂时无法接受连接：{error}");
                sleep(Duration::from_secs(1)).await;
            }
        }
    }
}

impl Incoming {
    async fn handshake(
        self,
        groups: &lanes::Groups,
        slot: OwnedSemaphorePermit,
    ) -> Result<Option<(Access, Vec<OwnedSemaphorePermit>)>> {
        match self {
            Self::Quic(quic) => Ok(Some((Access::quic((*quic).await?), vec![slot]))),
            Self::Tcp(socket, acceptor) => {
                socket.set_nodelay(true)?;
                let tls = acceptor.accept(socket).await?;
                ensure!(
                    tls.get_ref().1.alpn_protocol() == Some(relay_tls::ALPN),
                    "TCP 中继协议版本不匹配"
                );
                let Some((mux, slots)) = groups.accept(tls, slot).await? else {
                    return Ok(None);
                };
                Ok(Some((Access::tcp(mux, false).await?, slots)))
            }
        }
    }
}

async fn handle_connection(access: Access, routes: Routes, bandwidth: Policy) {
    let mut streams = JoinSet::new();
    loop {
        tokio::select! {
            stream = access.accept() => {
                let Ok((recv, send)) = stream else { break; };
                let access = access.clone();
                let routes = Arc::clone(&routes);
                streams.spawn(async move {
                    let _ = handle_stream(access, send, recv, routes, bandwidth).await;
                });
            }
            _ = streams.join_next(), if !streams.is_empty() => {}
        }
    }
}

async fn handle_stream(
    access: Access,
    mut send: RelayWrite,
    mut recv: RelayRead,
    routes: Routes,
    bandwidth: Policy,
) -> Result<()> {
    let request = timeout(OPEN_TIMEOUT, receive_control(&mut recv)).await??;
    match request {
        Request::Register | Request::Resume(..) => {
            let generation = random_bytes()?;
            let Some((route, lease)) = register_route(&routes, request, access, generation)? else {
                send_control(&mut send, &Reply::Unavailable).await?;
                return Ok(());
            };
            let mut active = ActiveRoute {
                routes,
                route,
                generation,
                graceful: false,
            };
            send_control(&mut send, &Reply::Registered(route, lease)).await?;
            active.graceful = matches!(recv.read(&mut [0]).await, Ok(0));
        }
        Request::Connect(route) => {
            let target = routes
                .lock()
                .expect("route registry")
                .get(&route)
                .and_then(|entry| entry.access.clone());
            let Some(target) = target else {
                send_control(&mut send, &Reply::Unavailable).await?;
                send.shutdown().await?;
                return Ok(());
            };
            let ticket = Ticket {
                id: random_bytes()?,
                budget: target.datagrams.budget().min(access.datagrams.budget()) as u16,
            };
            let source_packets = access.datagrams.circuit(ticket)?;
            let target_packets = target.datagrams.circuit(ticket)?;
            let Ok(Ok((target_recv, mut target_send))) = timeout(OPEN_TIMEOUT, target.open()).await
            else {
                send_control(&mut send, &Reply::Unavailable).await?;
                send.shutdown().await?;
                return Ok(());
            };
            send_control(&mut target_send, &Reply::Incoming(route, ticket)).await?;
            send_control(&mut send, &Reply::Ready(ticket)).await?;
            let up = Budget::new(bandwidth);
            let down = Budget::new(bandwidth);
            tokio::select! {
                result = async {
                    tokio::try_join!(
                        forward(recv, target_send, &up),
                        forward(target_recv, send, &down)
                    ).map(|_| ())
                } => result?,
                result = relay_datagram::forward(source_packets, target_packets, &up, &down) => result?,
            }
        }
        Request::Ping => {
            send_control(&mut send, &Reply::Pong).await?;
            send.shutdown().await?;
        }
    }
    Ok(())
}

fn register_route(
    routes: &Routes,
    request: Request,
    access: Access,
    generation: [u8; 16],
) -> Result<Option<(RouteId, [u8; 32])>> {
    let now = Instant::now();
    let mut active = routes.lock().expect("route registry");
    active.retain(|_, entry| entry.expires.is_none_or(|until| until > now));
    match request {
        Request::Register if active.len() < 1024 => {
            let route = random_bytes()?;
            let lease = random_bytes()?;
            match active.entry(route) {
                Entry::Vacant(entry) => {
                    entry.insert(Route {
                        lease,
                        generation,
                        access: Some(access),
                        expires: None,
                    });
                    Ok(Some((route, lease)))
                }
                Entry::Occupied(_) => bail!("路由号冲突"),
            }
        }
        Request::Resume(route, lease) => {
            if let Some(entry) = active.get_mut(&route)
                && bool::from(entry.lease.ct_eq(&lease))
            {
                entry.generation = generation;
                entry.access = Some(access);
                entry.expires = None;
                return Ok(Some((route, lease)));
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

struct ActiveRoute {
    routes: Routes,
    route: RouteId,
    generation: [u8; 16],
    graceful: bool,
}

impl Drop for ActiveRoute {
    fn drop(&mut self) {
        let mut active = self.routes.lock().expect("route registry");
        if let Some(entry) = active.get_mut(&self.route)
            && entry.generation == self.generation
        {
            if self.graceful {
                active.remove(&self.route);
            } else {
                entry.access = None;
                entry.expires = Some(Instant::now() + ROUTE_GRACE);
            }
        }
    }
}

async fn forward(mut recv: RelayRead, mut send: RelayWrite, budget: &Budget) -> Result<()> {
    let mut buffer = [0; 8192];
    let chunk = budget.chunk();
    loop {
        let size = recv.read(&mut buffer[..chunk]).await?;
        if size == 0 {
            break;
        }
        budget.reliable(size).await;
        send.write_all(&buffer[..size]).await?;
        send.flush().await?;
    }
    send.shutdown().await?;
    Ok(())
}

async fn send_control(stream: &mut RelayWrite, value: &impl Serialize) -> Result<()> {
    let data = serde_json::to_vec(value)?;
    ensure!(data.len() <= MAX_CONTROL, "中继消息超出长度限制");
    stream.write_u16(u16::try_from(data.len())?).await?;
    stream.write_all(&data).await?;
    stream.flush().await?;
    Ok(())
}

async fn receive_control<T: DeserializeOwned>(stream: &mut RelayRead) -> Result<T> {
    let size = usize::from(stream.read_u16().await?);
    ensure!(size > 0 && size <= MAX_CONTROL, "中继消息长度无效");
    let mut data = [0; MAX_CONTROL];
    stream.read_exact(&mut data[..size]).await?;
    Ok(serde_json::from_slice(&data[..size])?)
}

use std::{
    collections::{BTreeMap, HashSet},
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rustls::pki_types::CertificateDer;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::{
    net::TcpListener,
    sync::{oneshot, watch},
    task::JoinSet,
    time::{Instant, sleep, timeout},
};

use crate::{
    identity::{Identity, PublicIdentity, random_bytes},
    relay::{Registration, RelayLink, RelayPath, RouteId},
    relay_tls::ClientCredentials,
    secure::{RoomId, SecureChannel},
    tunnel::{self, Counters, Message, SocketSide, Stats, Task},
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_MEMBERS: usize = 64;
const MAX_INVITE_LENGTH: usize = 4096;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RelayPolicy {
    #[default]
    Auto,
    PreferUdp,
    TcpOnly,
}

#[derive(Clone, Default)]
pub struct RelayOptions {
    pub trust: Vec<CertificateDer<'static>>,
    pub credentials: Option<Arc<ClientCredentials>>,
    pub policy: RelayPolicy,
}

#[derive(Clone, Serialize)]
pub struct LinkSnapshot {
    pub path: Option<RelayPath>,
    pub rtt_ms: Option<f64>,
    pub reason: Option<&'static str>,
    pub policy: RelayPolicy,
}

type ActiveLink = (Option<Arc<RelayLink>>, Option<&'static str>);
type LinkState = Arc<Mutex<ActiveLink>>;

fn link_snapshot(state: &LinkState, policy: RelayPolicy) -> LinkSnapshot {
    let state = state.lock().expect("room link");
    LinkSnapshot {
        path: state.0.as_ref().map(|link| link.path()),
        rtt_ms: state
            .0
            .as_ref()
            .map(|link| link.rtt())
            .filter(|rtt| !rtt.is_zero())
            .map(|rtt| rtt.as_secs_f64() * 1000.0),
        reason: state.1,
        policy,
    }
}

async fn dial(address: &str, options: &RelayOptions, path: RelayPath) -> Result<Arc<RelayLink>> {
    Ok(Arc::new(
        RelayLink::connect_on(
            address,
            &options.trust,
            options.credentials.as_deref(),
            path,
        )
        .await?,
    ))
}

async fn initial_link(
    address: &str,
    options: &RelayOptions,
) -> Result<(Arc<RelayLink>, Option<&'static str>)> {
    if options.policy != RelayPolicy::TcpOnly
        && let Ok(Ok(link)) = timeout(
            Duration::from_millis(1400),
            dial(address, options, RelayPath::Quic),
        )
        .await
    {
        return Ok((link, None));
    }
    let link = dial(address, options, RelayPath::Tcp).await?;
    let reason =
        (options.policy != RelayPolicy::TcpOnly).then_some("QUIC 未能接入，已使用 TCP/TLS");
    Ok((link, reason))
}

type Switch = (RelayPath, &'static str);

async fn watch_link(link: &RelayLink, policy: &mut watch::Receiver<RelayPolicy>) -> Switch {
    let mut misses = 0;
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                if link.probe().await.is_ok() {
                    misses = 0;
                } else {
                    misses += 1;
                    if misses == 2 {
                        return (RelayPath::Tcp, "线路探测超时");
                    }
                }
            }
            changed = policy.changed() => {
                if changed.is_err() {
                    return (link.path(), "客户端关闭");
                }
                let selected = *policy.borrow_and_update();
                match (selected, link.path()) {
                    (RelayPolicy::TcpOnly, RelayPath::Quic) => return (RelayPath::Tcp, "手动切换到仅 TCP"),
                    (RelayPolicy::Auto | RelayPolicy::PreferUdp, RelayPath::Tcp) => return (RelayPath::Quic, "手动恢复 UDP 优先"),
                    _ => {}
                }
            }
        }
    }
}

async fn switch_link(
    address: &str,
    options: &RelayOptions,
    policy: &mut watch::Receiver<RelayPolicy>,
    path: RelayPath,
) -> Result<Arc<RelayLink>> {
    let selected = *policy.borrow_and_update();
    if path == RelayPath::Quic
        && selected != RelayPolicy::TcpOnly
        && let Ok(Ok(link)) = timeout(
            Duration::from_millis(1100),
            dial(address, options, RelayPath::Quic),
        )
        .await
    {
        return Ok(link);
    }
    dial(address, options, RelayPath::Tcp).await
}

#[derive(Clone, Serialize, Deserialize)]
struct Invitation {
    version: u8,
    relay: String,
    route: RouteId,
    room: RoomId,
    host: PublicIdentity,
    credential: [u8; 16],
}

struct Members {
    invitation: Option<[u8; 16]>,
    expires: Option<Instant>,
    lifetime: Option<Duration>,
    members: BTreeMap<PublicIdentity, Member>,
    revoked: HashSet<PublicIdentity>,
    next_id: u32,
}

struct Member {
    id: u32,
    stats: Arc<Stats>,
    stop: oneshot::Sender<()>,
}

pub struct RoomHost {
    link: LinkState,
    policy: watch::Sender<RelayPolicy>,
    address: String,
    route: RouteId,
    room: RoomId,
    identity: Arc<Identity>,
    members: Arc<Mutex<Members>>,
    task: Task,
}

pub struct RoomGuest {
    link: LinkState,
    policy: watch::Sender<RelayPolicy>,
    address: SocketAddr,
    id: u32,
    stats: Arc<Mutex<Arc<Stats>>>,
    task: Task,
}

#[derive(Clone, Serialize)]
pub struct MemberSnapshot {
    pub id: u32,
    pub online: bool,
    pub counters: Counters,
}

impl RoomHost {
    pub async fn open(
        identity: Arc<Identity>,
        address: String,
        trust: &[CertificateDer<'static>],
        target: SocketAddr,
        lifetime: Option<Duration>,
    ) -> Result<Self> {
        Self::open_with(
            identity,
            address,
            target,
            lifetime,
            RelayOptions {
                trust: trust.to_vec(),
                ..RelayOptions::default()
            },
        )
        .await
    }

    pub async fn open_with(
        identity: Arc<Identity>,
        address: String,
        target: SocketAddr,
        lifetime: Option<Duration>,
        options: RelayOptions,
    ) -> Result<Self> {
        ensure!(
            target.port() != 0 && !target.ip().is_unspecified(),
            "游戏服务地址无效"
        );
        let (relay, reason) = initial_link(&address, &options).await?;
        let registration = relay.register().await?;
        let route = registration.id;
        let room = random_bytes()?;
        let table = Members {
            invitation: Some(random_bytes()?),
            expires: lifetime.map(|duration| Instant::now() + duration),
            lifetime,
            members: BTreeMap::new(),
            revoked: HashSet::new(),
            next_id: 1,
        };
        let members = Arc::new(Mutex::new(table));
        let link = Arc::new(Mutex::new((Some(Arc::clone(&relay)), reason)));
        let (policy, receiver) = watch::channel(options.policy);
        let runner = tokio::spawn(host_session(
            HostSession {
                identity: Arc::clone(&identity),
                members: Arc::clone(&members),
                room,
                target,
                address: address.clone(),
                options,
                link: Arc::clone(&link),
            },
            relay,
            registration,
            receiver,
        ));
        Ok(Self {
            link,
            policy,
            address,
            route,
            room,
            identity,
            members,
            task: Task(runner),
        })
    }

    pub fn invitation(&self) -> Result<Option<String>> {
        let table = self.members.lock().expect("room members");
        let Some(credential) = table.invitation else {
            return Ok(None);
        };
        if table
            .expires
            .is_some_and(|deadline| deadline <= Instant::now())
        {
            return Ok(None);
        }
        let invitation = Invitation {
            version: 1,
            relay: self.address.clone(),
            route: self.route,
            room: self.room,
            host: self.identity.public_key(),
            credential,
        };
        Ok(Some(
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&invitation)?),
        ))
    }

    pub fn rotate_invitation(&self) -> Result<()> {
        let credential = random_bytes()?;
        let mut table = self.members.lock().expect("room members");
        table.rotate(credential);
        Ok(())
    }

    pub fn disable_invitation(&self) {
        self.members.lock().expect("room members").invitation = None;
    }

    pub fn revoke(&self, id: u32) -> Result<()> {
        let credential = random_bytes()?;
        let mut table = self.members.lock().expect("room members");
        let key = table
            .members
            .iter()
            .find_map(|(key, member)| (member.id == id).then_some(*key))
            .context("该成员已离开或撤销")?;
        table.members.remove(&key);
        table.revoked.insert(key);
        table.rotate(credential);
        Ok(())
    }

    pub fn snapshot(&self) -> Vec<MemberSnapshot> {
        self.members
            .lock()
            .expect("room members")
            .members
            .values()
            .map(|member| MemberSnapshot {
                id: member.id,
                online: !member.stop.is_closed(),
                counters: member.stats.snapshot(),
            })
            .collect()
    }

    pub fn relay_rtt(&self) -> Duration {
        self.link
            .lock()
            .expect("room link")
            .0
            .as_ref()
            .map_or(Duration::ZERO, |relay| relay.rtt())
    }

    pub fn link_snapshot(&self) -> LinkSnapshot {
        link_snapshot(&self.link, *self.policy.borrow())
    }

    pub fn set_policy(&self, policy: RelayPolicy) {
        self.policy.send_replace(policy);
    }

    pub fn online(&self) -> bool {
        !self.task.0.is_finished() && self.link.lock().expect("room link").0.is_some()
    }
}

struct HostSession {
    identity: Arc<Identity>,
    members: Arc<Mutex<Members>>,
    room: RoomId,
    target: SocketAddr,
    address: String,
    options: RelayOptions,
    link: LinkState,
}

async fn host_session(
    session: HostSession,
    mut relay: Arc<RelayLink>,
    mut registration: Registration,
    mut policy: watch::Receiver<RelayPolicy>,
) {
    loop {
        let (target, reason) = tokio::select! {
            result = watch_link(&relay, &mut policy) => result,
            () = accept_guests(&session, &relay, &registration) => (RelayPath::Tcp, "中继接入中断"),
        };
        *session.link.lock().expect("room link") = (None, Some(reason));
        let resumed = timeout(Duration::from_secs(4), async {
            let next = switch_link(&session.address, &session.options, &mut policy, target).await?;
            let next_registration = next.resume(&registration).await?;
            Ok::<_, anyhow::Error>((next, next_registration))
        })
        .await;
        let Ok(Ok((next, next_registration))) = resumed else {
            *session.link.lock().expect("room link") = (None, Some("未能恢复中继路由"));
            return;
        };
        relay = next;
        registration = next_registration;
        *session.link.lock().expect("room link") = (Some(Arc::clone(&relay)), Some(reason));
    }
}

async fn accept_guests(session: &HostSession, relay: &Arc<RelayLink>, registration: &Registration) {
    let mut guests = JoinSet::new();
    loop {
        tokio::select! {
            candidate = relay.accept(registration), if guests.len() < MAX_MEMBERS => {
                let Ok((reader, writer)) = candidate else { return; };
                let identity = Arc::clone(&session.identity);
                let members = Arc::clone(&session.members);
                let relay = Arc::clone(relay);
                let room = session.room;
                let target = session.target;
                guests.spawn(async move {
                    let authorized = timeout(HANDSHAKE_TIMEOUT, async {
                        let channel = SecureChannel::respond(reader, writer, &identity, room).await?;
                        authorize(channel, &members).await
                    }).await;
                    if let Ok(Ok((channel, stats, stop))) = authorized {
                        tokio::select! {
                            _ = stop => {}
                            _ = tunnel::run(channel, SocketSide::Host(target), relay, stats) => {}
                        }
                    }
                });
            }
            _ = guests.join_next(), if !guests.is_empty() => {}
        }
    }
}

impl Members {
    fn rotate(&mut self, credential: [u8; 16]) {
        self.invitation = Some(credential);
        self.expires = self.lifetime.map(|duration| Instant::now() + duration);
    }

    fn allow(
        &mut self,
        key: PublicIdentity,
        credential: [u8; 16],
    ) -> Result<(u32, Arc<Stats>, oneshot::Receiver<()>)> {
        ensure!(!self.revoked.contains(&key), "该身份已被房主撤销");
        let id = if let Some(member) = self.members.get(&key) {
            member.id
        } else {
            ensure!(
                self.invitation
                    .is_some_and(|expected| bool::from(expected.ct_eq(&credential)))
                    && self
                        .expires
                        .is_none_or(|deadline| deadline > Instant::now()),
                "邀请已失效"
            );
            ensure!(
                self.members.len() + self.revoked.len() < MAX_MEMBERS,
                "房间已达到成员上限"
            );
            let id = self.next_id;
            self.next_id += 1;
            id
        };
        let (stop, receiver) = oneshot::channel();
        let stats = Arc::new(Stats::default());
        self.members.insert(
            key,
            Member {
                id,
                stats: Arc::clone(&stats),
                stop,
            },
        );
        Ok((id, stats, receiver))
    }
}

async fn authorize(
    mut channel: tunnel::Channel,
    members: &Mutex<Members>,
) -> Result<(tunnel::Channel, Arc<Stats>, oneshot::Receiver<()>)> {
    let Message::Join(credential) = tunnel::receive(&mut channel).await? else {
        bail!("缺少房间加入请求");
    };
    let decision = members
        .lock()
        .expect("room members")
        .allow(channel.remote, credential);
    match decision {
        Ok((id, stats, stop)) => {
            tunnel::send(&mut channel, &Message::Accepted(id)).await?;
            Ok((channel, stats, stop))
        }
        Err(error) => {
            tunnel::send(&mut channel, &Message::Denied).await?;
            Err(error)
        }
    }
}

impl RoomGuest {
    pub async fn join(
        identity: Arc<Identity>,
        invitation: &str,
        trust: &[CertificateDer<'static>],
        local_port: u16,
    ) -> Result<Self> {
        Self::join_with(
            identity,
            invitation,
            local_port,
            RelayOptions {
                trust: trust.to_vec(),
                ..RelayOptions::default()
            },
        )
        .await
    }

    pub async fn join_with(
        identity: Arc<Identity>,
        invitation: &str,
        local_port: u16,
        options: RelayOptions,
    ) -> Result<Self> {
        ensure!(invitation.len() <= MAX_INVITE_LENGTH, "邀请码过长");
        let decoded = URL_SAFE_NO_PAD
            .decode(invitation.trim())
            .context("邀请码格式错误")?;
        let invite: Invitation = serde_json::from_slice(&decoded).context("邀请码格式错误")?;
        ensure!(invite.version == 1, "邀请码版本不兼容");
        let listener = Arc::new(
            TcpListener::bind((Ipv4Addr::LOCALHOST, local_port))
                .await
                .context("无法监听游戏端口，可能已被占用")?,
        );
        let address = listener.local_addr()?;
        let (relay, reason) = initial_link(&invite.relay, &options).await?;
        let (channel, id) = enter_room(&relay, &identity, &invite).await?;
        let stats = Arc::new(Mutex::new(Arc::new(Stats::default())));
        let link = Arc::new(Mutex::new((Some(Arc::clone(&relay)), reason)));
        let (policy, receiver) = watch::channel(options.policy);
        let task = tokio::spawn(guest_session(
            GuestSession {
                identity,
                invite,
                listener,
                options,
                link: Arc::clone(&link),
                stats: Arc::clone(&stats),
                id,
            },
            relay,
            channel,
            receiver,
        ));
        Ok(Self {
            link,
            policy,
            address,
            id,
            stats,
            task: Task(task),
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn snapshot(&self) -> MemberSnapshot {
        MemberSnapshot {
            id: self.id,
            online: !self.task.0.is_finished() && self.link.lock().expect("room link").0.is_some(),
            counters: self.stats.lock().expect("guest counters").snapshot(),
        }
    }

    pub fn relay_rtt(&self) -> Duration {
        self.link
            .lock()
            .expect("room link")
            .0
            .as_ref()
            .map_or(Duration::ZERO, |relay| relay.rtt())
    }

    pub fn link_snapshot(&self) -> LinkSnapshot {
        link_snapshot(&self.link, *self.policy.borrow())
    }

    pub fn set_policy(&self, policy: RelayPolicy) {
        self.policy.send_replace(policy);
    }
}

async fn enter_room(
    relay: &RelayLink,
    identity: &Identity,
    invite: &Invitation,
) -> Result<(tunnel::Channel, u32)> {
    let (reader, writer) = relay.join(invite.route).await?;
    timeout(HANDSHAKE_TIMEOUT, async {
        let mut channel =
            SecureChannel::initiate(reader, writer, identity, invite.room, invite.host)
                .await
                .context("无法验证房主身份或建立加密会话")?;
        tunnel::send(&mut channel, &Message::Join(invite.credential)).await?;
        match tunnel::receive(&mut channel).await? {
            Message::Accepted(id) => Ok((channel, id)),
            Message::Denied => Err(AdmissionDenied.into()),
            _ => bail!("收到无效的房间加入响应"),
        }
    })
    .await
    .context("房间握手超时")?
}

struct GuestSession {
    identity: Arc<Identity>,
    invite: Invitation,
    listener: Arc<TcpListener>,
    options: RelayOptions,
    link: LinkState,
    stats: Arc<Mutex<Arc<Stats>>>,
    id: u32,
}

#[derive(Debug)]
struct AdmissionDenied;

impl std::fmt::Display for AdmissionDenied {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("房主未授予加入资格，请获取新邀请")
    }
}

impl std::error::Error for AdmissionDenied {}

async fn guest_session(
    session: GuestSession,
    mut relay: Arc<RelayLink>,
    mut channel: tunnel::Channel,
    mut policy: watch::Receiver<RelayPolicy>,
) {
    loop {
        let stats = Arc::clone(&session.stats.lock().expect("guest counters"));
        let (path, reason) = tokio::select! {
            (path, reason) = watch_link(&relay, &mut policy) => (Some(path), reason),
            _ = tunnel::run(channel, SocketSide::Guest(Arc::clone(&session.listener)), Arc::clone(&relay), stats) => {
                if relay.probe().await.is_ok() {
                    (None, "房间连接中断，尝试重新接入")
                } else {
                    (Some(RelayPath::Tcp), "中继接入中断")
                }
            }
        };
        *session.link.lock().expect("room link") = (None, Some(reason));
        let resumed = timeout(Duration::from_secs(3), async {
            let next = match path {
                Some(path) => {
                    switch_link(&session.invite.relay, &session.options, &mut policy, path).await?
                }
                None => Arc::clone(&relay),
            };
            loop {
                let attempt = enter_room(&next, &session.identity, &session.invite);
                match timeout(Duration::from_secs(1), attempt).await {
                    Ok(Ok((channel, id))) => {
                        ensure!(id == session.id, "成员授权已变化");
                        break Ok((next, channel));
                    }
                    Ok(Err(error)) if error.is::<AdmissionDenied>() => break Err(error),
                    _ => sleep(Duration::from_millis(100)).await,
                }
            }
        })
        .await;
        let (next, next_channel) = match resumed {
            Ok(Ok(active)) => active,
            Ok(Err(error)) if error.is::<AdmissionDenied>() => {
                *session.link.lock().expect("room link") = (None, Some("房主拒绝了重新接入"));
                return;
            }
            _ => {
                *session.link.lock().expect("room link") = (None, Some("未能恢复房间连接"));
                return;
            }
        };
        relay = next;
        channel = next_channel;
        *session.stats.lock().expect("guest counters") = Arc::new(Stats::default());
        *session.link.lock().expect("room link") = (Some(Arc::clone(&relay)), Some(reason));
    }
}

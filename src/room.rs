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
    sync::oneshot,
    task::JoinSet,
    time::{Instant, timeout},
};

use crate::{
    identity::{Identity, PublicIdentity, random_bytes},
    relay::{RelayLink, RouteId},
    secure::{RoomId, SecureChannel},
    tunnel::{self, Counters, Message, SocketSide, Stats, Task},
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_MEMBERS: usize = 64;
const MAX_INVITE_LENGTH: usize = 4096;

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
    relay: Arc<RelayLink>,
    address: String,
    route: RouteId,
    room: RoomId,
    identity: Arc<Identity>,
    members: Arc<Mutex<Members>>,
    task: Task,
}

pub struct RoomGuest {
    relay: Arc<RelayLink>,
    address: SocketAddr,
    id: u32,
    stats: Arc<Stats>,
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
        ensure!(
            target.port() != 0 && !target.ip().is_unspecified(),
            "游戏服务地址无效"
        );
        let relay = Arc::new(RelayLink::connect(&address, trust).await?);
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
        let runner = {
            let relay = Arc::clone(&relay);
            let identity = Arc::clone(&identity);
            let members = Arc::clone(&members);
            tokio::spawn(async move {
                let mut guests = JoinSet::new();
                loop {
                    tokio::select! {
                        candidate = relay.accept(&registration), if guests.len() < MAX_MEMBERS => {
                            let Ok((reader, writer)) = candidate else { break; };
                            let identity = Arc::clone(&identity);
                            let members = Arc::clone(&members);
                            let relay = Arc::clone(&relay);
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
            })
        };
        Ok(Self {
            relay,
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
        self.relay.rtt()
    }

    pub fn online(&self) -> bool {
        !self.task.0.is_finished()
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
        ensure!(invitation.len() <= MAX_INVITE_LENGTH, "邀请码过长");
        let decoded = URL_SAFE_NO_PAD
            .decode(invitation.trim())
            .context("邀请码格式错误")?;
        let invite: Invitation = serde_json::from_slice(&decoded).context("邀请码格式错误")?;
        ensure!(invite.version == 1, "邀请码版本不兼容");
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, local_port))
            .await
            .context("无法监听游戏端口，可能已被占用")?;
        let address = listener.local_addr()?;
        let relay = Arc::new(RelayLink::connect(&invite.relay, trust).await?);
        let (reader, writer) = relay.join(invite.route).await?;
        let (channel, id) = timeout(HANDSHAKE_TIMEOUT, async {
            let mut channel =
                SecureChannel::initiate(reader, writer, &identity, invite.room, invite.host)
                    .await
                    .context("无法验证房主身份或建立加密会话")?;
            tunnel::send(&mut channel, &Message::Join(invite.credential)).await?;
            let Message::Accepted(id) = tunnel::receive(&mut channel).await? else {
                bail!("房主未授予加入资格，请获取新邀请");
            };
            Ok::<_, anyhow::Error>((channel, id))
        })
        .await
        .context("房间握手超时")??;
        let stats = Arc::new(Stats::default());
        let task = {
            let relay = Arc::clone(&relay);
            let stats = Arc::clone(&stats);
            tokio::spawn(async move {
                let _ = tunnel::run(channel, SocketSide::Guest(listener), relay, stats).await;
            })
        };
        Ok(Self {
            relay,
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
            online: !self.task.0.is_finished(),
            counters: self.stats.snapshot(),
        }
    }

    pub fn relay_rtt(&self) -> Duration {
        self.relay.rtt()
    }
}

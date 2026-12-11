use std::{
    collections::{BTreeMap, HashSet},
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rustls::pki_types::CertificateDer;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::{
    sync::{oneshot, watch},
    task::JoinSet,
    time::{Instant, MissedTickBehavior, interval, sleep, sleep_until, timeout},
};

pub use crate::quality::{
    LinkQualityCause, LinkQualitySnapshot, LinkQualityState, LinkQualityWindow,
};

use crate::{
    identity::{Identity, PublicIdentity, random_bytes},
    mapping::{
        HostMapping, LocalMapping, LocalMappingView, MAX_MAPPINGS, MappingOffer, RoomMappings,
    },
    quality::{PROBE_INTERVAL, ProbeWindow, QUIC_COOLDOWN, REQUIRED_WINDOWS},
    relay::{Registration, RelayLink, RelayPath, RouteId, WireCounters},
    relay_datagram::DatagramCircuit,
    relay_tls::ClientCredentials,
    secure::{RoomId, SecureChannel},
    traffic::TrafficPolicy,
    tunnel::{self, Counters, Message, Stats, Task},
    udp_crypto::DatagramCrypto,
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
    pub tcp_links: Option<u8>,
    pub traffic: TrafficPolicy,
}

#[derive(Clone, Serialize)]
pub struct LinkSnapshot {
    pub path: Option<RelayPath>,
    pub rtt_ms: Option<f64>,
    pub reason: Option<&'static str>,
    pub policy: RelayPolicy,
    pub wire: Option<WireCounters>,
    pub wire_epoch: Option<u64>,
    pub quality: LinkQualitySnapshot,
    pub tcp_links: Option<u8>,
}

struct LinkStatus {
    active: Option<Arc<RelayLink>>,
    reason: Option<&'static str>,
    quality: LinkQualitySnapshot,
}

type LinkState = Arc<Mutex<LinkStatus>>;

fn quality_state(policy: RelayPolicy, path: RelayPath) -> LinkQualityState {
    match (policy, path) {
        (RelayPolicy::Auto, RelayPath::Quic) => LinkQualityState::Observing,
        (RelayPolicy::Auto, RelayPath::Tcp) => LinkQualityState::CoolingDown,
        _ => LinkQualityState::Disabled,
    }
}

fn start_link(
    relay: &Arc<RelayLink>,
    reason: Option<&'static str>,
    policy: RelayPolicy,
) -> LinkState {
    Arc::new(Mutex::new(LinkStatus {
        active: Some(Arc::clone(relay)),
        reason,
        quality: LinkQualitySnapshot {
            state: quality_state(policy, relay.path()),
            ..LinkQualitySnapshot::default()
        },
    }))
}

fn show_link(
    state: &LinkState,
    relay: Option<&Arc<RelayLink>>,
    reason: &'static str,
    quality: LinkQualityState,
) {
    let mut state = state.lock().expect("room link");
    state.active = relay.cloned();
    state.reason = Some(reason);
    state.quality.state = quality;
    state.quality.probes = 0;
    state.quality.consecutive_windows = 0;
}

fn link_snapshot(state: &LinkState, policy: RelayPolicy) -> LinkSnapshot {
    let state = state.lock().expect("room link");
    LinkSnapshot {
        path: state.active.as_ref().map(|link| link.path()),
        rtt_ms: state
            .active
            .as_ref()
            .map(|link| link.rtt())
            .filter(|rtt| !rtt.is_zero())
            .map(|rtt| rtt.as_secs_f64() * 1000.0),
        reason: state.reason,
        policy,
        wire: state.active.as_ref().map(|link| link.wire_counters()),
        wire_epoch: state.active.as_ref().map(|link| link.wire_epoch()),
        quality: state.quality,
        tcp_links: state.active.as_ref().and_then(|link| link.tcp_links()),
    }
}

async fn dial(address: &str, options: &RelayOptions, path: RelayPath) -> Result<Arc<RelayLink>> {
    Ok(Arc::new(
        RelayLink::connect_with_links(
            address,
            &options.trust,
            options.credentials.as_deref(),
            path,
            options.tcp_links.unwrap_or(1),
        )
        .await?,
    ))
}

async fn initial_link(
    address: &str,
    options: &RelayOptions,
) -> Result<(Arc<RelayLink>, Option<&'static str>)> {
    options.traffic.validate()?;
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

enum Switch {
    Rejoin,
    Dial(RelayPath),
    Prepared(Arc<RelayLink>),
}

struct LinkMonitor {
    quic_baseline_ms: Option<f64>,
    retry_quic_at: Instant,
}

impl LinkMonitor {
    fn new() -> Self {
        Self {
            quic_baseline_ms: None,
            retry_quic_at: Instant::now() + QUIC_COOLDOWN,
        }
    }

    fn switched(&mut self, previous: &RelayLink, next: &RelayLink) {
        if previous.wire_epoch() != next.wire_epoch() {
            self.retry_quic_at = Instant::now() + QUIC_COOLDOWN;
        }
    }
}

async fn watch_link(
    link: &RelayLink,
    policy: &mut watch::Receiver<RelayPolicy>,
    state: &LinkState,
    address: &str,
    options: &RelayOptions,
    monitor: &mut LinkMonitor,
) -> (Switch, &'static str) {
    loop {
        let selected = *policy.borrow_and_update();
        if selected == RelayPolicy::TcpOnly && link.path() == RelayPath::Quic {
            return (Switch::Dial(RelayPath::Tcp), "手动切换到仅 TCP");
        }
        let baseline = monitor.quic_baseline_ms;
        state.lock().expect("room link").quality.state = quality_state(selected, link.path());
        tokio::select! {
            biased;
            changed = policy.changed() => {
                if changed.is_err() {
                    return (Switch::Rejoin, "客户端关闭");
                }
                if *policy.borrow() == RelayPolicy::PreferUdp && link.path() == RelayPath::Tcp {
                    return (Switch::Dial(RelayPath::Quic), "手动恢复 UDP 优先");
                }
            }
            result = watch_active_link(link, selected, state, address, options, &mut monitor.quic_baseline_ms) => {
                return result;
            }
            result = watch_quic_recovery(link, state, address, options, baseline, &mut monitor.retry_quic_at),
                if selected == RelayPolicy::Auto && link.path() == RelayPath::Tcp => {
                return result;
            }
        }
    }
}

async fn watch_active_link(
    link: &RelayLink,
    policy: RelayPolicy,
    state: &LinkState,
    address: &str,
    options: &RelayOptions,
    baseline_ms: &mut Option<f64>,
) -> (Switch, &'static str) {
    let observe = policy == RelayPolicy::Auto && link.path() == RelayPath::Quic;
    let mut misses = 0;
    let mut bad_windows = 0;
    let mut tick = interval(PROBE_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut window = ProbeWindow::new(link.wire_counters());
    loop {
        tick.tick().await;
        let rtt = link.probe().await.is_ok().then(|| link.rtt());
        if rtt.is_some() {
            misses = 0;
        } else {
            misses += 1;
            if misses == 2 {
                return (Switch::Dial(RelayPath::Tcp), "线路探测超时");
            }
        }
        if !observe {
            continue;
        }
        let complete = window.record(rtt);
        state.lock().expect("room link").quality.probes = window.probes;
        if !complete {
            continue;
        }
        let counters = link.wire_counters();
        let mut last = std::mem::replace(&mut window, ProbeWindow::new(counters)).finish(counters);
        last.classify(*baseline_ms);
        if last.cause.is_some() {
            bad_windows += 1;
        } else {
            bad_windows = 0;
            if last.probe_timeouts == 0
                && let Some(rtt) = last.median_rtt_ms
            {
                *baseline_ms = Some(baseline_ms.map_or(rtt, |baseline| baseline.min(rtt)));
            }
        }
        let quality = if bad_windows == 0 {
            LinkQualityState::Observing
        } else {
            LinkQualityState::Degraded
        };
        state.lock().expect("room link").quality = LinkQualitySnapshot {
            state: quality,
            probes: 0,
            consecutive_windows: bad_windows,
            window: Some(last),
        };
        if bad_windows >= REQUIRED_WINDOWS
            && let Some(cause) = last.cause
        {
            let next = timeout(Duration::from_millis(1400), async {
                let next = dial(address, options, RelayPath::Tcp).await?;
                next.probe().await?;
                Ok::<_, anyhow::Error>(next)
            })
            .await;
            if let Ok(Ok(next)) = next {
                return (Switch::Prepared(next), cause.fallback_reason());
            }
            // Keep the current access usable and collect new evidence before retrying TCP.
            bad_windows = 0;
            state.lock().expect("room link").reason = Some("TCP/TLS 备用线路不可用，继续使用 QUIC");
        }
    }
}

async fn watch_quic_recovery(
    active: &RelayLink,
    state: &LinkState,
    address: &str,
    options: &RelayOptions,
    baseline_ms: Option<f64>,
    retry_at: &mut Instant,
) -> (Switch, &'static str) {
    loop {
        sleep_until(*retry_at).await;
        *retry_at = Instant::now() + QUIC_COOLDOWN;
        state.lock().expect("room link").quality.state = LinkQualityState::ProbingQuic;
        if let Ok(Ok(candidate)) = timeout(
            Duration::from_millis(1400),
            dial(address, options, RelayPath::Quic),
        )
        .await
        {
            let reference = baseline_ms.unwrap_or(active.rtt().as_micros() as f64 / 1000.0);
            if check_quic_candidate(&candidate, state, reference).await {
                return (
                    Switch::Prepared(candidate),
                    "QUIC 探测已持续稳定，已恢复 QUIC",
                );
            }
        }
        let mut link = state.lock().expect("room link");
        link.quality.state = LinkQualityState::CoolingDown;
        link.quality.probes = 0;
        link.quality.consecutive_windows = 0;
        *retry_at = Instant::now() + QUIC_COOLDOWN;
    }
}

async fn check_quic_candidate(link: &RelayLink, state: &LinkState, baseline_ms: f64) -> bool {
    let mut tick = interval(PROBE_INTERVAL);
    tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut window = ProbeWindow::new(link.wire_counters());
    for consecutive_windows in 1..=REQUIRED_WINDOWS {
        loop {
            tick.tick().await;
            let rtt = link.probe().await.is_ok().then(|| link.rtt());
            let complete = window.record(rtt);
            state.lock().expect("room link").quality.probes = window.probes;
            if complete || rtt.is_none() {
                break;
            }
        }
        let counters = link.wire_counters();
        let mut last = std::mem::replace(&mut window, ProbeWindow::new(counters)).finish(counters);
        last.classify(Some(baseline_ms));
        state.lock().expect("room link").quality.window = Some(last);
        if !last.healthy_for_recovery(baseline_ms) {
            return false;
        }
        state.lock().expect("room link").quality.consecutive_windows = consecutive_windows;
    }
    true
}

async fn switch_link(
    address: &str,
    options: &RelayOptions,
    policy: &mut watch::Receiver<RelayPolicy>,
    current: &Arc<RelayLink>,
    target: Switch,
) -> Result<Arc<RelayLink>> {
    let accepts = |link: &RelayLink| {
        link.path() == RelayPath::Tcp || *policy.borrow() != RelayPolicy::TcpOnly
    };
    match target {
        Switch::Rejoin if accepts(current) => return Ok(Arc::clone(current)),
        Switch::Prepared(link) if accepts(&link) => return Ok(link),
        Switch::Dial(RelayPath::Quic) => {
            let dial = timeout(
                Duration::from_millis(1100),
                dial(address, options, RelayPath::Quic),
            );
            tokio::pin!(dial);
            while *policy.borrow_and_update() != RelayPolicy::TcpOnly {
                tokio::select! {
                    biased;
                    changed = policy.changed() => {
                        if changed.is_err() {
                            break;
                        }
                    }
                    result = &mut dial => {
                        if let Ok(Ok(link)) = result {
                            return Ok(link);
                        }
                        break;
                    }
                }
            }
        }
        _ => {}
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

fn update_traffic(sender: &watch::Sender<TrafficPolicy>, traffic: TrafficPolicy) -> Result<()> {
    traffic.validate()?;
    sender.send_if_modified(|prev| {
        let changed = *prev != traffic;
        *prev = traffic;
        changed
    });
    Ok(())
}

pub struct RoomHost {
    link: LinkState,
    policy: watch::Sender<RelayPolicy>,
    traffic: watch::Sender<TrafficPolicy>,
    address: String,
    route: RouteId,
    room: RoomId,
    identity: Arc<Identity>,
    members: Arc<Mutex<Members>>,
    mappings: Arc<[HostMapping]>,
    task: Task,
}

pub struct RoomGuest {
    link: LinkState,
    policy: watch::Sender<RelayPolicy>,
    traffic: watch::Sender<TrafficPolicy>,
    mappings: Vec<LocalMappingView>,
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
        Self::open_mappings(
            identity,
            address,
            vec![HostMapping::tcp(target)],
            lifetime,
            options,
        )
        .await
    }

    pub async fn open_mappings(
        identity: Arc<Identity>,
        address: String,
        mappings: Vec<HostMapping>,
        lifetime: Option<Duration>,
        options: RelayOptions,
    ) -> Result<Self> {
        ensure!(
            (1..=MAX_MAPPINGS).contains(&mappings.len()),
            "房间需配置 1 到 {MAX_MAPPINGS} 条映射"
        );
        for mapping in &mappings {
            mapping.validate()?;
        }
        let mappings: Arc<[HostMapping]> = mappings.into();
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
        let link = start_link(&relay, reason, options.policy);
        let (policy, receiver) = watch::channel(options.policy);
        let (traffic, updates) = watch::channel(options.traffic);
        let runner = tokio::spawn(host_session(
            HostSession {
                traffic: updates,
                identity: Arc::clone(&identity),
                members: Arc::clone(&members),
                room,
                mappings: Arc::clone(&mappings),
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
            traffic,
            address,
            route,
            room,
            identity,
            members,
            mappings,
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

    pub fn mappings(&self) -> &[HostMapping] {
        &self.mappings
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
            .active
            .as_ref()
            .map_or(Duration::ZERO, |relay| relay.rtt())
    }

    pub fn link_snapshot(&self) -> LinkSnapshot {
        link_snapshot(&self.link, *self.policy.borrow())
    }

    pub fn traffic(&self) -> TrafficPolicy {
        *self.traffic.borrow()
    }

    pub fn set_traffic(&self, traffic: TrafficPolicy) -> Result<()> {
        update_traffic(&self.traffic, traffic)
    }

    pub fn set_policy(&self, policy: RelayPolicy) {
        self.policy.send_replace(policy);
    }

    pub fn online(&self) -> bool {
        !self.task.0.is_finished() && self.link.lock().expect("room link").active.is_some()
    }
}

struct HostSession {
    traffic: watch::Receiver<TrafficPolicy>,
    identity: Arc<Identity>,
    members: Arc<Mutex<Members>>,
    room: RoomId,
    mappings: Arc<[HostMapping]>,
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
    let mut monitor = LinkMonitor::new();
    loop {
        let (target, reason) = tokio::select! {
            result = watch_link(&relay, &mut policy, &session.link, &session.address, &session.options, &mut monitor) => result,
            () = accept_guests(&session, &relay, &registration) => (Switch::Dial(RelayPath::Tcp), "中继接入中断"),
        };
        show_link(&session.link, None, reason, LinkQualityState::Switching);
        let resumed = timeout(Duration::from_secs(4), async {
            let next = switch_link(
                &session.address,
                &session.options,
                &mut policy,
                &relay,
                target,
            )
            .await?;
            let next_registration = next.resume(&registration).await?;
            Ok::<_, anyhow::Error>((next, next_registration))
        })
        .await;
        let Ok(Ok((next, next_registration))) = resumed else {
            show_link(
                &session.link,
                None,
                "未能恢复中继路由",
                LinkQualityState::Disabled,
            );
            return;
        };
        monitor.switched(&relay, &next);
        relay = next;
        registration = next_registration;
        show_link(
            &session.link,
            Some(&relay),
            reason,
            quality_state(*policy.borrow(), relay.path()),
        );
    }
}

async fn accept_guests(session: &HostSession, relay: &Arc<RelayLink>, registration: &Registration) {
    let mut guests = JoinSet::new();
    loop {
        tokio::select! {
            candidate = relay.accept_room(registration), if guests.len() < MAX_MEMBERS => {
                let Ok(circuit) = candidate else { return; };
                let identity = Arc::clone(&session.identity);
                let members = Arc::clone(&session.members);
                let relay = Arc::clone(relay);
                let room = session.room;
                let uplink = session.traffic.clone();
                let mappings = Arc::clone(&session.mappings);
                guests.spawn(async move {
                    let authorized = timeout(HANDSHAKE_TIMEOUT, async {
                        let channel = SecureChannel::respond(circuit.read, circuit.write, &identity, room).await?;
                        authorize(channel, &members, &mappings).await
                    }).await;
                    if let Ok(Ok((channel, stats, stop, crypto))) = authorized {
                        tokio::select! {
                            _ = stop => {}
                            _ = tunnel::run(channel, RoomMappings::Host(mappings), relay, stats, circuit.datagrams, crypto, uplink) => {}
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

    fn check(&self, key: PublicIdentity, credential: [u8; 16]) -> Result<()> {
        ensure!(!self.revoked.contains(&key), "该身份已被房主撤销");
        if !self.members.contains_key(&key) {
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
        }
        Ok(())
    }

    fn allow(
        &mut self,
        key: PublicIdentity,
        credential: [u8; 16],
    ) -> Result<(u32, Arc<Stats>, oneshot::Receiver<()>)> {
        self.check(key, credential)?;
        let id = if let Some(member) = self.members.get(&key) {
            member.id
        } else {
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
    mappings: &[HostMapping],
) -> Result<(
    tunnel::Channel,
    Arc<Stats>,
    oneshot::Receiver<()>,
    DatagramCrypto,
)> {
    let Message::Join {
        credential,
        udp_seed: guest_seed,
    } = tunnel::receive(&mut channel).await?
    else {
        bail!("缺少房间加入请求");
    };
    let preliminary = members
        .lock()
        .expect("room members")
        .check(channel.remote, credential);
    if let Err(error) = preliminary {
        tunnel::send(&mut channel, &Message::Denied).await?;
        return Err(error);
    }
    let udp_seed = random_bytes()?;
    let crypto = DatagramCrypto::from_handshake(guest_seed, udp_seed, true)?;
    let offers = mappings.iter().map(HostMapping::offer).collect();
    tunnel::send(
        &mut channel,
        &Message::Offer {
            mappings: offers,
            udp_seed,
        },
    )
    .await?;
    ensure!(
        matches!(tunnel::receive(&mut channel).await?, Message::Prepared),
        "加入者未确认映射"
    );
    let decision = members
        .lock()
        .expect("room members")
        .allow(channel.remote, credential);
    match decision {
        Ok((id, stats, stop)) => {
            tunnel::send(&mut channel, &Message::Accepted(id)).await?;
            Ok((channel, stats, stop, crypto))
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
        Self::join_mappings(identity, invitation, &[local_port], options).await
    }

    pub async fn join_mappings(
        identity: Arc<Identity>,
        invitation: &str,
        local_ports: &[u16],
        options: RelayOptions,
    ) -> Result<Self> {
        ensure!(invitation.len() <= MAX_INVITE_LENGTH, "邀请码过长");
        let decoded = URL_SAFE_NO_PAD
            .decode(invitation.trim())
            .context("邀请码格式错误")?;
        let invite: Invitation = serde_json::from_slice(&decoded).context("邀请码格式错误")?;
        ensure!(invite.version == 1, "邀请码版本不兼容");
        let (relay, reason) = initial_link(&invite.relay, &options).await?;
        let mut joined =
            enter_room(&relay, &identity, &invite, JoinPlan::Bind(local_ports)).await?;
        let mappings = joined.locals.take().expect("initial mappings");
        let views = mappings
            .iter()
            .map(LocalMapping::view)
            .collect::<Result<_>>()?;
        let id = joined.id;
        let stats = Arc::new(Mutex::new(Arc::new(Stats::default())));
        let link = start_link(&relay, reason, options.policy);
        let (policy, receiver) = watch::channel(options.policy);
        let (traffic, updates) = watch::channel(options.traffic);
        let task = tokio::spawn(guest_session(
            GuestSession {
                traffic: updates,
                identity,
                invite,
                mappings: mappings.into(),
                offers: joined.offers.clone(),
                options,
                link: Arc::clone(&link),
                stats: Arc::clone(&stats),
                id,
            },
            relay,
            joined,
            receiver,
        ));
        Ok(Self {
            link,
            policy,
            traffic,
            mappings: views,
            id,
            stats,
            task: Task(task),
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.mappings[0].address
    }

    pub fn mappings(&self) -> &[LocalMappingView] {
        &self.mappings
    }

    pub fn snapshot(&self) -> MemberSnapshot {
        MemberSnapshot {
            id: self.id,
            online: !self.task.0.is_finished()
                && self.link.lock().expect("room link").active.is_some(),
            counters: self.stats.lock().expect("guest counters").snapshot(),
        }
    }

    pub fn relay_rtt(&self) -> Duration {
        self.link
            .lock()
            .expect("room link")
            .active
            .as_ref()
            .map_or(Duration::ZERO, |relay| relay.rtt())
    }

    pub fn link_snapshot(&self) -> LinkSnapshot {
        link_snapshot(&self.link, *self.policy.borrow())
    }

    pub fn traffic(&self) -> TrafficPolicy {
        *self.traffic.borrow()
    }

    pub fn set_traffic(&self, traffic: TrafficPolicy) -> Result<()> {
        update_traffic(&self.traffic, traffic)
    }

    pub fn set_policy(&self, policy: RelayPolicy) {
        self.policy.send_replace(policy);
    }
}

struct Joined {
    channel: tunnel::Channel,
    id: u32,
    offers: Vec<MappingOffer>,
    locals: Option<Vec<LocalMapping>>,
    datagrams: DatagramCircuit,
    crypto: DatagramCrypto,
}

#[derive(Clone, Copy)]
enum JoinPlan<'a> {
    Bind(&'a [u16]),
    Resume(&'a [MappingOffer]),
}

async fn enter_room(
    relay: &RelayLink,
    identity: &Identity,
    invite: &Invitation,
    plan: JoinPlan<'_>,
) -> Result<Joined> {
    let circuit = relay.join_room(invite.route).await?;
    timeout(HANDSHAKE_TIMEOUT, async {
        let mut channel = SecureChannel::initiate(
            circuit.read,
            circuit.write,
            identity,
            invite.room,
            invite.host,
        )
        .await
        .context("无法验证房主身份或建立加密会话")?;
        let guest_seed = random_bytes()?;
        tunnel::send(
            &mut channel,
            &Message::Join {
                credential: invite.credential,
                udp_seed: guest_seed,
            },
        )
        .await?;
        let (offers, host_seed) = match tunnel::receive(&mut channel).await? {
            Message::Offer { mappings, udp_seed } => (mappings, udp_seed),
            Message::Denied => return Err(AdmissionDenied.into()),
            _ => bail!("收到无效的房间映射"),
        };
        ensure!((1..=MAX_MAPPINGS).contains(&offers.len()), "映射数量无效");
        let locals = match plan {
            JoinPlan::Bind(ports) => {
                ensure!(ports.len() <= offers.len(), "指定的本地端口多于房间映射数");
                let mut sockets = Vec::with_capacity(offers.len());
                for (index, &offer) in offers.iter().enumerate() {
                    let port = ports.get(index).copied().unwrap_or(0);
                    let socket = LocalMapping::bind(offer, port).await.map_err(|error| {
                        let position = index + 1;
                        if error.downcast_ref::<std::io::Error>()
                            .is_some_and(|e| e.kind() == std::io::ErrorKind::AddrInUse)
                        {
                            return anyhow::anyhow!(
                                "映射 {position} 的本地端口 {port} 已被占用，请换个端口或留空自动分配。"
                            );
                        }
                        error.context(format!("映射 {position} 无法启动，请检查本地端口设置。"))
                    })?;
                    sockets.push(socket);
                }
                Some(sockets)
            }
            JoinPlan::Resume(expected) => {
                ensure!(offers == expected, "房间映射已变化，请重新加入");
                None
            }
        };
        let crypto = DatagramCrypto::from_handshake(guest_seed, host_seed, false)?;
        tunnel::send(&mut channel, &Message::Prepared).await?;
        let id = match tunnel::receive(&mut channel).await? {
            Message::Accepted(id) => id,
            Message::Denied => return Err(AdmissionDenied.into()),
            _ => bail!("收到无效的房间加入响应"),
        };
        Ok(Joined {
            channel,
            id,
            offers,
            locals,
            datagrams: circuit.datagrams,
            crypto,
        })
    })
    .await
    .context("房间握手超时")?
}

struct GuestSession {
    traffic: watch::Receiver<TrafficPolicy>,
    identity: Arc<Identity>,
    invite: Invitation,
    mappings: Arc<[LocalMapping]>,
    offers: Vec<MappingOffer>,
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
    mut joined: Joined,
    mut policy: watch::Receiver<RelayPolicy>,
) {
    let mut monitor = LinkMonitor::new();
    loop {
        let stats = Arc::clone(&session.stats.lock().expect("guest counters"));
        let (target, reason) = tokio::select! {
            result = watch_link(&relay, &mut policy, &session.link, &session.invite.relay, &session.options, &mut monitor) => result,
            _ = tunnel::run(joined.channel, RoomMappings::Guest(Arc::clone(&session.mappings)), Arc::clone(&relay), stats, joined.datagrams, joined.crypto, session.traffic.clone()) => {
                let accepts_current = relay.path() == RelayPath::Tcp || *policy.borrow() != RelayPolicy::TcpOnly;
                if accepts_current && relay.probe().await.is_ok() {
                    (Switch::Rejoin, "房间连接中断，尝试重新接入")
                } else {
                    (Switch::Dial(RelayPath::Tcp), "中继接入中断")
                }
            }
        };
        show_link(&session.link, None, reason, LinkQualityState::Switching);
        let resumed = timeout(Duration::from_secs(3), async {
            let next = switch_link(
                &session.invite.relay,
                &session.options,
                &mut policy,
                &relay,
                target,
            )
            .await?;
            loop {
                let attempt = enter_room(
                    &next,
                    &session.identity,
                    &session.invite,
                    JoinPlan::Resume(&session.offers),
                );
                match timeout(Duration::from_secs(1), attempt).await {
                    Ok(Ok(joined)) => {
                        ensure!(joined.id == session.id, "成员授权已变化");
                        break Ok((next, joined));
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
                show_link(
                    &session.link,
                    None,
                    "房主拒绝了重新接入",
                    LinkQualityState::Disabled,
                );
                return;
            }
            _ => {
                show_link(
                    &session.link,
                    None,
                    "未能恢复房间连接",
                    LinkQualityState::Disabled,
                );
                return;
            }
        };
        monitor.switched(&relay, &next);
        relay = next;
        joined = next_channel;
        *session.stats.lock().expect("guest counters") = Arc::new(Stats::default());
        show_link(
            &session.link,
            Some(&relay),
            reason,
            quality_state(*policy.borrow(), relay.path()),
        );
    }
}

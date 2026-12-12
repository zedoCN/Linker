use std::{
    collections::VecDeque,
    convert::Infallible,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, anyhow};
use axum::{
    Json, Router,
    extract::{Path, Request, State},
    http::{Method, StatusCode, header},
    middleware::{self, Next},
    response::{
        Html, IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use linker::{
    identity::Identity,
    mapping::{HostMapping, LocalMappingView},
    room::{LinkSnapshot, MemberSnapshot, RelayOptions, RelayPolicy, RoomGuest, RoomHost},
    traffic::TrafficPolicy,
};
use serde::{Deserialize, Serialize};
use tokio::{
    sync::{Mutex, broadcast},
    time::{MissedTickBehavior, interval},
};

const HISTORY_LIMIT: usize = 15 * 60;

struct App {
    authority: String,
    origin: String,
    token: String,
    cookie_name: String,
    default_relay: String,
    identity: Arc<Identity>,
    options: RelayOptions,
    session: Mutex<Session>,
    events: broadcast::Sender<Sample>,
}

#[derive(Default)]
struct Session {
    room: Option<Room>,
    generation: u64,
    history: VecDeque<Sample>,
}

enum Room {
    Host(RoomHost),
    Guest(RoomGuest),
}

#[derive(Clone, Serialize)]
struct Sample {
    time_ms: u64,
    generation: u64,
    room: Option<RoomView>,
}

#[derive(Clone, Serialize)]
struct RoomView {
    role: &'static str,
    online: bool,
    address: Option<SocketAddr>,
    mappings: MappingsView,
    link: LinkSnapshot,
    traffic: TrafficPolicy,
    members: Vec<MemberSnapshot>,
}

#[derive(Clone, Serialize)]
#[serde(untagged)]
enum MappingsView {
    Host(Vec<HostMapping>),
    Guest(Vec<LocalMappingView>),
}

type WebResult = std::result::Result<Response, WebError>;

pub fn router(
    authority: String,
    default_relay: String,
    identity: Arc<Identity>,
    options: RelayOptions,
) -> Result<Router> {
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(|error| anyhow!("无法生成本地会话：{error}"))?;
    let app = Arc::new(App {
        origin: format!("http://{authority}"),
        cookie_name: format!(
            "linker_session_{}",
            authority.rsplit(':').next().unwrap_or("local")
        ),
        authority,
        token: URL_SAFE_NO_PAD.encode(secret),
        identity,
        options,
        default_relay,
        session: Mutex::new(Session::default()),
        events: broadcast::channel(16).0,
    });
    let weak = Arc::downgrade(&app);
    tokio::spawn(async move {
        let mut tick = interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            let Some(app) = weak.upgrade() else {
                break;
            };
            let mut session = app.session.lock().await;
            let sample = session.sample();
            if sample.room.is_some() {
                if session.history.len() == HISTORY_LIMIT {
                    session.history.pop_front();
                }
                session.history.push_back(sample.clone());
            }
            let _ = app.events.send(sample);
        }
    });
    Ok(Router::new()
        .route("/", get(index))
        .route(
            "/app.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../web/dist/app.css"),
                )
            }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/dist/app.js"),
                )
            }),
        )
        .route(
            "/licenses.txt",
            get(|| async { include_str!("../web/dist/licenses.txt") }),
        )
        .route("/api/status", get(status))
        .route("/api/events", get(events))
        .route("/api/host", post(host))
        .route("/api/join", post(join))
        .route("/api/leave", post(leave))
        .route("/api/policy", post(policy))
        .route("/api/traffic", post(traffic))
        .route("/api/invite", get(invite))
        .route("/api/invite/rotate", post(rotate_invite))
        .route("/api/invite/disable", post(disable_invite))
        .route("/api/members/{id}/revoke", post(revoke))
        .layer(middleware::from_fn_with_state(Arc::clone(&app), guard))
        .with_state(app))
}

async fn guard(State(app): State<Arc<App>>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let value = |name| headers.get(name).and_then(|value| value.to_str().ok());
    if value(header::HOST) != Some(app.authority.as_str())
        || (request.method() != Method::GET && value(header::ORIGIN) != Some(app.origin.as_str()))
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let has_token = value(header::COOKIE).is_some_and(|cookies| {
        cookies
            .split(';')
            .filter_map(|cookie| cookie.trim().split_once('='))
            .any(|(name, token)| {
                name == app.cookie_name && {
                    use subtle::ConstantTimeEq;
                    bool::from(token.as_bytes().ct_eq(app.token.as_bytes()))
                }
            })
    });
    if request.uri().path() != "/" && !has_token {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        "no-store".parse().expect("static header"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        "default-src 'self'; base-uri 'none'; frame-ancestors 'none'; form-action 'self'"
            .parse()
            .expect("static header"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        "no-referrer".parse().expect("static header"),
    );
    response
}

async fn index(State(app): State<Arc<App>>) -> Response {
    let cookie = format!(
        "{}={}; HttpOnly; SameSite=Strict; Path=/",
        app.cookie_name, app.token
    );
    (
        [(header::SET_COOKIE, cookie)],
        Html(include_str!("../web/dist/index.html")),
    )
        .into_response()
}

async fn status(State(app): State<Arc<App>>) -> Response {
    let session = app.session.lock().await;
    Json(serde_json::json!({
        "relay": app.default_relay,
        "tcp_links": app.options.tcp_links.unwrap_or(1),
        "latest": session.sample(),
        "history": session.history,
    }))
    .into_response()
}

async fn events(State(app): State<Arc<App>>) -> Response {
    let mut receiver = app.events.subscribe();
    let updates = async_stream::stream! {
        loop {
            match receiver.recv().await {
                Ok(sample) => {
                    if let Ok(event) = Event::default().json_data(sample) {
                        yield Ok::<_, Infallible>(event);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    };
    Sse::new(updates)
        .keep_alive(KeepAlive::default())
        .into_response()
}

impl Session {
    fn replace(&mut self, room: Option<Room>) {
        self.room = room;
        self.generation = self.generation.wrapping_add(1);
        self.history.clear();
    }

    fn sample(&self) -> Sample {
        let time_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let room = self.room.as_ref().map(|room| match room {
            Room::Host(host) => RoomView {
                role: "host",
                online: host.online(),
                address: None,
                mappings: MappingsView::Host(host.mappings().to_vec()),
                link: host.link_snapshot(),
                traffic: host.traffic(),
                members: host.snapshot(),
            },
            Room::Guest(guest) => {
                let member = guest.snapshot();
                RoomView {
                    role: "guest",
                    online: member.online,
                    address: Some(guest.address()),
                    mappings: MappingsView::Guest(guest.mappings().to_vec()),
                    link: guest.link_snapshot(),
                    traffic: guest.traffic(),
                    members: vec![member],
                }
            }
        });
        Sample {
            time_ms,
            generation: self.generation,
            room,
        }
    }

    fn host(&self) -> std::result::Result<&RoomHost, WebError> {
        match &self.room {
            Some(Room::Host(host)) => Ok(host),
            _ => Err(WebError::conflict("当前客户端不是房主")),
        }
    }

    fn require_idle(&self) -> std::result::Result<(), WebError> {
        if self.room.is_some() {
            return Err(WebError::conflict("请先离开当前房间"));
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct HostRequest {
    tcp_links: Option<u8>,
    #[serde(flatten)]
    traffic: TrafficPolicy,
    relay: String,
    target: Option<SocketAddr>,
    mappings: Option<Vec<HostMapping>>,
    lifetime_minutes: Option<u32>,
    #[serde(default)]
    policy: RelayPolicy,
}

#[derive(Deserialize)]
struct JoinRequest {
    tcp_links: Option<u8>,
    #[serde(flatten)]
    traffic: TrafficPolicy,
    invite: String,
    local_port: Option<u16>,
    local_ports: Option<Vec<u16>>,
    #[serde(default)]
    policy: RelayPolicy,
}

async fn host(State(app): State<Arc<App>>, Json(body): Json<HostRequest>) -> WebResult {
    let mut session = app.session.lock().await;
    session.require_idle()?;
    if body
        .lifetime_minutes
        .is_some_and(|minutes| !(1..=525600).contains(&minutes))
    {
        return Err(WebError(
            StatusCode::BAD_REQUEST,
            "有效期须为 1 到 525600 分钟".into(),
        ));
    }
    let mappings = match (body.mappings, body.target) {
        (Some(mappings), None) => mappings,
        (None, Some(target)) => vec![HostMapping::tcp(target)],
        (Some(_), Some(_)) => return Err(anyhow!("请只提交一种映射配置").into()),
        (None, None) => return Err(anyhow!("请至少配置一条游戏映射").into()),
    };
    let room = RoomHost::open_mappings(
        Arc::clone(&app.identity),
        body.relay.trim().to_owned(),
        mappings,
        body.lifetime_minutes
            .map(|minutes| Duration::from_secs(u64::from(minutes) * 60)),
        RelayOptions {
            policy: body.policy,
            tcp_links: body.tcp_links.or(app.options.tcp_links),
            traffic: body.traffic,
            ..app.options.clone()
        },
    )
    .await?;
    session.replace(Some(Room::Host(room)));
    Ok(Json(session.sample()).into_response())
}

async fn join(State(app): State<Arc<App>>, Json(body): Json<JoinRequest>) -> WebResult {
    let mut session = app.session.lock().await;
    session.require_idle()?;
    let local_ports = match (body.local_ports, body.local_port) {
        (Some(ports), None) => ports,
        (None, port) => port.into_iter().collect(),
        (Some(_), Some(_)) => return Err(anyhow!("请只提交一种本地端口配置").into()),
    };
    let room = RoomGuest::join_mappings(
        Arc::clone(&app.identity),
        &body.invite,
        &local_ports,
        RelayOptions {
            policy: body.policy,
            tcp_links: body.tcp_links.or(app.options.tcp_links),
            traffic: body.traffic,
            ..app.options.clone()
        },
    )
    .await?;
    session.replace(Some(Room::Guest(room)));
    Ok(Json(session.sample()).into_response())
}

async fn leave(State(app): State<Arc<App>>) -> Response {
    let mut session = app.session.lock().await;
    session.replace(None);
    Json(session.sample()).into_response()
}

#[derive(Deserialize)]
struct PolicyRequest {
    policy: RelayPolicy,
}

async fn policy(State(app): State<Arc<App>>, Json(body): Json<PolicyRequest>) -> WebResult {
    let session = app.session.lock().await;
    match &session.room {
        Some(Room::Host(room)) => room.set_policy(body.policy),
        Some(Room::Guest(room)) => room.set_policy(body.policy),
        None => return Err(WebError::conflict("当前没有联机房间")),
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Deserialize)]
struct TrafficRequest {
    generation: u64,
    traffic: TrafficPolicy,
}

async fn traffic(State(app): State<Arc<App>>, Json(body): Json<TrafficRequest>) -> WebResult {
    let session = app.session.lock().await;
    if body.generation != session.generation {
        return Err(WebError::conflict("房间已更换，请重新检查流量策略"));
    }
    match &session.room {
        Some(Room::Host(room)) => room.set_traffic(body.traffic)?,
        Some(Room::Guest(room)) => room.set_traffic(body.traffic)?,
        None => return Err(WebError::conflict("当前没有联机房间")),
    }
    Ok(Json(session.sample()).into_response())
}

async fn invite(State(app): State<Arc<App>>) -> WebResult {
    let session = app.session.lock().await;
    Ok(Json(serde_json::json!({"invite": session.host()?.invitation()?})).into_response())
}

async fn rotate_invite(State(app): State<Arc<App>>) -> WebResult {
    let session = app.session.lock().await;
    session.host()?.rotate_invitation()?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn disable_invite(State(app): State<Arc<App>>) -> WebResult {
    app.session.lock().await.host()?.disable_invitation();
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn revoke(State(app): State<Arc<App>>, Path(id): Path<u32>) -> WebResult {
    let session = app.session.lock().await;
    session.host()?.revoke(id)?;
    Ok(Json(session.sample()).into_response())
}

struct WebError(StatusCode, String);

impl WebError {
    fn conflict(message: &str) -> Self {
        Self(StatusCode::CONFLICT, message.into())
    }
}

impl From<anyhow::Error> for WebError {
    fn from(error: anyhow::Error) -> Self {
        Self(StatusCode::BAD_REQUEST, error.to_string())
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({"error": self.1}))).into_response()
    }
}

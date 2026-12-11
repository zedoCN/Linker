use std::{
    collections::{HashMap, hash_map::Entry},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use bytes::{BufMut, Bytes, BytesMut};
use quinn::Connection;
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
    task::JoinSet,
    time::{Instant, timeout},
};

use crate::relay::{Budget, RelayRead, RelayWrite};

const QUEUE: usize = 16;
pub(crate) const ID_LEN: usize = 16;
pub(crate) const MAX_FRAME: usize = crate::mapping::MAX_UDP_PAYLOAD as usize
    + ID_LEN
    + crate::udp_crypto::OVERHEAD
    + crate::codec::UDP_RAW_HEADER;
const IO_TIMEOUT: Duration = Duration::from_secs(3);

type Id = [u8; ID_LEN];
type Routes = Arc<Mutex<HashMap<Id, Route>>>;

struct Queued {
    payload: Bytes,
    arrival: Instant,
}

struct Route {
    send: mpsc::Sender<Queued>,
    metrics: Arc<DatagramMetrics>,
}

pub(crate) struct DatagramMetrics {
    pub(crate) tag: String,
    pub(crate) receive_full: AtomicU64,
    pub(crate) send_full: AtomicU64,
}

impl DatagramMetrics {
    fn new(id: &Id) -> Self {
        // Both endpoints and the relay can correlate a circuit without logging its ticket.
        let digest = ring::digest::digest(&ring::digest::SHA256, id);
        let prefix = u64::from_be_bytes(digest.as_ref()[..8].try_into().expect("SHA-256 prefix"));
        Self {
            tag: format!("{prefix:016x}"),
            receive_full: AtomicU64::new(0),
            send_full: AtomicU64::new(0),
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum SendFailure {
    Full,
    Oversize,
    Unavailable,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct Ticket {
    pub(crate) id: Id,
    pub(crate) budget: u16,
}

#[derive(Clone)]
pub(crate) struct DatagramAccess(Arc<Access>);

struct Access {
    routes: Routes,
    transport: Transport,
    _tasks: JoinSet<()>,
}

enum Transport {
    Quic(Connection),
    Framed(mpsc::Sender<Bytes>),
}

impl DatagramAccess {
    pub(crate) fn quic(connection: Connection) -> Self {
        let routes = Routes::default();
        let mut tasks = JoinSet::new();
        tasks.spawn({
            let routes = Arc::clone(&routes);
            let connection = connection.clone();
            async move {
                while let Ok(frame) = connection.read_datagram().await {
                    dispatch(&routes, frame);
                }
                routes.lock().expect("datagram routes").clear();
            }
        });
        Self(Arc::new(Access {
            routes,
            transport: Transport::Quic(connection),
            _tasks: tasks,
        }))
    }

    pub(crate) async fn framed(
        mut read: RelayRead,
        mut write: RelayWrite,
        client: bool,
    ) -> Result<Self> {
        if client {
            write.write_u8(1).await?;
            write.flush().await?;
        }
        ensure!(read.read_u8().await? == 1, "UDP 通道版本不匹配");
        if !client {
            write.write_u8(1).await?;
            write.flush().await?;
        }
        let routes = Routes::default();
        let (send, mut frames) = mpsc::channel::<Bytes>(QUEUE);
        let mut tasks = JoinSet::new();
        tasks.spawn({
            let routes = Arc::clone(&routes);
            async move {
                let receive = async {
                    loop {
                        let length = usize::from(read.read_u16().await?);
                        ensure!((ID_LEN..=MAX_FRAME).contains(&length), "UDP 通道帧长度无效");
                        let mut packet = BytesMut::zeroed(length);
                        read.read_exact(&mut packet).await?;
                        dispatch(&routes, packet.freeze());
                    }
                };
                let transmit = async {
                    while let Some(packet) = frames.recv().await {
                        timeout(IO_TIMEOUT, async {
                            write.write_u16(packet.len() as u16).await?;
                            write.write_all(&packet).await?;
                            write.flush().await
                        })
                        .await??;
                    }
                    Ok::<_, anyhow::Error>(())
                };
                let _result: Result<()> = tokio::select! {
                    result = receive => result,
                    result = transmit => result,
                };
                routes.lock().expect("datagram routes").clear();
            }
        });
        Ok(Self(Arc::new(Access {
            routes,
            transport: Transport::Framed(send),
            _tasks: tasks,
        })))
    }

    pub(crate) fn budget(&self) -> usize {
        let limit = match &self.0.transport {
            Transport::Quic(connection) => connection.max_datagram_size().unwrap_or(0),
            Transport::Framed(_) => MAX_FRAME,
        };
        limit.min(MAX_FRAME).saturating_sub(ID_LEN)
    }

    pub(crate) fn healthy(&self) -> bool {
        match &self.0.transport {
            Transport::Quic(_) => true,
            Transport::Framed(send) => !send.is_closed(),
        }
    }

    pub(crate) fn circuit(&self, ticket: Ticket) -> Result<DatagramCircuit> {
        let (send, receive) = mpsc::channel(QUEUE);
        let mut routes = self.0.routes.lock().expect("datagram routes");
        let Entry::Vacant(route) = routes.entry(ticket.id) else {
            anyhow::bail!("UDP 转发通道重复");
        };
        let metrics = Arc::new(DatagramMetrics::new(&ticket.id));
        route.insert(Route {
            send,
            metrics: Arc::clone(&metrics),
        });
        Ok(DatagramCircuit {
            access: self.clone(),
            ticket,
            metrics,
            receive,
        })
    }
}

pub(crate) struct DatagramCircuit {
    access: DatagramAccess,
    ticket: Ticket,
    pub(crate) metrics: Arc<DatagramMetrics>,
    receive: mpsc::Receiver<Queued>,
}

impl DatagramCircuit {
    pub(crate) fn budget(&self) -> usize {
        usize::from(self.ticket.budget).min(self.access.budget())
    }

    pub(crate) fn send(&self, payload: &[u8]) -> Result<(), SendFailure> {
        if payload.len() > self.budget() {
            return Err(SendFailure::Oversize);
        }
        let mut frame = BytesMut::with_capacity(ID_LEN + payload.len());
        frame.put_slice(&self.ticket.id);
        frame.put_slice(payload);
        let frame = frame.freeze();
        let result = match &self.access.0.transport {
            Transport::Quic(connection) => {
                if connection.datagram_send_buffer_space() < frame.len() {
                    Err(SendFailure::Full)
                } else {
                    connection
                        .send_datagram(frame)
                        .map_err(|error| match error {
                            quinn::SendDatagramError::TooLarge => SendFailure::Oversize,
                            _ => SendFailure::Unavailable,
                        })
                }
            }
            Transport::Framed(send) => send.try_send(frame).map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => SendFailure::Full,
                mpsc::error::TrySendError::Closed(_) => SendFailure::Unavailable,
            }),
        };
        if result == Err(SendFailure::Full) {
            self.metrics.send_full.fetch_add(1, Relaxed);
        }
        result
    }

    pub(crate) async fn recv(&mut self) -> Option<Bytes> {
        self.receive.recv().await.map(|packet| packet.payload)
    }
}

impl Drop for DatagramCircuit {
    fn drop(&mut self) {
        self.access
            .0
            .routes
            .lock()
            .expect("datagram routes")
            .remove(&self.ticket.id);
    }
}

fn dispatch(routes: &Routes, frame: Bytes) {
    if frame.len() > MAX_FRAME {
        return;
    }
    let Some(id) = frame
        .get(..ID_LEN)
        .and_then(|value| Id::try_from(value).ok())
    else {
        return;
    };
    if let Some(route) = routes.lock().expect("datagram routes").get(&id)
        && let Err(mpsc::error::TrySendError::Full(_)) = route.send.try_send(Queued {
            payload: frame.slice(ID_LEN..),
            arrival: Instant::now(),
        })
    {
        route.metrics.receive_full.fetch_add(1, Relaxed);
    }
}

// Each direction has a bounded burst and drops packets when its forwarding budget is exhausted.
pub(crate) async fn forward(
    mut a: DatagramCircuit,
    mut b: DatagramCircuit,
    uplink: &Budget,
    downlink: &Budget,
) -> Result<()> {
    let mut up = Direction::new(&a, &b, uplink, "guest_to_host");
    let mut down = Direction::new(&b, &a, downlink, "host_to_guest");
    loop {
        tokio::select! {
            packet = a.receive.recv() => up.forward(packet.context("UDP 转发通道结束")?, &b),
            packet = b.receive.recv() => down.forward(packet.context("UDP 转发通道结束")?, &a),
        }
    }
}

struct Direction<'a> {
    source: Arc<DatagramMetrics>,
    target: Arc<DatagramMetrics>,
    name: &'static str,
    budget: &'a Budget,
    expired: u64,
    limited: u64,
    oversize: u64,
    unavailable: u64,
}

impl<'a> Direction<'a> {
    fn new(
        source: &DatagramCircuit,
        target: &DatagramCircuit,
        budget: &'a Budget,
        name: &'static str,
    ) -> Self {
        Self {
            source: Arc::clone(&source.metrics),
            target: Arc::clone(&target.metrics),
            name,
            budget,
            expired: 0,
            limited: 0,
            oversize: 0,
            unavailable: 0,
        }
    }

    fn forward(&mut self, packet: Queued, target: &DatagramCircuit) {
        if packet.arrival.elapsed() > self.budget.max_age() {
            self.expired += 1;
            return;
        }
        let payload = packet.payload;
        if !self.budget.datagram(payload.len() + ID_LEN) {
            self.limited += 1;
            return;
        }
        match target.send(&payload) {
            Ok(()) | Err(SendFailure::Full) => {}
            Err(SendFailure::Oversize) => self.oversize += 1,
            Err(SendFailure::Unavailable) => self.unavailable += 1,
        }
    }
}

// The stream half can end first and cancel forward(). Report once, even then.
impl Drop for Direction<'_> {
    fn drop(&mut self) {
        let rx = self.source.receive_full.load(Relaxed);
        let tx = self.target.send_full.load(Relaxed);
        if rx | tx | self.expired | self.limited | self.oversize | self.unavailable != 0 {
            eprintln!(
                "udp_drops circuit={} direction={} rx_full={rx} tx_full={tx} limited={} expired={} oversize={} unavailable={}",
                self.source.tag,
                self.name,
                self.limited,
                self.expired,
                self.oversize,
                self.unavailable
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn circuit(id: u8) -> (DatagramCircuit, mpsc::Receiver<Bytes>) {
        let (send, receive) = mpsc::channel(1);
        let access = DatagramAccess(Arc::new(Access {
            routes: Routes::default(),
            transport: Transport::Framed(send),
            _tasks: JoinSet::new(),
        }));
        let circuit = access
            .circuit(Ticket {
                id: [id; ID_LEN],
                budget: 32,
            })
            .unwrap();
        (circuit, receive)
    }

    #[test]
    fn distinguishes_queue_pressure_from_size_limit_and_closed_transport() {
        let (a, _rx) = circuit(1);
        let (b, rx) = circuit(1);
        let budget = Budget::new(crate::relay::Policy {
            rate: 1,
            priority: 0,
            max_age: Duration::from_secs(1),
        });
        let mut up = Direction::new(&a, &b, &budget, "guest_to_host");
        let queued = |len| Queued {
            payload: Bytes::from(vec![0; len]),
            arrival: Instant::now(),
        };
        assert_eq!(a.metrics.tag, b.metrics.tag);
        assert_ne!(a.metrics.tag, DatagramMetrics::new(&[2; ID_LEN]).tag);
        let routes = &a.access.0.routes;
        for _ in 0..QUEUE + 2 {
            dispatch(routes, Bytes::from_static(&[1; ID_LEN + 1]));
        }
        assert_eq!(a.metrics.receive_full.load(Relaxed), 2);
        up.forward(queued(33), &b);
        up.forward(queued(32), &b);
        up.forward(queued(32), &b);
        drop(rx);
        up.forward(queued(32), &b);
        let mut stale = queued(32);
        stale.arrival -= Duration::from_secs(2);
        up.forward(stale, &b);
        assert_eq!(up.expired, 1);
        while budget.datagram(48) {}
        up.forward(queued(32), &b);
        assert_eq!((up.limited, up.oversize, up.unavailable), (1, 1, 1));
        assert_eq!(b.metrics.send_full.load(Relaxed), 1);
        assert_eq!(b.metrics.receive_full.load(Relaxed), 0);
        assert_eq!(a.metrics.send_full.load(Relaxed), 0);
    }
}

use std::{
    collections::{HashMap, hash_map::Entry},
    sync::{Arc, Mutex},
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

use crate::relay::{RelayRead, RelayWrite};

const QUEUE: usize = 16;
const ID_LEN: usize = 16;
const MAX_FRAME: usize = crate::mapping::MAX_UDP_PAYLOAD as usize
    + ID_LEN
    + crate::udp_crypto::OVERHEAD
    + crate::codec::UDP_RAW_HEADER;
const IO_TIMEOUT: Duration = Duration::from_secs(3);

type Id = [u8; ID_LEN];
type Routes = Arc<Mutex<HashMap<Id, mpsc::Sender<Bytes>>>>;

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
        route.insert(send);
        Ok(DatagramCircuit {
            access: self.clone(),
            ticket,
            receive,
        })
    }
}

pub(crate) struct DatagramCircuit {
    access: DatagramAccess,
    ticket: Ticket,
    receive: mpsc::Receiver<Bytes>,
}

impl DatagramCircuit {
    pub(crate) fn budget(&self) -> usize {
        usize::from(self.ticket.budget).min(self.access.budget())
    }

    pub(crate) fn send(&self, payload: &[u8]) -> bool {
        if payload.len() > self.budget() {
            return false;
        }
        let mut frame = BytesMut::with_capacity(ID_LEN + payload.len());
        frame.put_slice(&self.ticket.id);
        frame.put_slice(payload);
        let frame = frame.freeze();
        match &self.access.0.transport {
            Transport::Quic(connection) => {
                connection.datagram_send_buffer_space() >= frame.len()
                    && connection.send_datagram(frame).is_ok()
            }
            Transport::Framed(send) => send.try_send(frame).is_ok(),
        }
    }

    pub(crate) async fn recv(&mut self) -> Option<Bytes> {
        self.receive.recv().await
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
    if let Some(route) = routes.lock().expect("datagram routes").get(&id) {
        let _ = route.try_send(frame.slice(ID_LEN..));
    }
}

// Each direction has a bounded burst and drops packets when its forwarding budget is exhausted.
pub(crate) async fn forward(
    mut a: DatagramCircuit,
    mut b: DatagramCircuit,
    bandwidth: u32,
) -> Result<()> {
    let mut a_quota = Quota::new(bandwidth);
    let mut b_quota = Quota::new(bandwidth);
    loop {
        tokio::select! {
            packet = a.recv() => {
                let payload = packet.context("UDP 转发通道结束")?;
                if a_quota.take(payload.len() + ID_LEN) {
                    b.send(&payload);
                }
            }
            packet = b.recv() => {
                let payload = packet.context("UDP 转发通道结束")?;
                if b_quota.take(payload.len() + ID_LEN) {
                    a.send(&payload);
                }
            }
        }
    }
}

struct Quota {
    rate: f64,
    burst: f64,
    bytes: f64,
    updated: Instant,
}

impl Quota {
    fn new(bandwidth: u32) -> Self {
        let rate = f64::from(bandwidth);
        let burst = (rate / 20.0).clamp(MAX_FRAME as f64, 64.0 * 1024.0);
        Self {
            rate,
            burst,
            bytes: burst,
            updated: Instant::now(),
        }
    }

    fn take(&mut self, size: usize) -> bool {
        let now = Instant::now();
        self.bytes = (self.bytes + (now - self.updated).as_secs_f64() * self.rate).min(self.burst);
        self.updated = now;
        if self.bytes < size as f64 {
            return false;
        }
        self.bytes -= size as f64;
        true
    }
}

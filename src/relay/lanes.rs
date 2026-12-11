//! Group separately authenticated TLS sockets before starting the single yamux session.
//! Group keys never leave TLS. Each socket holds a relay admission slot until teardown.
use std::{
    collections::{HashMap, hash_map::Entry},
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, ensure};
use rustls::pki_types::ServerName;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{OwnedSemaphorePermit, mpsc},
    task::JoinSet,
};
use tokio_rustls::{TlsConnector, server::TlsStream};

use crate::{
    identity::random_bytes,
    relay::split,
    relay_mux::TcpMux,
    relay_tls::ALPN,
    stripe::bond,
    wire::{MeteredTcp, TcpCounters},
};

pub(super) async fn connect(
    address: SocketAddr,
    host: String,
    config: Arc<rustls::ClientConfig>,
    count: u8,
) -> Result<(TcpMux, Vec<Arc<TcpCounters>>)> {
    let key = random_bytes::<32>()?;
    let name = ServerName::try_from(host)?;
    let connector = TlsConnector::from(config);
    let mut tasks = JoinSet::new();
    for index in 0..count {
        let connector = connector.clone();
        let name = name.clone();
        tasks.spawn(async move {
            let socket = TcpStream::connect(address)
                .await
                .context("无法连接 TCP 中继")?;
            socket.set_nodelay(true)?;
            let (socket, counters) = MeteredTcp::new(socket);
            let mut tls = connector
                .connect(name, socket)
                .await
                .context("TCP 中继 TLS 握手失败")?;
            ensure!(
                tls.get_ref().1.alpn_protocol() == Some(ALPN),
                "TCP 中继协议版本不匹配"
            );
            tls.write_u8(count).await?;
            if count > 1 {
                tls.write_u8(index).await?;
                tls.write_all(&key).await?;
            }
            tls.flush().await?;
            Ok::<_, anyhow::Error>((index, tls, counters))
        });
    }
    let mut lanes = Vec::new();
    while let Some(result) = tasks.join_next().await {
        lanes.push(result??);
    }
    lanes.sort_by_key(|lane| lane.0);
    let (mut streams, counters): (Vec<_>, Vec<_>) = lanes
        .into_iter()
        .map(|(_, tls, meter)| (tls, meter))
        .unzip();
    let mux = if count == 1 {
        TcpMux::start(streams.pop().expect("one lane"), yamux::Mode::Client)
    } else {
        TcpMux::start(
            bond(streams.into_iter().map(split).collect()),
            yamux::Mode::Client,
        )
    };
    Ok((mux, counters))
}

type Lane = (u8, TlsStream<TcpStream>, OwnedSemaphorePermit);
type Key = [u8; 32];

struct Pending {
    count: u8,
    mask: u8,
    client: Option<Vec<u8>>,
    send: mpsc::Sender<Lane>,
}

#[derive(Clone, Default)]
pub(super) struct Groups(Arc<Mutex<HashMap<Key, Pending>>>);

struct Registration<'a> {
    groups: &'a Groups,
    key: Key,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.groups.0.lock().expect("TCP groups").remove(&self.key);
    }
}

impl Groups {
    // The first arrival waits for the remaining sockets. The outer handshake
    // deadline drops its registration and all queued permits on cancellation.
    pub(super) async fn accept(
        &self,
        mut tls: TlsStream<TcpStream>,
        slot: OwnedSemaphorePermit,
    ) -> Result<Option<(TcpMux, Vec<OwnedSemaphorePermit>)>> {
        let count = tls.read_u8().await?;
        ensure!((1..=4).contains(&count), "TCP 连接数无效");
        if count == 1 {
            return Ok(Some((TcpMux::start(tls, yamux::Mode::Server), vec![slot])));
        }
        let index = tls.read_u8().await?;
        ensure!(index < count, "TCP 子连接序号无效");
        let mut key = [0; 32];
        tls.read_exact(&mut key).await?;
        let client = tls
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|chain| chain.first())
            .map(|cert| cert.as_ref().to_vec());
        let mut receiver = {
            let mut groups = self.0.lock().expect("TCP groups");
            match groups.entry(key) {
                Entry::Vacant(entry) => {
                    let (send, receive) = mpsc::channel(usize::from(count - 1));
                    entry.insert(Pending {
                        count,
                        mask: 1 << index,
                        client,
                        send,
                    });
                    receive
                }
                Entry::Occupied(mut entry) => {
                    let pending = entry.get_mut();
                    ensure!(
                        pending.count == count
                            && pending.client == client
                            && pending.mask & (1 << index) == 0,
                        "TCP 子连接不匹配"
                    );
                    pending
                        .send
                        .try_send((index, tls, slot))
                        .map_err(|_| anyhow::anyhow!("TCP 连接组已关闭"))?;
                    pending.mask |= 1 << index;
                    return Ok(None);
                }
            }
        };
        let _registration = Registration { groups: self, key };
        let mut lanes = vec![(index, tls, slot)];
        for _ in 1..count {
            lanes.push(receiver.recv().await.context("TCP 子连接未到齐")?);
        }
        lanes.sort_by_key(|lane| lane.0);
        let (streams, slots) = lanes
            .into_iter()
            .map(|(_, tls, slot)| (split(tls), slot))
            .unzip();
        Ok(Some((
            TcpMux::start(bond(streams), yamux::Mode::Server),
            slots,
        )))
    }
}

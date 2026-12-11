use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, UdpSocket};

pub const MAX_MAPPINGS: usize = 8;
pub const MAX_UDP_PAYLOAD: u16 = 8192;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostMapping {
    Tcp {
        target: SocketAddr,
    },
    Udp {
        target: SocketAddr,
        max_payload: u16,
        idle_seconds: u16,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MappingOffer {
    Tcp,
    Udp { max_payload: u16, idle_seconds: u16 },
}

impl HostMapping {
    pub(crate) fn validate(&self) -> Result<()> {
        let target = match self {
            Self::Tcp { target } | Self::Udp { target, .. } => target,
        };
        ensure!(
            target.port() != 0 && !target.ip().is_unspecified(),
            "游戏服务地址无效"
        );
        self.offer().validate()
    }

    pub(crate) fn offer(&self) -> MappingOffer {
        match *self {
            Self::Tcp { .. } => MappingOffer::Tcp,
            Self::Udp {
                max_payload,
                idle_seconds,
                ..
            } => MappingOffer::Udp {
                max_payload,
                idle_seconds,
            },
        }
    }
}

impl MappingOffer {
    pub(crate) fn validate(self) -> Result<()> {
        if let Self::Udp {
            max_payload,
            idle_seconds,
        } = self
        {
            ensure!(
                (1..=MAX_UDP_PAYLOAD).contains(&max_payload),
                "UDP 报文上限需在 1 到 {MAX_UDP_PAYLOAD} 字节之间"
            );
            ensure!(
                (1..=600).contains(&idle_seconds),
                "UDP 空闲回收需在 1 到 600 秒之间"
            );
        }
        Ok(())
    }
}

pub(crate) enum LocalMapping {
    Tcp(Arc<TcpListener>),
    Udp(Arc<UdpSocket>, MappingOffer),
}

#[derive(Clone, Serialize)]
pub struct LocalMappingView {
    pub address: SocketAddr,
    pub offer: MappingOffer,
}

impl LocalMapping {
    pub(crate) async fn bind(offer: MappingOffer, port: u16) -> Result<Self> {
        offer.validate()?;
        let addr = (Ipv4Addr::LOCALHOST, port);
        match offer {
            MappingOffer::Tcp => Ok(Self::Tcp(Arc::new(
                TcpListener::bind(addr)
                    .await
                    .context("无法监听本地 TCP 游戏端口")?,
            ))),
            MappingOffer::Udp { .. } => Ok(Self::Udp(
                Arc::new(
                    UdpSocket::bind(addr)
                        .await
                        .context("无法监听本地 UDP 游戏端口")?,
                ),
                offer,
            )),
        }
    }

    pub(crate) fn view(&self) -> Result<LocalMappingView> {
        let (address, offer) = match self {
            Self::Tcp(listener) => (listener.local_addr()?, MappingOffer::Tcp),
            Self::Udp(socket, offer) => (socket.local_addr()?, *offer),
        };
        Ok(LocalMappingView { address, offer })
    }
}

pub(crate) enum RoomMappings {
    Host(Arc<[HostMapping]>),
    Guest(Arc<[LocalMapping]>),
}

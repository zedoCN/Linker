use std::{
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, UdpSocket};

pub const MAX_MAPPINGS: usize = 8;
pub const MAX_UDP_PAYLOAD: u16 = 8192;
pub const MAX_TCP_CHUNK: u16 = 16_384;
pub const MIN_TCP_CHUNK: u16 = 256;

const fn default_tcp_chunk() -> u16 {
    8192
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Compression {
    #[default]
    Off,
    Lz4 {
        min_bytes: u16,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HostMapping {
    Tcp {
        target: SocketAddr,
        #[serde(default = "default_tcp_chunk")]
        chunk_bytes: u16,
        #[serde(default)]
        compression: Compression,
    },
    Udp {
        target: SocketAddr,
        max_payload: u16,
        idle_seconds: u16,
        #[serde(default)]
        compression: Compression,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MappingOffer {
    Tcp {
        chunk_bytes: u16,
        compression: Compression,
    },
    Udp {
        max_payload: u16,
        idle_seconds: u16,
        compression: Compression,
    },
}

impl HostMapping {
    pub fn tcp(target: SocketAddr) -> Self {
        Self::Tcp {
            target,
            chunk_bytes: default_tcp_chunk(),
            compression: Compression::Off,
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        let target = match self {
            Self::Tcp { target, .. } | Self::Udp { target, .. } => target,
        };
        ensure!(
            target.port() != 0 && !target.ip().is_unspecified(),
            "游戏服务地址无效"
        );
        self.offer().validate()
    }

    pub(crate) fn offer(&self) -> MappingOffer {
        match *self {
            Self::Tcp {
                chunk_bytes,
                compression,
                ..
            } => MappingOffer::Tcp {
                chunk_bytes,
                compression,
            },
            Self::Udp {
                max_payload,
                idle_seconds,
                compression,
                ..
            } => MappingOffer::Udp {
                max_payload,
                idle_seconds,
                compression,
            },
        }
    }
}

impl MappingOffer {
    pub(crate) fn validate(self) -> Result<()> {
        match self {
            Self::Tcp { chunk_bytes, .. } => {
                ensure!(
                    (MIN_TCP_CHUNK..=MAX_TCP_CHUNK).contains(&chunk_bytes),
                    "TCP 数据块需在 {MIN_TCP_CHUNK} 到 {MAX_TCP_CHUNK} 字节之间"
                );
            }
            Self::Udp {
                max_payload,
                idle_seconds,
                ..
            } => {
                ensure!(
                    (1..=MAX_UDP_PAYLOAD).contains(&max_payload),
                    "UDP 报文上限需在 1 到 {MAX_UDP_PAYLOAD} 字节之间"
                );
                ensure!(
                    (1..=600).contains(&idle_seconds),
                    "UDP 空闲回收需在 1 到 600 秒之间"
                );
            }
        }
        if let Compression::Lz4 { min_bytes } = self.compression() {
            ensure!(
                (1..=self.payload_limit()).contains(&usize::from(min_bytes)),
                "LZ4 压缩门槛需在 1 字节到该映射的数据上限之间"
            );
        }
        Ok(())
    }

    pub(crate) fn compression(self) -> Compression {
        match self {
            Self::Tcp { compression, .. } | Self::Udp { compression, .. } => compression,
        }
    }

    pub(crate) fn payload_limit(self) -> usize {
        match self {
            Self::Tcp { chunk_bytes, .. } => usize::from(chunk_bytes),
            Self::Udp { max_payload, .. } => usize::from(max_payload),
        }
    }
}

pub(crate) enum LocalMapping {
    Tcp(Arc<TcpListener>, MappingOffer),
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
            MappingOffer::Tcp { .. } => Ok(Self::Tcp(
                Arc::new(
                    TcpListener::bind(addr)
                        .await
                        .context("无法监听本地 TCP 游戏端口")?,
                ),
                offer,
            )),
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
            Self::Tcp(listener, offer) => (listener.local_addr()?, *offer),
            Self::Udp(socket, offer) => (socket.local_addr()?, *offer),
        };
        Ok(LocalMappingView { address, offer })
    }
}

pub(crate) enum RoomMappings {
    Host(Arc<[HostMapping]>),
    Guest(Arc<[LocalMapping]>),
}

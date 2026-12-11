use std::{
    io::{self, IoSlice},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    task::{Context, Poll},
};

use serde::Serialize;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};

/// Cumulative transport payload bytes for one client-to-relay connection.
#[derive(Clone, Copy, Serialize)]
pub struct WireCounters {
    pub sent: u64,
    pub received: u64,
    pub sent_packets: Option<u64>,
    pub lost_packets: Option<u64>,
}

#[derive(Default)]
pub(crate) struct TcpCounters {
    sent: AtomicU64,
    received: AtomicU64,
}

impl TcpCounters {
    pub(crate) fn snapshot(&self) -> WireCounters {
        WireCounters {
            sent: self.sent.load(Relaxed),
            received: self.received.load(Relaxed),
            sent_packets: None,
            lost_packets: None,
        }
    }
}

pub(crate) struct MeteredTcp {
    socket: TcpStream,
    counters: Arc<TcpCounters>,
}

impl MeteredTcp {
    pub(crate) fn new(socket: TcpStream) -> (Self, Arc<TcpCounters>) {
        let counters = Arc::<TcpCounters>::default();
        (
            Self {
                socket,
                counters: Arc::clone(&counters),
            },
            counters,
        )
    }

    fn record_write(&self, result: Poll<io::Result<usize>>) -> Poll<io::Result<usize>> {
        if let Poll::Ready(Ok(written)) = result {
            self.counters.sent.fetch_add(written as u64, Relaxed);
        }
        result
    }
}

impl AsyncRead for MeteredTcp {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let result = Pin::new(&mut self.socket).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = result {
            let received = buf.filled().len() - before;
            self.counters.received.fetch_add(received as u64, Relaxed);
        }
        result
    }
}

impl AsyncWrite for MeteredTcp {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.socket).poll_write(cx, buf);
        self.record_write(result)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.socket).poll_write_vectored(cx, bufs);
        self.record_write(result)
    }

    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
    };

    #[tokio::test]
    async fn counts_tcp_socket_bytes_in_both_directions() -> io::Result<()> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let (socket, (mut peer, _)) = tokio::try_join!(
            TcpStream::connect(listener.local_addr()?),
            listener.accept()
        )?;
        let (mut socket, counters) = MeteredTcp::new(socket);

        socket.write_all(b"client").await?;
        let written = socket
            .write_vectored(&[IoSlice::new(b"wire"), IoSlice::new(b" test")])
            .await?;
        let sent = 6 + written;
        let mut request = vec![0; sent];
        peer.read_exact(&mut request).await?;
        assert_eq!(request, &b"clientwire test"[..sent]);

        peer.write_all(b"relay response").await?;
        peer.shutdown().await?;
        let mut reply = b"existing ".to_vec();
        socket.read_to_end(&mut reply).await?;
        socket.flush().await?;
        socket.shutdown().await?;
        assert_eq!(reply, b"existing relay response");

        let snapshot = counters.snapshot();
        assert_eq!(snapshot.sent, sent as u64);
        assert_eq!(snapshot.received, 14);
        assert_eq!(snapshot.lost_packets, None);
        Ok(())
    }
}

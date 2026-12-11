use std::{future::poll_fn, sync::Arc, task::Poll};

use anyhow::{Context, Result};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Mutex, mpsc, oneshot},
    task::AbortHandle,
};
use tokio_util::compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt};

use crate::relay::{Circuit, split};

type OpenRequest = oneshot::Sender<yamux::Stream>;

#[derive(Clone)]
pub(crate) struct TcpMux(Arc<Mux>);

struct Mux {
    open: mpsc::Sender<OpenRequest>,
    inbound: Mutex<mpsc::Receiver<yamux::Stream>>,
    task: AbortHandle,
}

impl Drop for Mux {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TcpMux {
    pub(crate) fn start(
        socket: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
        mode: yamux::Mode,
    ) -> Self {
        let (open, mut requests) = mpsc::channel::<OpenRequest>(32);
        let (incoming, inbound) = mpsc::channel(32);
        let task = tokio::spawn(async move {
            let mut config = yamux::Config::default();
            // Leave room for all authorized members, in-flight joins and control streams.
            config.set_max_num_streams(128);
            config.set_max_connection_receive_window(Some(32 * 1024 * 1024));
            let mut mux = yamux::Connection::new(socket.compat(), config, mode);
            let mut request = None;
            while let Some(()) = poll_fn(|cx| {
                if request.is_none() {
                    match requests.poll_recv(cx) {
                        Poll::Ready(Some(new)) => request = Some(new),
                        Poll::Ready(None) => return Poll::Ready(None),
                        Poll::Pending => {}
                    }
                }
                if let Some(response) = &request {
                    if response.is_closed() {
                        request = None;
                        return Poll::Ready(Some(()));
                    }
                    match mux.poll_new_outbound(cx) {
                        Poll::Ready(Ok(stream)) => {
                            let _ = request.take().expect("open request").send(stream);
                            return Poll::Ready(Some(()));
                        }
                        Poll::Ready(Err(_)) => return Poll::Ready(None),
                        Poll::Pending => {}
                    }
                }
                match mux.poll_next_inbound(cx) {
                    Poll::Ready(Some(Ok(stream))) => {
                        let _ = incoming.try_send(stream);
                        Poll::Ready(Some(()))
                    }
                    Poll::Ready(None | Some(Err(_))) => Poll::Ready(None),
                    Poll::Pending => Poll::Pending,
                }
            })
            .await
            {}
        });
        Self(Arc::new(Mux {
            open,
            inbound: Mutex::new(inbound),
            task: task.abort_handle(),
        }))
    }

    pub(crate) async fn open(&self) -> Result<Circuit> {
        let (response, stream) = oneshot::channel();
        self.0
            .open
            .send(response)
            .await
            .context("TCP 中继接入已结束")?;
        Ok(split(stream.await.context("TCP 中继流打开失败")?.compat()))
    }

    pub(crate) async fn accept(&self) -> Result<Circuit> {
        let stream = self
            .0
            .inbound
            .lock()
            .await
            .recv()
            .await
            .context("TCP 中继接入已结束")?;
        Ok(split(stream.compat()))
    }
}

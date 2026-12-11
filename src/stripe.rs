use std::{
    future::Future,
    io,
    pin::{Pin, pin},
    sync::{Arc, OnceLock},
    task::{Context, Poll, ready},
};

use bytes::{Buf, Bytes};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    sync::{mpsc, oneshot},
    task::{AbortHandle, JoinSet},
};
use tokio_util::sync::PollSender;

use crate::relay::{Circuit, RelayRead, RelayWrite};

const BLOCK: usize = 16 * 1024;
const QUEUE: usize = 8;

// Both ends choose the lane with the fewest preceding payload bytes, breaking
// ties by lane index. This keeps variable-sized frames balanced and needs no
// sequence number or unbounded out-of-order buffer.
fn next_lane(positions: &[usize]) -> usize {
    positions
        .iter()
        .enumerate()
        .min_by_key(|&(_, position)| position)
        .expect("striped connection has lanes")
        .0
}

fn advance(positions: &mut [usize], lane: usize, len: usize) {
    let minimum = positions[lane];
    for position in positions.iter_mut() {
        *position -= minimum;
    }
    positions[lane] += len;
}

// A two-byte big-endian length prefixes each block. A zero length ends that
// lane's write direction and must be followed by a clean transport shutdown.
pub(crate) fn bond(lanes: Vec<Circuit>) -> impl AsyncRead + AsyncWrite + Send + Unpin + 'static {
    assert!((2..=4).contains(&lanes.len()));
    let mut workers = JoinSet::new();
    let mut stripes = Vec::with_capacity(lanes.len());
    let failure = Arc::new(OnceLock::new());
    for (read, write) in lanes {
        let (received, input) = mpsc::channel(QUEUE);
        let (out, mut outgoing) = mpsc::channel(QUEUE);
        let (close, closed) = oneshot::channel();
        let failure = failure.clone();
        workers.spawn(async move {
            let result =
                tokio::try_join!(receive(read, &received), send(write, &mut outgoing, close));
            if let Err(error) = result {
                let _ = failure.set(error);
                return false;
            }
            true
        });
        stripes.push(Lane {
            input,
            output: PollSender::new(out),
            flushed: None,
            closed: Some(closed),
        });
    }
    let task = tokio::spawn(async move { while let Some(Ok(true)) = workers.join_next().await {} });
    Bond {
        read_positions: vec![0; stripes.len()],
        write_positions: vec![0; stripes.len()],
        lanes: stripes,
        pending: Bytes::new(),
        received_fins: 0,
        closing: false,
        failure,
        task: task.abort_handle(),
    }
}

async fn receive(mut read: RelayRead, received: &mpsc::Sender<Option<Bytes>>) -> io::Result<()> {
    loop {
        let slot = received.reserve().await.map_err(|_| disconnected())?;
        let size = usize::from(read.read_u16().await?);
        if size == 0 {
            if read.read(&mut [0]).await? != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "data after stripe FIN",
                ));
            }
            slot.send(None);
            return Ok(());
        }
        if size > BLOCK {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "stripe frame is too large",
            ));
        }
        let mut frame = vec![0; size];
        read.read_exact(&mut frame).await?;
        slot.send(Some(frame.into()));
    }
}

struct Outgoing {
    frame: Vec<u8>,
    flushed: oneshot::Sender<()>,
}

async fn send(
    mut write: RelayWrite,
    outgoing: &mut mpsc::Receiver<Outgoing>,
    closed: oneshot::Sender<()>,
) -> io::Result<()> {
    while let Some(Outgoing { frame, flushed }) = outgoing.recv().await {
        write.write_all(&frame).await?;
        write.flush().await?;
        let _ = flushed.send(());
    }
    write.write_u16(0).await?;
    write.shutdown().await?;
    let _ = closed.send(());
    Ok(())
}

struct Lane {
    input: mpsc::Receiver<Option<Bytes>>,
    output: PollSender<Outgoing>,
    flushed: Option<oneshot::Receiver<()>>,
    closed: Option<oneshot::Receiver<()>>,
}

struct Bond {
    lanes: Vec<Lane>,
    read_positions: Vec<usize>,
    write_positions: Vec<usize>,
    pending: Bytes,
    received_fins: usize,
    closing: bool,
    failure: Arc<OnceLock<io::Error>>,
    task: AbortHandle,
}

impl Drop for Bond {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn disconnected() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionReset,
        "striped connection was interrupted",
    )
}

impl Bond {
    fn error(&self) -> Option<io::Error> {
        self.failure
            .get()
            .map(|error| io::Error::new(error.kind(), error.to_string()))
    }
}

impl AsyncRead for Bond {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if buf.remaining() == 0 || this.received_fins == this.lanes.len() {
                return Poll::Ready(Ok(()));
            }
            if let Some(error) = this.error() {
                return Poll::Ready(Err(error));
            }
            if !this.pending.is_empty() {
                let size = buf.remaining().min(this.pending.len());
                buf.put_slice(&this.pending[..size]);
                this.pending.advance(size);
                return Poll::Ready(Ok(()));
            }
            let lane = (next_lane(&this.read_positions) + this.received_fins) % this.lanes.len();
            match ready!(this.lanes[lane].input.poll_recv(cx)) {
                Some(Some(frame)) if this.received_fins == 0 => {
                    advance(&mut this.read_positions, lane, frame.len());
                    this.pending = frame;
                }
                Some(None) => this.received_fins += 1,
                Some(Some(_)) => {
                    let error = io::Error::new(
                        io::ErrorKind::InvalidData,
                        "stripe lanes ended at different positions",
                    );
                    let _ = this.failure.set(error);
                    this.task.abort();
                }
                None => return Poll::Ready(Err(this.error().unwrap_or_else(disconnected))),
            }
        }
    }
}

impl AsyncWrite for Bond {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if let Some(error) = this.error() {
            return Poll::Ready(Err(error));
        }
        if this.closing {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stripe writer is closed",
            )));
        }
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let lane = next_lane(&this.write_positions);
        if ready!(this.lanes[lane].output.poll_reserve(cx)).is_err() {
            return Poll::Ready(Err(this.error().unwrap_or_else(disconnected)));
        }
        let size = data.len().min(BLOCK);
        let mut frame = Vec::with_capacity(2 + size);
        frame.extend_from_slice(&(size as u16).to_be_bytes());
        frame.extend_from_slice(&data[..size]);
        let (flushed, ack) = oneshot::channel();
        let stripe = &mut this.lanes[lane];
        stripe
            .output
            .send_item(Outgoing { frame, flushed })
            .map_err(|_| disconnected())?;
        stripe.flushed = Some(ack);
        advance(&mut this.write_positions, lane, size);
        Poll::Ready(Ok(size))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if let Some(error) = this.error() {
            return Poll::Ready(Err(error));
        }
        let mut pending = false;
        for lane in &mut this.lanes {
            if let Some(ack) = &mut lane.flushed {
                match pin!(ack).poll(cx) {
                    Poll::Ready(Ok(())) => lane.flushed = None,
                    Poll::Ready(Err(_)) => {
                        return Poll::Ready(Err(this.error().unwrap_or_else(disconnected)));
                    }
                    Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if !self.closing {
            self.closing = true;
            for lane in &mut self.lanes {
                lane.output.close();
                // The worker acknowledges shutdown after all queued writes drain.
                lane.flushed = lane.closed.take();
            }
        }
        self.poll_flush(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::{
        io::{DuplexStream, duplex},
        time::timeout,
    };

    use super::*;
    use crate::relay::split;

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);
    const WAIT_FOR_PENDING: Duration = Duration::from_millis(20);

    fn pairs(capacities: &[usize]) -> (Vec<Circuit>, Vec<DuplexStream>) {
        capacities
            .iter()
            .map(|&size| {
                let (local, remote) = duplex(size);
                (split(local), remote)
            })
            .unzip()
    }

    async fn write_and_close(mut writer: impl AsyncWrite + Unpin, payload: &[u8]) {
        for chunk in payload.chunks(BLOCK + 12) {
            let (header, body) = chunk.split_at(chunk.len().min(12));
            writer.write_all(header).await.unwrap();
            writer.write_all(body).await.unwrap();
        }
        writer.shutdown().await.unwrap();
    }

    async fn read_to_end(mut reader: impl AsyncRead + Unpin) -> Vec<u8> {
        let mut data = Vec::new();
        reader.read_to_end(&mut data).await.unwrap();
        data
    }

    #[tokio::test]
    async fn four_lanes_preserve_both_byte_streams() {
        let (lanes, peers) = pairs(&[257, BLOCK + 2, 509, 4096]);
        let (read_a, write_a) = tokio::io::split(bond(lanes));
        let (read_b, write_b) = tokio::io::split(bond(peers.into_iter().map(split).collect()));
        let a: Vec<u8> = (0..500_123_usize).map(|n| (n ^ (n >> 9)) as u8).collect();
        let b: Vec<u8> = (0..400_345_usize).map(|n| (n ^ (n >> 7)) as u8).collect();
        let (seen_a, _, seen_b, _) = timeout(TEST_TIMEOUT, async {
            tokio::join!(
                read_to_end(read_a),
                write_and_close(write_a, &a),
                read_to_end(read_b),
                write_and_close(write_b, &b)
            )
        })
        .await
        .unwrap();
        assert_eq!(seen_a, b);
        assert_eq!(seen_b, a);
    }

    #[tokio::test]
    async fn balances_payload_bytes_when_write_sizes_alternate() {
        let (lanes, peers) = pairs(&[128 * 1024; 4]);
        let mut writer = bond(lanes);
        timeout(TEST_TIMEOUT, async {
            for _ in 0..32 {
                writer.write_all(&[0; 12]).await.unwrap();
                writer.write_all(&[1; 4096]).await.unwrap();
            }
            writer.shutdown().await.unwrap();
            let mut totals = Vec::new();
            for mut lane in peers {
                let mut total = 0;
                loop {
                    let len = usize::from(lane.read_u16().await.unwrap());
                    if len == 0 {
                        break;
                    }
                    lane.read_exact(&mut vec![0; len]).await.unwrap();
                    total += len;
                }
                assert_eq!(lane.read(&mut [0]).await.unwrap(), 0);
                totals.push(total);
            }
            assert_eq!(totals.iter().sum::<usize>(), 32 * (4096 + 12));
            assert!(totals.iter().max().unwrap() - totals.iter().min().unwrap() <= 4096);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn one_direction_closes_while_the_other_can_still_write() {
        let (lanes, peers) = pairs(&[4; 3]);
        let mut a = bond(lanes);
        let mut b = bond(peers.into_iter().map(split).collect());
        timeout(TEST_TIMEOUT, async {
            a.write_all(b"request").await.unwrap();
            let mut request = [0; 7];
            b.read_exact(&mut request).await.unwrap();
            assert_eq!(&request, b"request");
            a.shutdown().await.unwrap();
            assert_eq!(b.read(&mut [0]).await.unwrap(), 0);
            b.write_all(b"response").await.unwrap();
            b.shutdown().await.unwrap();
            assert_eq!(read_to_end(a).await, b"response");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn failure_on_a_later_lane_wakes_reads_and_closes_the_others() {
        for (frame, expected) in [
            (&[0x40, 0x01][..], io::ErrorKind::InvalidData),
            (&[0x00, 0x02, 0x01][..], io::ErrorKind::UnexpectedEof),
            (&[0x00, 0x00, 0x01][..], io::ErrorKind::InvalidData),
        ] {
            let (lanes, mut peers) = pairs(&[64; 2]);
            let mut bond = bond(lanes);
            let mut broken = peers.pop().unwrap();
            let mut other = peers.pop().unwrap();
            timeout(TEST_TIMEOUT, async {
                broken.write_all(frame).await.unwrap();
                broken.shutdown().await.unwrap();
                assert_eq!(bond.read(&mut [0]).await.unwrap_err().kind(), expected);
                assert_eq!(other.read(&mut [0]).await.unwrap(), 0);
                assert!(bond.write(b"again").await.is_err());
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn rejects_a_frame_after_the_logical_stream_should_have_ended() {
        let (lanes, mut peers) = pairs(&[64; 2]);
        let mut bond = bond(lanes);
        timeout(TEST_TIMEOUT, async {
            peers[0].write_u16(0).await.unwrap();
            peers[0].shutdown().await.unwrap();
            peers[1].write_all(&[0, 1, 42]).await.unwrap();
            assert_eq!(
                bond.read(&mut [0]).await.unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(peers[1].read(&mut [0]).await.unwrap(), 0);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn slow_lane_bounds_writes_and_blocks_flush_until_drained() {
        let fast_capacity = (QUEUE + 1) * (BLOCK + 2);
        let (lanes, mut peers) = pairs(&[128, fast_capacity]);
        let mut bond = bond(lanes);
        let block = vec![0; BLOCK];
        timeout(TEST_TIMEOUT, async {
            for _ in 0..2 * (QUEUE + 1) {
                bond.write_all(&block).await.unwrap();
            }
            assert!(timeout(WAIT_FOR_PENDING, bond.write(&block)).await.is_err());
            assert!(timeout(WAIT_FOR_PENDING, bond.flush()).await.is_err());
            let (flushed, drained) = tokio::join!(bond.flush(), async {
                peers[0]
                    .read_exact(&mut vec![0; fast_capacity])
                    .await
                    .unwrap()
            });
            flushed.unwrap();
            assert_eq!(drained, fast_capacity);
            drop(bond);
            assert_eq!(peers[0].read(&mut [0]).await.unwrap(), 0);
            assert_eq!(read_to_end(&mut peers[1]).await.len(), fast_capacity);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn later_lane_cannot_accumulate_an_unbounded_reorder_buffer() {
        let (lanes, mut peers) = pairs(&[32; 2]);
        let mut bond = bond(lanes);
        timeout(TEST_TIMEOUT, async {
            let mut frame = vec![0; BLOCK + 2];
            frame[..2].copy_from_slice(&(BLOCK as u16).to_be_bytes());
            for _ in 0..QUEUE {
                peers[1].write_all(&frame).await.unwrap();
            }
            assert!(
                timeout(WAIT_FOR_PENDING, peers[1].write_all(&frame))
                    .await
                    .is_err()
            );
            peers[0].write_all(&[0, 1, 42]).await.unwrap();
            assert_eq!(bond.read_u8().await.unwrap(), 42);
            let mut data = vec![0; BLOCK];
            bond.read_exact(&mut data).await.unwrap();
        })
        .await
        .unwrap();
    }
}

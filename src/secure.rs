use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, ensure};
use snow::{Builder, HandshakeState, TransportState};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::identity::{Identity, PublicIdentity};

pub type RoomId = [u8; 16];

const ROOM_PROTOCOL: u16 = 2;
const PROLOGUE_PREFIX: &[u8; 12] = b"linker-room\0";
const NOISE_PROTOCOL: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";
const TAG_SIZE: usize = 16;
const MAX_NOISE_MESSAGE: usize = u16::MAX as usize;
pub const MAX_PLAINTEXT: usize = MAX_NOISE_MESSAGE - TAG_SIZE;

pub struct SecureChannel<R, W> {
    pub reader: SecureReader<R>,
    pub writer: SecureWriter<W>,
    pub remote: PublicIdentity,
}

pub struct SecureReader<R> {
    stream: R,
    state: Arc<Mutex<TransportState>>,
}

pub struct SecureWriter<W> {
    stream: W,
    state: Arc<Mutex<TransportState>>,
}

impl<R: AsyncRead + Unpin, W: AsyncWrite + Unpin> SecureChannel<R, W> {
    pub async fn initiate(
        mut reader: R,
        mut writer: W,
        identity: &Identity,
        room: RoomId,
        host: PublicIdentity,
    ) -> Result<Self> {
        let context = prologue(room);
        let mut handshake = builder(identity, &context)?
            .remote_public_key(&host)?
            .build_initiator()?;
        send_handshake(&mut writer, &mut handshake).await?;
        receive_handshake(&mut reader, &mut handshake).await?;
        Self::finish(reader, writer, handshake)
    }

    pub async fn respond(
        mut reader: R,
        mut writer: W,
        identity: &Identity,
        room: RoomId,
    ) -> Result<Self> {
        let context = prologue(room);
        let mut handshake = builder(identity, &context)?.build_responder()?;
        receive_handshake(&mut reader, &mut handshake).await?;
        send_handshake(&mut writer, &mut handshake).await?;
        Self::finish(reader, writer, handshake)
    }

    fn finish(reader: R, writer: W, handshake: HandshakeState) -> Result<Self> {
        let remote = handshake
            .get_remote_static()
            .context("Noise 对端身份缺失")?
            .try_into()?;
        let state = Arc::new(Mutex::new(handshake.into_transport_mode()?));
        Ok(Self {
            reader: SecureReader {
                stream: reader,
                state: Arc::clone(&state),
            },
            writer: SecureWriter {
                stream: writer,
                state,
            },
            remote,
        })
    }
}

impl<R: AsyncRead + Unpin> SecureReader<R> {
    /// A failed or interrupted read terminates this ordered encrypted channel.
    pub async fn receive(&mut self) -> Result<Vec<u8>> {
        let encrypted = read_frame(&mut self.stream, MAX_NOISE_MESSAGE).await?;
        let size = encrypted.len();
        ensure!(size >= TAG_SIZE, "Noise 密文长度无效");
        let mut plaintext = vec![0; size - TAG_SIZE];
        let length = self
            .state
            .lock()
            .map_err(|_| anyhow!("Noise 会话不可用"))?
            .read_message(&encrypted, &mut plaintext)
            .context("Noise 消息认证失败")?;
        plaintext.truncate(length);
        Ok(plaintext)
    }
}

impl<W: AsyncWrite + Unpin> SecureWriter<W> {
    /// A failed or interrupted write terminates this ordered encrypted channel.
    pub async fn send(&mut self, plaintext: &[u8]) -> Result<()> {
        ensure!(plaintext.len() <= MAX_PLAINTEXT, "Noise 消息超出长度限制");
        let mut encrypted = vec![0; plaintext.len() + TAG_SIZE];
        let length = self
            .state
            .lock()
            .map_err(|_| anyhow!("Noise 会话不可用"))?
            .write_message(plaintext, &mut encrypted)?;
        write_frame(&mut self.stream, &encrypted[..length]).await
    }
}

fn prologue(room: RoomId) -> [u8; 30] {
    let mut bytes = [0; 30];
    bytes[..12].copy_from_slice(PROLOGUE_PREFIX);
    bytes[12..14].copy_from_slice(&ROOM_PROTOCOL.to_be_bytes());
    bytes[14..].copy_from_slice(&room);
    bytes
}

fn builder<'a>(identity: &'a Identity, prologue: &'a [u8]) -> Result<Builder<'a>> {
    Ok(Builder::new(NOISE_PROTOCOL.parse()?)
        .local_private_key(identity.private_key())?
        .prologue(prologue)?)
}

async fn send_handshake(
    writer: &mut (impl AsyncWrite + Unpin),
    handshake: &mut HandshakeState,
) -> Result<()> {
    let mut message = [0; 256];
    let length = handshake.write_message(&[], &mut message)?;
    write_frame(writer, &message[..length]).await
}

async fn receive_handshake(
    reader: &mut (impl AsyncRead + Unpin),
    handshake: &mut HandshakeState,
) -> Result<()> {
    let message = read_frame(reader, 256).await?;
    let length = handshake
        .read_message(&message, &mut [0; 256])
        .context("Noise 握手认证失败")?;
    ensure!(length == 0, "Noise 握手不接收应用数据");
    Ok(())
}

async fn read_frame(reader: &mut (impl AsyncRead + Unpin), limit: usize) -> Result<Vec<u8>> {
    let size = usize::from(reader.read_u16().await?);
    ensure!(size > 0 && size <= limit, "Noise 帧长度超限");
    let mut data = vec![0; size];
    reader.read_exact(&mut data).await?;
    Ok(data)
}

async fn write_frame(writer: &mut (impl AsyncWrite + Unpin), data: &[u8]) -> Result<()> {
    writer.write_u16(u16::try_from(data.len())?).await?;
    writer.write_all(data).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, split};

    #[tokio::test]
    async fn authenticates_both_endpoints_and_carries_bidirectional_data() -> Result<()> {
        let host = Identity::generate()?;
        let guest = Identity::generate()?;
        let room = [17; 16];
        let (host_io, guest_io) = duplex(256);
        let (host_read, host_write) = split(host_io);
        let (guest_read, guest_write) = split(guest_io);
        let (mut host_channel, mut guest_channel) = tokio::try_join!(
            SecureChannel::respond(host_read, host_write, &host, room),
            SecureChannel::initiate(guest_read, guest_write, &guest, room, host.public_key()),
        )?;
        assert_eq!(host_channel.remote, guest.public_key());
        assert_eq!(guest_channel.remote, host.public_key());
        guest_channel.writer.send(b"join proof").await?;
        assert_eq!(host_channel.reader.receive().await?, b"join proof");
        host_channel.writer.send(b"accepted").await?;
        assert_eq!(guest_channel.reader.receive().await?, b"accepted");
        Ok(())
    }

    #[tokio::test]
    async fn rejects_wrong_room_or_wrong_host_key() -> Result<()> {
        let host = Identity::generate()?;
        let guest = Identity::generate()?;
        let other = Identity::generate()?;
        for (room, pinned) in [([1; 16], other.public_key()), ([2; 16], host.public_key())] {
            let (host_io, guest_io) = duplex(256);
            let (host_read, host_write) = split(host_io);
            let (guest_read, guest_write) = split(guest_io);
            let result = tokio::try_join!(
                SecureChannel::respond(host_read, host_write, &host, [1; 16]),
                SecureChannel::initiate(guest_read, guest_write, &guest, room, pinned),
            );
            assert!(result.is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn rejects_replayed_or_modified_records() -> Result<()> {
        let host = Identity::generate()?;
        let guest = Identity::generate()?;
        for modify in [false, true] {
            let (host_io, guest_io) = duplex(256);
            let (host_read, host_write) = split(host_io);
            let (guest_read, guest_write) = split(guest_io);
            let (mut host_channel, mut guest_channel) = tokio::try_join!(
                SecureChannel::respond(host_read, host_write, &host, [3; 16]),
                SecureChannel::initiate(
                    guest_read,
                    guest_write,
                    &guest,
                    [3; 16],
                    host.public_key()
                ),
            )?;
            let mut ciphertext = [0; 20];
            let length = guest_channel
                .writer
                .state
                .lock()
                .unwrap()
                .write_message(b"test", &mut ciphertext)?;
            if modify {
                ciphertext[0] ^= 1;
            } else {
                write_frame(&mut guest_channel.writer.stream, &ciphertext[..length]).await?;
                assert_eq!(host_channel.reader.receive().await?, b"test");
            }
            write_frame(&mut guest_channel.writer.stream, &ciphertext[..length]).await?;
            assert!(host_channel.reader.receive().await.is_err());
        }
        Ok(())
    }
}

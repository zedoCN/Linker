use anyhow::{Result, anyhow, ensure};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::hkdf::{HKDF_SHA256, KeyType, Salt};
use subtle::ConstantTimeEq;

const SEQUENCE_SIZE: usize = 8;
const HEADER_SIZE: usize = 1 + 8;
const TAG_SIZE: usize = 16;
const DOMAIN: &[u8] = b"linker-udp/1";
const MAX_FRAME: usize = u16::MAX as usize;

pub(crate) const OVERHEAD: usize = SEQUENCE_SIZE + HEADER_SIZE + TAG_SIZE;

pub(crate) struct DatagramCrypto {
    send_key: LessSafeKey,
    recv_key: LessSafeKey,
    next_sequence: u64,
    replay: ReplayWindow,
}

impl DatagramCrypto {
    pub(crate) fn from_handshake(guest: [u8; 32], host: [u8; 32], host_side: bool) -> Result<Self> {
        let seed = Salt::new(HKDF_SHA256, &host).extract(&guest);
        let derive = |label: &[u8]| -> Result<[u8; 32]> {
            let mut key = [0; 32];
            seed.expand(&[DOMAIN, label], KeyLength)
                .map_err(|_| anyhow!("无法派生 UDP 会话密钥"))?
                .fill(&mut key)
                .map_err(|_| anyhow!("无法生成 UDP 会话密钥"))?;
            Ok(key)
        };
        let to_host = derive(b"/guest-to-host")?;
        let to_guest = derive(b"/host-to-guest")?;
        if host_side {
            Self::new(to_guest, to_host)
        } else {
            Self::new(to_host, to_guest)
        }
    }

    fn new(send: [u8; 32], recv: [u8; 32]) -> Result<Self> {
        ensure!(!bool::from(send.ct_eq(&recv)), "数据报的双向密钥必须独立");
        Ok(Self {
            send_key: make_key(&send)?,
            recv_key: make_key(&recv)?,
            next_sequence: 0,
            replay: ReplayWindow::default(),
        })
    }

    pub(crate) fn seal(&mut self, mapping: u8, flow: u64, payload: &[u8]) -> Result<Vec<u8>> {
        ensure!(payload.len() <= MAX_FRAME - OVERHEAD, "数据报超出长度限制");
        let sequence = self.next_sequence;
        self.next_sequence = sequence
            .checked_add(1)
            .ok_or_else(|| anyhow!("数据报发送序号已耗尽"))?;

        let mut frame = Vec::with_capacity(OVERHEAD + payload.len());
        frame.extend_from_slice(&sequence.to_be_bytes());
        frame.push(mapping);
        frame.extend_from_slice(&flow.to_be_bytes());
        frame.extend_from_slice(payload);
        let tag = self
            .send_key
            .seal_in_place_separate_tag(
                nonce(sequence),
                Aad::from(DOMAIN),
                &mut frame[SEQUENCE_SIZE..],
            )
            .map_err(|_| anyhow!("数据报加密失败"))?;
        frame.extend_from_slice(tag.as_ref());
        Ok(frame)
    }

    pub(crate) fn open(&mut self, frame: &[u8]) -> Result<(u8, u64, Vec<u8>)> {
        ensure!(
            (OVERHEAD..=MAX_FRAME).contains(&frame.len()),
            "数据报长度无效"
        );
        let (sequence, ciphertext) = frame.split_at(SEQUENCE_SIZE);
        let sequence = u64::from_be_bytes(sequence.try_into()?);
        ensure!(self.replay.accepts(sequence), "数据报重复或超出重放窗口");

        let mut decoded = ciphertext.to_vec();
        let plaintext = self
            .recv_key
            .open_in_place(nonce(sequence), Aad::from(DOMAIN), &mut decoded)
            .map_err(|_| anyhow!("数据报认证失败"))?;
        let mapping = plaintext[0];
        let flow = u64::from_be_bytes(plaintext[1..HEADER_SIZE].try_into()?);
        let length = plaintext.len();
        self.replay.record(sequence);

        decoded.copy_within(HEADER_SIZE..length, 0);
        decoded.truncate(length - HEADER_SIZE);
        Ok((mapping, flow, decoded))
    }
}

struct KeyLength;

impl KeyType for KeyLength {
    fn len(&self) -> usize {
        32
    }
}

fn make_key(key: &[u8; 32]) -> Result<LessSafeKey> {
    UnboundKey::new(&CHACHA20_POLY1305, key)
        .map(LessSafeKey::new)
        .map_err(|_| anyhow!("数据报密钥无效"))
}

fn nonce(sequence: u64) -> Nonce {
    let mut bytes = [0; NONCE_LEN];
    bytes[NONCE_LEN - SEQUENCE_SIZE..].copy_from_slice(&sequence.to_be_bytes());
    Nonce::assume_unique_for_key(bytes)
}

#[derive(Default)]
struct ReplayWindow {
    highest: u64,
    seen: u128,
}

impl ReplayWindow {
    fn accepts(&self, sequence: u64) -> bool {
        if sequence > self.highest {
            return true;
        }
        let age = self.highest - sequence;
        age < u64::from(u128::BITS) && self.seen & (1 << age) == 0
    }

    // Only authenticated sequence numbers may advance the window.
    fn record(&mut self, sequence: u64) {
        if sequence > self.highest {
            let advance = sequence - self.highest;
            self.seen = if advance < u64::from(u128::BITS) {
                self.seen << advance
            } else {
                0
            };
            self.highest = sequence;
        }
        self.seen |= 1 << (self.highest - sequence);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> Result<(DatagramCrypto, DatagramCrypto)> {
        Ok((
            DatagramCrypto::new([1; 32], [2; 32])?,
            DatagramCrypto::new([2; 32], [1; 32])?,
        ))
    }

    #[test]
    fn accepts_reordering_and_rejects_duplicates_and_old_packets() -> Result<()> {
        let (mut sender, mut receiver) = pair()?;
        let frames = (0u64..=128)
            .map(|sequence| sender.seal(7, sequence, &sequence.to_be_bytes()))
            .collect::<Result<Vec<_>>>()?;

        assert_eq!(
            receiver.open(&frames[128])?,
            (7, 128, 128u64.to_be_bytes().to_vec())
        );
        assert_eq!(
            receiver.open(&frames[1])?,
            (7, 1, 1u64.to_be_bytes().to_vec())
        );
        assert_eq!(
            receiver.open(&frames[127])?,
            (7, 127, 127u64.to_be_bytes().to_vec())
        );
        assert!(receiver.open(&frames[1]).is_err());
        assert!(receiver.open(&frames[0]).is_err());
        assert!(receiver.open(&frames[128]).is_err());
        Ok(())
    }

    #[test]
    fn forged_sequence_and_ciphertext_do_not_consume_window() -> Result<()> {
        let (mut sender, mut receiver) = pair()?;
        let first = sender.seal(0, 14, b"first datagram")?;
        let next = sender.seal(0, 14, b"second datagram")?;

        let mut forged_sequence = next.clone();
        forged_sequence[..SEQUENCE_SIZE].copy_from_slice(&u64::MAX.to_be_bytes());
        assert!(receiver.open(&forged_sequence).is_err());
        assert_eq!(receiver.open(&first)?, (0, 14, b"first datagram".to_vec()));

        for altered_byte in [SEQUENCE_SIZE, SEQUENCE_SIZE + HEADER_SIZE, next.len() - 1] {
            let mut modified = next.clone();
            modified[altered_byte] ^= 1;
            assert!(receiver.open(&modified).is_err());
        }
        assert_eq!(receiver.open(&next)?, (0, 14, b"second datagram".to_vec()));
        Ok(())
    }

    #[test]
    fn separates_sessions_and_directions_and_allows_empty_datagrams() -> Result<()> {
        let (mut guest, mut host) = pair()?;
        let frame = guest.seal(1, 23, &[])?;
        assert_eq!(frame.len(), OVERHEAD);
        assert!(guest.open(&frame).is_err());
        assert!(DatagramCrypto::new([3; 32], [4; 32])?.open(&frame).is_err());
        assert_eq!(host.open(&frame)?, (1, 23, Vec::new()));

        let reply = host.seal(1, 23, b"ok")?;
        assert_eq!(guest.open(&reply)?, (1, 23, b"ok".to_vec()));
        Ok(())
    }

    #[test]
    fn sequence_never_wraps() -> Result<()> {
        let (mut sender, mut receiver) = pair()?;
        sender.next_sequence = u64::MAX - 1;
        let frame = sender.seal(0, 0, b"last")?;
        assert_eq!(receiver.open(&frame)?, (0, 0, b"last".to_vec()));
        assert!(sender.seal(0, 0, b"exhausted").is_err());
        assert!(sender.seal(0, 0, b"still exhausted").is_err());
        Ok(())
    }
}

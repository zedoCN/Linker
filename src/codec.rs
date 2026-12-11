use std::time::Instant;

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::mapping::Compression;

// Postcard uses one byte for the variant and two for lengths from 128 to 8192.
pub(crate) const UDP_RAW_HEADER: usize = 3;

#[derive(Serialize, Deserialize)]
pub(crate) enum Payload {
    Raw(Vec<u8>),
    Lz4 { raw_len: u16, bytes: Vec<u8> },
}

impl Payload {
    pub(crate) fn encode(input: Vec<u8>, policy: Compression) -> (Self, u64) {
        if let Compression::Lz4 { min_bytes } = policy
            && input.len() >= usize::from(min_bytes)
        {
            let started = Instant::now();
            let bytes = lz4_flex::block::compress(&input);
            let elapsed = started.elapsed().as_nanos() as u64;
            // The coded variant adds the decoded length. Require a strict size reduction.
            if bytes.len() + length_size(bytes.len()) < input.len() {
                return (
                    Self::Lz4 {
                        raw_len: input.len() as u16,
                        bytes,
                    },
                    elapsed,
                );
            }
            return (Self::Raw(input), elapsed);
        }
        (Self::Raw(input), 0)
    }

    pub(crate) fn decode(self, policy: Compression, limit: usize) -> Result<(Vec<u8>, u64)> {
        match self {
            Self::Raw(bytes) => {
                ensure!(bytes.len() <= limit, "游戏负载长度超限");
                Ok((bytes, 0))
            }
            Self::Lz4 { raw_len, bytes } => {
                let Compression::Lz4 { min_bytes } = policy else {
                    anyhow::bail!("该映射未启用 LZ4");
                };
                let raw_len = usize::from(raw_len);
                ensure!(
                    (usize::from(min_bytes)..=limit).contains(&raw_len)
                        && bytes.len() + length_size(bytes.len()) < raw_len,
                    "LZ4 数据长度无效"
                );
                let started = Instant::now();
                let mut decoded = vec![0; raw_len];
                let size = lz4_flex::block::decompress_into(&bytes, &mut decoded)?;
                ensure!(size == raw_len, "LZ4 解压后的长度与声明不一致");
                Ok((decoded, started.elapsed().as_nanos() as u64))
            }
        }
    }

    pub(crate) fn encoded_len(&self) -> usize {
        match self {
            Self::Raw(bytes) => 1 + length_size(bytes.len()) + bytes.len(),
            Self::Lz4 { raw_len, bytes } => {
                1 + length_size(usize::from(*raw_len)) + length_size(bytes.len()) + bytes.len()
            }
        }
    }

    pub(crate) fn is_compressed(&self) -> bool {
        matches!(self, Self::Lz4 { .. })
    }
}

fn length_size(length: usize) -> usize {
    (usize::BITS - length.leading_zeros()).max(1).div_ceil(7) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    const LZ4: Compression = Compression::Lz4 { min_bytes: 64 };

    #[test]
    fn only_encodes_worthwhile_blocks() -> Result<()> {
        let mut state = 17u64;
        let random = (0..1024)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect::<Vec<_>>();
        for (input, policy, expect_compressed) in [
            (vec![], LZ4, false),
            (vec![7; 63], LZ4, false),
            (vec![7; 2048], Compression::Off, false),
            (random, LZ4, false),
            (vec![7; 8192], LZ4, true),
        ] {
            let (payload, _) = Payload::encode(input.clone(), policy);
            assert_eq!(payload.is_compressed(), expect_compressed);
            assert_eq!(payload.encoded_len(), postcard::to_stdvec(&payload)?.len());
            assert_eq!(payload.decode(policy, 8192)?.0, input);
        }
        Ok(())
    }

    #[test]
    fn bounds_decoding_and_requires_exact_length() {
        let (payload, _) = Payload::encode(vec![7; 512], LZ4);
        assert!(payload.decode(Compression::Off, 8192).is_err());
        let (payload, _) = Payload::encode(vec![7; 512], LZ4);
        assert!(payload.decode(LZ4, 511).is_err());
        let (Payload::Lz4 { raw_len, bytes }, _) = Payload::encode(vec![7; 512], LZ4) else {
            panic!("expected compressed data")
        };
        assert!(
            Payload::Lz4 {
                raw_len: raw_len + 1,
                bytes
            }
            .decode(LZ4, 8192)
            .is_err()
        );
    }
}

//! Outer framing.
//!
//! Outbound: `[u32 len(enc)][u32 1][ AES([u8 rnd][u8 rnd][u16 cmd][payload]) ]`
//! Inbound:  skip 8 bytes, decrypt, then `[u8][u8][u16 cmd][u8 status][payload]`.

use crate::crypto::Cipher;
use crate::{Error, Result};

#[derive(Clone, PartialEq, Eq)]
pub struct Frame {
    pub cmd: u16,
    /// 0 = success; anything else is a server-side error code for that command.
    pub status: u8,
    pub payload: Vec<u8>,
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Frame {{ cmd: {}, status: {}, payload: {} bytes }}", self.cmd, self.status, self.payload.len())
    }
}

pub const OUTER_HEADER: usize = 8;

pub fn encode(cipher: &Cipher, cmd: u16, payload: &[u8]) -> Vec<u8> {
    let mut inner = Vec::with_capacity(4 + payload.len());
    inner.push(rand::random());
    inner.push(rand::random());
    inner.extend_from_slice(&cmd.to_le_bytes());
    inner.extend_from_slice(payload);
    let enc = cipher.encrypt(&inner);
    let mut out = Vec::with_capacity(OUTER_HEADER + enc.len());
    out.extend_from_slice(&(enc.len() as u32).to_le_bytes());
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&enc);
    out
}

pub fn decode(cipher: &Cipher, data: &[u8]) -> Result<Frame> {
    if data.len() <= OUTER_HEADER {
        return Err(Error::ShortFrame(data.len()));
    }
    let plain = cipher.decrypt(&data[OUTER_HEADER..])?;
    if plain.len() < 5 {
        return Err(Error::ShortFrame(plain.len()));
    }
    Ok(Frame { cmd: u16::from_le_bytes([plain[2], plain[3]]), status: plain[4], payload: plain[5..].to_vec() })
}

/// Test/mock helper: encode an inbound (server → client) frame.
pub fn encode_inbound(cipher: &Cipher, cmd: u16, status: u8, payload: &[u8]) -> Vec<u8> {
    let mut inner = vec![0u8, 0u8];
    inner.extend_from_slice(&cmd.to_le_bytes());
    inner.push(status);
    inner.extend_from_slice(payload);
    let enc = cipher.encrypt(&inner);
    let mut out = (enc.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&enc);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outbound_layout() {
        let c = Cipher::bootstrap();
        let wire = encode(&c, 28, b"hello");
        let n = u32::from_le_bytes(wire[0..4].try_into().unwrap()) as usize;
        assert_eq!(n, wire.len() - 8);
        assert_eq!(u32::from_le_bytes(wire[4..8].try_into().unwrap()), 1);
        let plain = c.decrypt(&wire[8..]).unwrap();
        assert_eq!(u16::from_le_bytes([plain[2], plain[3]]), 28);
        assert_eq!(&plain[4..], b"hello");
    }

    #[test]
    fn inbound_round_trip() {
        let c = Cipher::bootstrap();
        let f = decode(&c, &encode_inbound(&c, 3, 0, &[1, 2, 3])).unwrap();
        assert_eq!((f.cmd, f.status, f.payload), (3, 0, vec![1, 2, 3]));
    }
}

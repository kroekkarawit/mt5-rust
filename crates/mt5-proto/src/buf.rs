//! Little-endian readers/writers with fixed-width UTF-16 strings (`wchar[n]` = n bytes).

use crate::{Error, Result};

pub struct Reader<'a> {
    pub data: &'a [u8],
}

macro_rules! rd {
    ($name:ident, $t:ty, $n:expr) => {
        pub fn $name(&self, at: usize) -> Result<$t> {
            Ok(<$t>::from_le_bytes(self.slice(at, $n)?.try_into().unwrap()))
        }
    };
}

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data }
    }
    pub fn len(&self) -> usize {
        self.data.len()
    }
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
    pub fn has(&self, at: usize, n: usize) -> bool {
        at + n <= self.data.len()
    }
    pub fn slice(&self, at: usize, n: usize) -> Result<&'a [u8]> {
        self.data.get(at..at + n).ok_or(Error::ShortRecord { at, need: n, have: self.data.len() })
    }
    rd!(u8, u8, 1);
    rd!(u16, u16, 2);
    rd!(u32, u32, 4);
    rd!(i32, i32, 4);
    rd!(u64, u64, 8);
    rd!(i64, i64, 8);
    rd!(f64, f64, 8);

    /// UTF-16LE string occupying `bytes` bytes, cut at the first NUL.
    pub fn wstr(&self, at: usize, bytes: usize) -> Result<String> {
        let s = self.slice(at, bytes)?;
        let units: Vec<u16> = s.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).take_while(|&u| u != 0).collect();
        Ok(String::from_utf16_lossy(&units))
    }
}

#[derive(Default)]
pub struct Writer {
    pub buf: Vec<u8>,
}

impl Writer {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn i64(&mut self, v: i64) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn f64(&mut self, v: f64) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }
    /// UTF-16LE, truncated or zero-padded to exactly `bytes` bytes.
    pub fn wstr(&mut self, s: &str, bytes: usize) -> &mut Self {
        let mut b: Vec<u8> = s.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        b.resize(bytes, 0);
        self.buf.extend_from_slice(&b);
        self
    }
    /// Raw bytes, truncated or zero-padded to exactly `bytes` bytes.
    pub fn raw(&mut self, data: &[u8], bytes: usize) -> &mut Self {
        let mut b = data.to_vec();
        b.resize(bytes, 0);
        self.buf.extend_from_slice(&b);
        self
    }
    pub fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wstr_round_trip() {
        let mut w = Writer::new();
        w.wstr("XAUUSDm", 64).u32(7);
        let b = w.finish();
        assert_eq!(b.len(), 68);
        let r = Reader::new(&b);
        assert_eq!(r.wstr(0, 64).unwrap(), "XAUUSDm");
        assert_eq!(r.u32(64).unwrap(), 7);
        assert!(r.u32(66).is_err());
    }
}

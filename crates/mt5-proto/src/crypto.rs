//! AES-256-CBC, zero IV, PKCS#7, as used by the web terminal (WebCrypto `AES-CBC`, `iv = new Uint8Array(16)`).

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, BlockEncryptMut, KeyIvInit};

use crate::{Error, Result};

type Enc = cbc::Encryptor<aes::Aes256>;
type Dec = cbc::Decryptor<aes::Aes256>;

/// Key used for the hello exchange, before the server hands out the session key.
pub const BOOTSTRAP_KEY: [u8; 32] = [
    0x02, 0xde, 0x02, 0xa1, 0xa6, 0x5c, 0xc7, 0x94, 0x68, 0x4f, 0xcb, 0xea, 0x1e, 0xcb, 0x0f, 0xd7,
    0x4a, 0xe6, 0x57, 0xe4, 0x36, 0x62, 0xc1, 0x1e, 0xee, 0x88, 0x5d, 0x2f, 0xd6, 0x4f, 0x49, 0x64,
];

#[derive(Clone)]
pub struct Cipher {
    key: [u8; 32],
}

impl std::fmt::Debug for Cipher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cipher(..)") // never print key material
    }
}

impl Cipher {
    pub fn new(key: [u8; 32]) -> Self {
        Self { key }
    }

    pub fn bootstrap() -> Self {
        Self::new(BOOTSTRAP_KEY)
    }

    pub fn encrypt(&self, plain: &[u8]) -> Vec<u8> {
        Enc::new(&self.key.into(), &[0u8; 16].into()).encrypt_padded_vec_mut::<Pkcs7>(plain)
    }

    /// Decrypts and strips PKCS#7 padding. A malformed pad is left in place rather than rejected,
    /// matching the reference clients (some server frames carry trailing bytes).
    pub fn decrypt(&self, data: &[u8]) -> Result<Vec<u8>> {
        if data.is_empty() || data.len() % 16 != 0 {
            return Err(Error::BadCipherLength(data.len()));
        }
        let mut buf = data.to_vec();
        let dec = Dec::new(&self.key.into(), &[0u8; 16].into());
        use aes::cipher::block_padding::NoPadding;
        let plain = dec
            .decrypt_padded_mut::<NoPadding>(&mut buf)
            .map_err(|e| Error::Invalid(e.to_string()))?
            .to_vec();
        let pad = *plain.last().unwrap() as usize;
        if (1..=16).contains(&pad) && plain[plain.len() - pad..].iter().all(|&b| b as usize == pad) {
            Ok(plain[..plain.len() - pad].to_vec())
        } else {
            Ok(plain)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_all_lengths() {
        let c = Cipher::bootstrap();
        for n in 0..70 {
            let p: Vec<u8> = (0..n as u8).collect();
            let e = c.encrypt(&p);
            assert_eq!(e.len() % 16, 0);
            assert_eq!(c.decrypt(&e).unwrap(), p);
        }
    }

    #[test]
    fn rejects_bad_length() {
        assert!(Cipher::bootstrap().decrypt(&[0u8; 15]).is_err());
        assert!(Cipher::bootstrap().decrypt(&[]).is_err());
    }
}

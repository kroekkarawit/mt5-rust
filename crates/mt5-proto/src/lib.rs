//! Codec for the MetaTrader 5 Web Terminal protocol (`wss://<host>/terminal`).
//!
//! Everything here is pure: bytes in, typed values out. The async session lives in `mt5-client`.
//! The protocol is undocumented by MetaQuotes; layouts were cross-checked against the open-source
//! clients listed in the repository README and against live servers.

pub mod buf;
pub mod cmd;
pub mod crypto;
pub mod error;
pub mod frame;
pub mod records;
pub mod request;
pub mod timeframe;

pub use error::{Error, Result};
pub use frame::Frame;

/// Volumes travel as `lots × 1e8`.
pub const VOLUME_SCALE: f64 = 1e8;

pub fn lots_to_raw(lots: f64) -> u64 {
    (lots * VOLUME_SCALE).round().max(0.0) as u64
}

pub fn raw_to_lots(raw: u64) -> f64 {
    raw as f64 / VOLUME_SCALE
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn volume_round_trip() {
        assert_eq!(lots_to_raw(0.01), 1_000_000);
        assert_eq!(lots_to_raw(1.23), 123_000_000);
        assert!((raw_to_lots(1_000_000) - 0.01).abs() < 1e-12);
    }
}

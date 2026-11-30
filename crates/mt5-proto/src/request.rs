//! Request payload builders.

use crate::buf::Writer;
use crate::lots_to_raw;
use crate::timeframe::Timeframe;

pub const HELLO_PAYLOAD: [u8; 64] = [0; 64];
/// Session key position inside the hello reply payload.
pub const HELLO_KEY_RANGE: std::ops::Range<usize> = 66..98;
pub const LOGIN_TOKEN_SIZE: usize = 160;

/// Password login (token empty, um 0) or token login (password empty).
pub fn login(login: u64, password: &str, token: &[u8], um: u64, device_id: &[u8; 16], host: &str) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(0)
        .wstr(password, 64)
        .wstr("", 128)
        .raw(device_id, 16)
        .wstr("", 64)
        .wstr("", 64)
        .u64(0)
        .wstr("", 128)
        .u32(host.encode_utf16().count() as u32)
        .wstr(host, 256)
        .u64(login)
        .raw(token, LOGIN_TOKEN_SIZE)
        .u64(um)
        .u64(0);
    w.finish()
}

pub fn candles(symbol: &str, tf: Timeframe, from: u32, to: u32) -> Vec<u8> {
    let mut w = Writer::new();
    w.wstr(symbol, 64).u16(tf.0).u32(from).u32(to);
    w.finish()
}

/// Used by SUBSCRIBE (7) and RESOLVE (18).
pub fn symbol_ids(ids: &[u32]) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(ids.len() as u32);
    for &id in ids {
        w.u32(id);
    }
    w.finish()
}

pub fn history(from: u32, to: u32) -> Vec<u8> {
    let mut w = Writer::new();
    w.u32(from).u32(to);
    w.finish()
}

/// `action` field of a trade request.
pub mod action {
    pub const INSTANT: u32 = 1;
    pub const MARKET: u32 = 3;
    pub const EXCHANGE: u32 = 4;
    pub const PENDING: u32 = 5;
    pub const SLTP: u32 = 6;
    pub const MODIFY: u32 = 7;
    pub const REMOVE: u32 = 8;
}

pub mod order_type {
    pub const BUY: u32 = 0;
    pub const SELL: u32 = 1;
    pub const BUY_LIMIT: u32 = 2;
    pub const SELL_LIMIT: u32 = 3;
    pub const BUY_STOP: u32 = 4;
    pub const SELL_STOP: u32 = 5;
    pub const BUY_STOP_LIMIT: u32 = 6;
    pub const SELL_STOP_LIMIT: u32 = 7;
    pub const CLOSE_BY: u32 = 8;

    pub fn name(t: u32) -> &'static str {
        ["BUY", "SELL", "BUY_LIMIT", "SELL_LIMIT", "BUY_STOP", "SELL_STOP", "BUY_STOP_LIMIT", "SELL_STOP_LIMIT", "CLOSE_BY"]
            .get(t as usize)
            .copied()
            .unwrap_or("UNKNOWN")
    }
}

pub mod filling {
    pub const FOK: u32 = 0;
    pub const IOC: u32 = 1;
    pub const RETURN: u32 = 2;
}

/// A trade request (cmd 12). Field order follows the official web terminal's builder.
#[derive(Debug, Clone, Default)]
pub struct TradeRequest {
    pub action: u32,
    pub symbol: String,
    pub lots: f64,
    pub digits: u32,
    /// Pending order ticket (modify/remove).
    pub order: i64,
    pub order_type: u32,
    pub filling: u32,
    pub type_time: u32,
    pub flags: u32,
    pub price: f64,
    pub price_trigger: f64,
    pub sl: f64,
    pub tp: f64,
    pub deviation: u32,
    pub comment: String,
    /// Position ticket (close / SL-TP modify).
    pub position: u64,
    pub position_by: u64,
    pub expiration: u32,
}

/// Flags value the web terminal sends with every request.
pub const FLAGS_DEFAULT: u32 = 2;

impl TradeRequest {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::new();
        w.u32(0)
            .u32(self.action)
            .wstr(&self.symbol, 64)
            .u64(lots_to_raw(self.lots))
            .u32(self.digits)
            .i64(self.order)
            .u32(self.order_type)
            .u32(self.filling)
            .u32(self.type_time)
            .u32(self.flags)
            .u32(0)
            .f64(self.price)
            .f64(self.price_trigger)
            .f64(self.sl)
            .f64(self.tp)
            .u32(self.deviation)
            .f64(0.0)
            .f64(0.0)
            .wstr(&self.comment, 64)
            .u64(self.position)
            .u64(self.position_by)
            .u32(self.expiration);
        w.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buf::Reader;

    #[test]
    fn login_layout() {
        let p = login(12345678, "pw", &[], 0, &[7u8; 16], "mt5trial8.exwebterm.com");
        // 4 + 64 + 128 + 16 + 64 + 64 + 8 + 128 + 4 + 256 + 8 + 160 + 8 + 8
        assert_eq!(p.len(), 920);
        let r = Reader::new(&p);
        assert_eq!(r.wstr(4, 64).unwrap(), "pw");
        assert_eq!(r.slice(196, 16).unwrap(), &[7u8; 16]);
        assert_eq!(r.u32(476).unwrap(), 23);
        assert_eq!(r.wstr(480, 256).unwrap(), "mt5trial8.exwebterm.com");
        assert_eq!(r.u64(736).unwrap(), 12345678);
    }

    #[test]
    fn trade_layout() {
        let t = TradeRequest { action: action::MARKET, symbol: "XAUUSDm".into(), lots: 0.01, digits: 3, sl: 1.5, comment: "x".into(), position: 9, ..Default::default() };
        let p = t.encode();
        let r = Reader::new(&p);
        assert_eq!(r.u32(4).unwrap(), 3);
        assert_eq!(r.wstr(8, 64).unwrap(), "XAUUSDm");
        assert_eq!(r.u64(72).unwrap(), 1_000_000);
        assert_eq!(r.u32(80).unwrap(), 3);
        // 84 order, 92 type, 96 filling, 100 type_time, 104 flags, 108 zero, 112 price, 120 trigger, 128 sl
        assert_eq!(r.f64(128).unwrap(), 1.5);
        assert_eq!(p.len(), 4 + 4 + 64 + 8 + 4 + 8 + 4 * 5 + 8 * 4 + 4 + 16 + 64 + 8 + 8 + 4);
    }
}

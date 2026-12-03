//! Record decoders. Offsets are relative to the frame payload (after the status byte).

use serde::Serialize;

use crate::buf::Reader;
use crate::{raw_to_lots, Error, Result};

/// Server placeholder for "no SL/TP".
fn price_or_zero(v: f64) -> f64 {
    if v >= 1e10 || !v.is_finite() {
        0.0
    } else {
        v
    }
}

// ---------------------------------------------------------------- hello / login

#[derive(Debug, Clone)]
pub struct Hello {
    pub server_id: u16,
    pub session_key: [u8; 32],
}

pub fn hello(p: &[u8]) -> Result<Hello> {
    let r = Reader::new(p);
    let key = r.slice(66, 32)?;
    Ok(Hello { server_id: r.u16(0)?, session_key: key.try_into().unwrap() })
}

#[derive(Clone)]
pub struct LoginReply {
    pub token: Vec<u8>,
    pub um: u64,
}

impl std::fmt::Debug for LoginReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LoginReply(..)")
    }
}

pub fn login_reply(p: &[u8]) -> LoginReply {
    let r = Reader::new(p);
    LoginReply { token: p.get(..160).map(<[u8]>::to_vec).unwrap_or_default(), um: r.u64(160).unwrap_or(0) }
}

// ---------------------------------------------------------------- account

#[derive(Debug, Clone, Serialize)]
pub struct Account {
    /// Account number (filled in by the client: the record itself does not carry it)
    pub login: u64,
    pub balance: f64,
    pub credit: f64,
    pub currency: String,
    /// MQL5 ACCOUNT_TRADE_MODE: 0 demo, 1 contest, 2 real
    pub trade_mode: u32,
    pub is_demo: bool,
    pub leverage: u32,
    pub group: String,
    pub server: String,
    pub company: String,
    pub stopout_level: f64,
}

pub fn account(p: &[u8]) -> Result<Account> {
    let r = Reader::new(p);
    if p.len() < 97 {
        return Err(Error::ShortRecord { at: 0, need: 97, have: p.len() });
    }
    let trade_mode = r.u32(89)?;
    let group = r.wstr(97, 256).unwrap_or_default();
    let server = r.wstr(355, 128).unwrap_or_default();
    // Demo only when the server says demo AND neither name says "real"/"live" (fail safe).
    let looks_real = |s: &str| {
        let s = s.to_ascii_lowercase();
        s.contains("real") || s.contains("live")
    };
    let is_demo = trade_mode == 0 && !looks_real(&group) && !looks_real(&server);
    Ok(Account {
        login: 0,
        balance: cents(r.f64(9)?),
        credit: cents(r.f64(17)?),
        currency: r.wstr(25, 64)?,
        trade_mode,
        is_demo,
        leverage: r.u32(93)?,
        group,
        server,
        company: r.wstr(483, 128).unwrap_or_default(),
        stopout_level: r.f64(752).unwrap_or(0.0),
    })
}

// ---------------------------------------------------------------- symbols

#[derive(Debug, Clone, Serialize)]
pub struct Symbol {
    pub name: String,
    pub description: String,
    pub digits: u32,
    /// Server-side symbol id, used for subscribe/resolve and in tick records.
    pub id: u32,
    pub path: String,
}

pub fn symbols(p: &[u8]) -> Result<Vec<Symbol>> {
    use std::io::Read;
    let z = p.get(4..).ok_or(Error::ShortFrame(p.len()))?;
    let mut data = Vec::new();
    flate2::read::ZlibDecoder::new(z).take(256 << 20).read_to_end(&mut data).map_err(|e| Error::Zlib(e.to_string()))?;
    let r = Reader::new(&data);
    let n = r.u32(0)? as usize;
    if n == 0 {
        return Ok(vec![]);
    }
    let size = (data.len() - 4) / n;
    if size < 456 {
        return Err(Error::Invalid(format!("symbol record size {size} too small")));
    }
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let o = 4 + i * size;
        let name = r.wstr(o, 64)?;
        if name.is_empty() {
            continue;
        }
        out.push(Symbol { name, description: r.wstr(o + 64, 128)?, digits: r.u32(o + 192)?, id: r.u32(o + 196)?, path: r.wstr(o + 200, 256)? });
    }
    Ok(out)
}

/// Trading specification from RESOLVE (cmd 18): 4-byte header then 3068 bytes per symbol.
#[derive(Debug, Clone, Serialize)]
pub struct SymbolSpec {
    pub contract_size: f64,
    pub trade_mode: u32,
    pub volume_min: f64,
    pub volume_max: f64,
    pub volume_step: f64,
    /// smallest price unit (10^-digits)
    pub point: f64,
    /// smallest price change (the point when the server leaves it unset)
    pub tick_size: f64,
    pub currency_base: String,
    /// currency profit is counted in before conversion to the account currency
    pub currency_profit: String,
    pub currency_margin: String,
}

pub const RESOLVE_RECORD: usize = 3068;

pub fn resolve(p: &[u8]) -> Result<Vec<SymbolSpec>> {
    let r = Reader::new(p);
    let mut out = vec![];
    let mut o = 4;
    while r.has(o, RESOLVE_RECORD) {
        out.push(SymbolSpec {
            contract_size: r.f64(o + 1456)?,
            trade_mode: r.u32(o + 1800)?,
            volume_min: raw_to_lots(r.u64(o + 1872)?),
            volume_max: raw_to_lots(r.u64(o + 1880)?),
            volume_step: raw_to_lots(r.u64(o + 1888)?),
            point: r.f64(o + 1396).unwrap_or(0.0),
            tick_size: Some(r.f64(o + 1448).unwrap_or(0.0)).filter(|t| *t > 0.0 && t.is_finite()).unwrap_or_else(|| r.f64(o + 1396).unwrap_or(0.0)),
            currency_base: r.wstr(o + 1276, 32).unwrap_or_default(),
            currency_profit: r.wstr(o + 1308, 32).unwrap_or_default(),
            currency_margin: r.wstr(o + 1340, 32).unwrap_or_default(),
        });
        o += RESOLVE_RECORD;
    }
    Ok(out)
}

// ---------------------------------------------------------------- market data

pub const TICK_RECORD: usize = 50;

/// Raw tick: prices still scaled by 10^digits (see [`RawTick::scaled`]).
#[derive(Debug, Clone, Copy)]
pub struct RawTick {
    pub symbol_id: u32,
    pub bid: f64,
    pub ask: f64,
    pub last: f64,
    pub time_ms: i64,
    pub flags: u32,
}

impl RawTick {
    pub fn scaled(&self, digits: u32) -> (f64, f64) {
        let k = 10f64.powi(digits as i32);
        (self.bid / k, self.ask / k)
    }
}

pub fn ticks(p: &[u8]) -> Vec<RawTick> {
    let r = Reader::new(p);
    (0..p.len() / TICK_RECORD)
        .filter_map(|i| {
            let o = i * TICK_RECORD;
            Some(RawTick {
                symbol_id: r.u32(o).ok()?,
                bid: r.f64(o + 12).ok()?,
                ask: r.f64(o + 20).ok()?,
                last: r.f64(o + 28).ok()?,
                // u32 unix seconds @4 (verified live, Exness build 6230). The u32 @8 is constant across
                // ticks, so it is not a millisecond part; sub-second precision is not available.
                time_ms: r.u32(o + 4).ok()? as i64 * 1000,
                flags: r.u32(o + 44).ok()?,
            })
        })
        .collect()
}

pub const CANDLE_RECORD: usize = 48;

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Candle {
    pub time: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub tick_volume: i64,
    pub spread: i32,
}

pub fn candles(p: &[u8]) -> Vec<Candle> {
    let r = Reader::new(p);
    (0..p.len() / CANDLE_RECORD)
        .filter_map(|i| {
            let o = i * CANDLE_RECORD;
            Some(Candle {
                time: r.i32(o).ok()? as i64,
                open: r.f64(o + 4).ok()?,
                high: r.f64(o + 12).ok()?,
                low: r.f64(o + 20).ok()?,
                close: r.f64(o + 28).ok()?,
                tick_volume: r.i64(o + 36).ok()?,
                spread: r.i32(o + 44).ok()?,
            })
        })
        .collect()
}

// ---------------------------------------------------------------- trading records

pub const POSITION_RECORD: usize = 344;
pub const ORDER_RECORD: usize = 356;
pub const DEAL_RECORD: usize = 356;

#[derive(Debug, Clone, Serialize)]
pub struct Position {
    pub ticket: i64,
    pub symbol: String,
    /// "BUY" or "SELL"
    pub side: &'static str,
    pub volume: f64,
    pub price_open: f64,
    pub price_current: f64,
    pub sl: f64,
    pub tp: f64,
    pub profit: f64,
    pub time_open: u32,
    pub time_update: u32,
    pub comment: String,
    pub contract_size: f64,
    pub digits: u32,
}

pub fn position_at(r: &Reader, o: usize) -> Result<Position> {
    Ok(Position {
        ticket: r.i64(o)?,
        time_open: r.u32(o + 16)?,
        time_update: r.u32(o + 20)?,
        symbol: r.wstr(o + 24, 64)?,
        side: if r.u32(o + 88)? == 0 { "BUY" } else { "SELL" },
        price_open: r.f64(o + 92)?,
        price_current: r.f64(o + 100)?,
        sl: price_or_zero(r.f64(o + 108)?),
        tp: price_or_zero(r.f64(o + 116)?),
        volume: raw_to_lots(r.u64(o + 124)?),
        profit: r.f64(o + 132)?,
        comment: r.wstr(o + 188, 64)?,
        contract_size: r.f64(o + 252)?,
        digits: r.u32(o + 260)?,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct Order {
    pub ticket: i64,
    pub symbol: String,
    pub order_type: &'static str,
    pub type_id: u32,
    pub state: u32,
    pub volume_initial: f64,
    pub volume_current: f64,
    pub price: f64,
    pub price_current: f64,
    pub sl: f64,
    pub tp: f64,
    pub time_setup: u32,
    pub time_done: u32,
    pub position_id: i64,
    pub comment: String,
    pub digits: u32,
}

pub fn order_at(r: &Reader, o: usize) -> Result<Order> {
    let t = r.u32(o + 148)?;
    Ok(Order {
        ticket: r.i64(o)?,
        symbol: r.wstr(o + 72, 64)?,
        time_setup: r.u32(o + 136)?,
        time_done: r.u32(o + 144)?,
        type_id: t,
        order_type: crate::request::order_type::name(t),
        price: r.f64(o + 164)?,
        price_current: r.f64(o + 180)?,
        sl: price_or_zero(r.f64(o + 188)?),
        tp: price_or_zero(r.f64(o + 196)?),
        volume_initial: raw_to_lots(r.u64(o + 204)?),
        volume_current: raw_to_lots(r.u64(o + 212)?),
        state: r.u32(o + 220)?,
        position_id: r.i64(o + 232)?,
        comment: r.wstr(o + 240, 64)?,
        digits: r.u32(o + 312)?,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct Deal {
    pub ticket: i64,
    pub order: i64,
    pub time: u32,
    pub symbol: String,
    pub side: &'static str,
    /// "IN" / "OUT" / other entry codes as numbers
    pub entry: u32,
    pub price: f64,
    pub volume: f64,
    pub profit: f64,
    pub position_id: i64,
    pub comment: String,
}

pub fn deal_at(r: &Reader, o: usize) -> Result<Deal> {
    Ok(Deal {
        ticket: r.i64(o)?,
        order: r.i64(o + 72)?,
        time: r.u32(o + 80)?,
        symbol: r.wstr(o + 88, 64)?,
        side: deal_type(r.u32(o + 152)?),
        entry: r.u32(o + 156)?,
        price: r.f64(o + 160)?,
        volume: raw_to_lots(r.u64(o + 192)?),
        profit: r.f64(o + 200)?,
        position_id: r.i64(o + 248)?,
        comment: r.wstr(o + 256, 64)?,
    })
}

/// MQL5 ENUM_DEAL_TYPE
fn deal_type(t: u32) -> &'static str {
    match t {
        0 => "BUY",
        1 => "SELL",
        2 => "BALANCE",
        3 => "CREDIT",
        4 => "CHARGE",
        5 => "CORRECTION",
        6 => "BONUS",
        7 => "COMMISSION",
        8 => "COMMISSION_DAILY",
        9 => "COMMISSION_MONTHLY",
        10 => "COMMISSION_AGENT_DAILY",
        11 => "COMMISSION_AGENT_MONTHLY",
        12 => "INTEREST",
        13 => "BUY_CANCELED",
        14 => "SELL_CANCELED",
        15 => "DIVIDEND",
        16 => "DIVIDEND_FRANKED",
        17 => "TAX",
        _ => "OTHER",
    }
}

fn list<T>(r: &Reader, at: usize, size: usize, f: impl Fn(&Reader, usize) -> Result<T>) -> Result<(Vec<T>, usize)> {
    let n = r.u32(at)? as usize;
    let mut o = at + 4;
    // the count comes off the wire: reserve only what the payload could hold (a bad count then
    // fails on the first short record instead of aborting on a huge allocation)
    let mut out = Vec::with_capacity(n.min(r.len().saturating_sub(o) / size.max(1) + 1));
    for _ in 0..n {
        out.push(f(r, o)?);
        o += size;
    }
    Ok((out, o))
}

/// INIT_TRADING (cmd 4): positions then pending orders, as of login.
pub fn init_trading(p: &[u8]) -> Result<(Vec<Position>, Vec<Order>)> {
    let r = Reader::new(p);
    let (pos, o) = list(&r, 0, POSITION_RECORD, position_at)?;
    let orders = if r.has(o, 4) { list(&r, o, ORDER_RECORD, order_at)?.0 } else { vec![] };
    Ok((pos, orders))
}

/// HISTORY (cmd 5): deals then orders.
pub fn history(p: &[u8]) -> Result<(Vec<Deal>, Vec<Order>)> {
    let r = Reader::new(p);
    let (deals, o) = list(&r, 0, DEAL_RECORD, deal_at)?;
    let orders = if r.has(o, 4) { list(&r, o, ORDER_RECORD, order_at)?.0 } else { vec![] };
    Ok((deals, orders))
}

// ---------------------------------------------------------------- pushes

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Transaction {
    /// An active order changed.
    Order { flag: u32, order: Order },
    /// An order moved to history.
    OrderHistory { flag: u32, order: Order },
    /// A deal (flag 0) or a position modification (flag 1, deal zeroed). Volume 0 = position closed.
    Deal { flag: u32, deal: Option<Deal>, position: Position, balance: f64 },
}

pub fn transactions(p: &[u8]) -> Result<Vec<Transaction>> {
    let r = Reader::new(p);
    let mut o = 0;
    let mut out = vec![];
    while r.has(o, 12) {
        let kind = r.u32(o)?;
        let flag = r.u32(o + 8)?;
        o += 12;
        match kind {
            0 | 1 => {
                let order = order_at(&r, o)?;
                o += ORDER_RECORD;
                out.push(if kind == 0 { Transaction::Order { flag, order } } else { Transaction::OrderHistory { flag, order } });
            }
            2 => {
                let deal = deal_at(&r, o)?;
                let position = position_at(&r, o + DEAL_RECORD)?;
                let balance = r.f64(o + DEAL_RECORD + POSITION_RECORD).unwrap_or(0.0);
                o += DEAL_RECORD + POSITION_RECORD + 48;
                out.push(Transaction::Deal { flag, deal: (deal.ticket != 0).then_some(deal), position, balance });
            }
            k => return Err(Error::Invalid(format!("unknown transaction kind {k} at {}", o - 12))),
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize)]
pub struct TradeResult {
    pub retcode: u32,
    pub deal: i64,
    pub order: i64,
    pub volume: f64,
    pub price: f64,
    pub bid: f64,
    pub ask: f64,
    pub comment: String,
}

/// TRADE_RESULT push (cmd 19).
pub fn trade_result(p: &[u8]) -> Result<TradeResult> {
    let r = Reader::new(p);
    let b = 252;
    Ok(TradeResult {
        retcode: r.u32(b)?,
        deal: r.i64(b + 4)?,
        order: r.i64(b + 12)?,
        volume: raw_to_lots(r.i64(b + 20)?.max(0) as u64),
        price: r.f64(b + 28)?,
        bid: r.f64(b + 40)?,
        ask: r.f64(b + 48)?,
        comment: r.wstr(b + 64, 64).unwrap_or_default(),
    })
}

/// Intermediate retcodes (request placed / accepted / in process) that precede the final one.
pub fn is_progress(retcode: u32) -> bool {
    matches!(retcode, 10001..=10003)
}

pub fn retcode_name(code: u32) -> &'static str {
    match code {
        0 => "QUEUED",
        10004 => "REQUOTE",
        10006 => "REJECT",
        10007 => "CANCEL",
        10008 => "PLACED",
        10009 => "DONE",
        10010 => "DONE_PARTIAL",
        10011 => "ERROR",
        10012 => "TIMEOUT",
        10013 => "INVALID",
        10014 => "INVALID_VOLUME",
        10015 => "INVALID_PRICE",
        10016 => "INVALID_STOPS",
        10017 => "TRADE_DISABLED",
        10018 => "MARKET_CLOSED",
        10019 => "NO_MONEY",
        10020 => "PRICE_CHANGED",
        10021 => "PRICE_OFF",
        10022 => "INVALID_EXPIRATION",
        10023 => "ORDER_CHANGED",
        10024 => "TOO_MANY_REQUESTS",
        10025 => "NO_CHANGES",
        10026 => "SERVER_DISABLES_AT",
        10027 => "CLIENT_DISABLES_AT",
        10028 => "LOCKED",
        10029 => "FROZEN",
        10030 => "INVALID_FILL",
        10031 => "CONNECTION",
        10032 => "ONLY_REAL",
        10033 => "LIMIT_ORDERS",
        10034 => "LIMIT_VOLUME",
        10035 => "INVALID_ORDER",
        10036 => "POSITION_CLOSED",
        10038 => "INVALID_CLOSE_VOLUME",
        10039 => "CLOSE_ORDER_EXIST",
        10040 => "LIMIT_POSITIONS",
        10041 => "REJECT_CANCEL",
        10042 => "LONG_ONLY",
        10043 => "SHORT_ONLY",
        10044 => "CLOSE_ONLY",
        10045 => "FIFO_CLOSE",
        _ => "UNKNOWN",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buf::Writer;

    fn acct(mode: u32, group: &str, server: &str) -> Account {
        let mut w = Writer::new();
        w.raw(&[], 9).f64(100.0).f64(0.0).wstr("USD", 64).u32(mode).u32(500).wstr(group, 256).u16(1).wstr(server, 128);
        account(&w.finish()).unwrap()
    }

    #[test]
    fn demo_detection_is_fail_safe() {
        assert!(acct(0, "demo\\std", "Broker-Demo").is_demo);
        assert!(!acct(2, "Standard Real", "Exness-MT5Real8").is_demo); // live account seen on Exness
        assert!(!acct(0, "Standard Real", "Exness-MT5Real8").is_demo); // names win over mode
        assert!(!acct(1, "contest", "X-Demo").is_demo);
        assert!(!acct(0, "std", "XMGlobal-Live 3").is_demo);
    }

    #[test]
    fn candle_decode() {
        let mut w = Writer::new();
        w.u32(1_700_000_000).f64(1.0).f64(2.0).f64(0.5).f64(1.5).i64(42).u32(7);
        let c = candles(&w.finish());
        assert_eq!(c.len(), 1);
        assert_eq!((c[0].time, c[0].high, c[0].tick_volume, c[0].spread), (1_700_000_000, 2.0, 42, 7));
    }

    #[test]
    fn symbols_zlib() {
        use std::io::Write;
        let mut rec = Writer::new();
        rec.u32(1).wstr("XAUUSDm", 64).wstr("Gold", 128).u32(3).u32(77).wstr("Metals\\XAUUSDm", 256);
        let mut raw = rec.finish();
        raw.resize(4 + 460, 0);
        let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        z.write_all(&raw).unwrap();
        let mut p = vec![0u8; 4];
        p.extend(z.finish().unwrap());
        let s = symbols(&p).unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!((s[0].name.as_str(), s[0].digits, s[0].id), ("XAUUSDm", 3, 77));
    }

    #[test]
    fn tick_scale() {
        let mut w = Writer::new();
        w.u32(77).u32(1_796_042_498).u32(67).f64(4042760.0).f64(4043000.0).f64(0.0).i64(1).u32(0).u16(0);
        let t = ticks(&w.finish());
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].scaled(3), (4042.76, 4043.0));
        assert_eq!(t[0].time_ms, 1_796_042_498_000);
    }
}

/// Money as the terminal shows it: the server stores doubles (6.6899999999999995 → 6.69).
fn cents(x: f64) -> f64 {
    (x * 100.0).round() / 100.0 + 0.0 // + 0.0 turns -0.0 into 0.0
}

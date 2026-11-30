//! Expert advisors: pure strategy logic (no I/O) shared by the live runner in `mt5` and the
//! M1 backtester, so a backtest and a live session make the same decisions from the same bars.

pub mod backtest;
pub mod threecandle;

use serde::{Deserialize, Serialize};

pub const MINUTE_MS: i64 = 60_000;
pub const HOUR_MS: i64 = 3_600_000;

/// One OHLC bar; `t` = open time in unix ms (broker clock).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Bar {
    pub t: i64,
    pub o: f64,
    pub h: f64,
    pub l: f64,
    pub c: f64,
}

/// EMA seeded with the first value (MT5 `iMA` MODE_EMA behaviour).
pub fn ema(x: &[f64], n: usize) -> Vec<f64> {
    let mut out = Vec::with_capacity(x.len());
    if x.is_empty() {
        return out;
    }
    let k = 2.0 / (n as f64 + 1.0);
    let mut e = x[0];
    out.push(e);
    for v in &x[1..] {
        e = v * k + e * (1.0 - k);
        out.push(e);
    }
    out
}

/// ATR as a simple average of true range (MT5 `iATR`); the first bars average what exists.
pub fn atr(b: &[Bar], n: usize) -> Vec<f64> {
    let tr: Vec<f64> = (0..b.len())
        .map(|i| if i == 0 { b[0].h - b[0].l } else { (b[i].h - b[i].l).max((b[i].h - b[i - 1].c).abs()).max((b[i].l - b[i - 1].c).abs()) })
        .collect();
    let mut out = Vec::with_capacity(b.len());
    let mut s = 0.0;
    for i in 0..tr.len() {
        s += tr[i];
        if i >= n {
            s -= tr[i - n];
        }
        out.push(s / (i + 1).min(n) as f64);
    }
    out
}

/// Gold market hours used by the research data (UTC): closed 21:00–22:00 daily and over the weekend.
pub fn gold_open(t_ms: i64) -> bool {
    let secs = t_ms.div_euclid(1000);
    let h = secs.div_euclid(3600).rem_euclid(24);
    let wd = (secs.div_euclid(86_400) + 4).rem_euclid(7); // 1970-01-01 was a Thursday; 0 = Sunday
    !(h == 21 || wd == 6 || (wd == 5 && h >= 21) || (wd == 0 && h < 22))
}

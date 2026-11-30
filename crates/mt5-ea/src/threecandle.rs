//! ThreeCandle v3.10–3.12 (H1 trend setup), ported from `ThreeCandle_v3.mq5`.
//!
//! Buy (sell mirrored) on the open of a new H1 bar when the last three closed bars are all green,
//! the last close breaks the previous swing high or the 20-bar range before the pattern, it is
//! above EMA50, above the 30-day EMA (720 H1 bars) whose value is higher than 24 bars ago, and
//! the pattern moved at least 1 ATR(14). One shot per direction until a bar without a signal.
//! Initial SL: low of the middle bar, widened to 1.5 ATR. Trailing: once 3 ATR in profit,
//! SL = price − 3 ATR, only tightening. No TP.

use serde::{Deserialize, Serialize};

use crate::{atr, ema, Bar};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Params {
    pub use_ema: bool,
    pub ema_period: usize,
    pub use_structure: bool,
    pub swing_lookback: usize,
    pub range_lookback: usize,
    pub min_displace_atr: f64,
    /// 0 = off
    pub htf_days: usize,
    pub atr_period: usize,
    pub sl_atr: f64,
    pub trail_start_atr: f64,
    pub trail_step_atr: f64,
}

impl Default for Params {
    fn default() -> Self {
        Params {
            use_ema: true,
            ema_period: 50,
            use_structure: true,
            swing_lookback: 20,
            range_lookback: 20,
            min_displace_atr: 1.0,
            htf_days: 30,
            atr_period: 14,
            sl_atr: 1.5,
            trail_start_atr: 3.0,
            trail_step_atr: 3.0,
        }
    }
}

impl Params {
    /// Closed H1 bars needed before the first trade (30-day EMA plus its 1-day slope).
    pub fn warmup(&self) -> usize {
        if self.htf_days > 0 { 24 * self.htf_days + 24 } else { 30 }
    }
}

/// Indicators over a run of closed H1 bars (index 0 = oldest).
pub struct Series {
    pub bars: Vec<Bar>,
    pub atr: Vec<f64>,
    pub ema: Vec<f64>,
    pub htf: Vec<f64>,
}

impl Series {
    pub fn new(bars: Vec<Bar>, p: &Params) -> Series {
        let c: Vec<f64> = bars.iter().map(|b| b.c).collect();
        Series {
            atr: atr(&bars, p.atr_period),
            ema: ema(&c, p.ema_period),
            htf: if p.htf_days > 0 { ema(&c, 24 * p.htf_days) } else { vec![] },
            bars,
        }
    }

    /// Unfiltered pattern at closed bar `k`: ±1, or 0.
    pub fn pattern(&self, k: usize) -> i8 {
        if k < 2 {
            return 0;
        }
        let b = &self.bars;
        let up = |x: &Bar| x.c > x.o;
        let dn = |x: &Bar| x.c < x.o;
        if up(&b[k]) && up(&b[k - 1]) && up(&b[k - 2]) {
            1
        } else if dn(&b[k]) && dn(&b[k - 1]) && dn(&b[k - 2]) {
            -1
        } else {
            0
        }
    }

    /// Close of bar `k` beyond the last swing or the range of the bars before the pattern.
    fn breaks_structure(&self, k: usize, sig: i8, p: &Params) -> bool {
        let b = &self.bars;
        // shift i = bars back from the bar that is about to open (k+1); the pattern is shifts 1..3
        let sh = |i: usize| -> Option<&Bar> { (k + 1).checked_sub(i).map(|j| &b[j]) };
        let c1 = b[k].c;
        let mut swing = None;
        for i in 4..=3 + p.swing_lookback {
            let (Some(a), Some(nw), Some(ol)) = (sh(i), sh(i - 1), sh(i + 1)) else { break };
            let hit = if sig > 0 { a.h > nw.h && a.h >= ol.h } else { a.l < nw.l && a.l <= ol.l };
            if hit {
                swing = Some(if sig > 0 { a.h } else { a.l });
                break;
            }
        }
        let mut range = if sig > 0 { f64::NEG_INFINITY } else { f64::INFINITY };
        for i in 4..=3 + p.range_lookback {
            let Some(a) = sh(i) else { break };
            range = if sig > 0 { range.max(a.h) } else { range.min(a.l) };
        }
        if sig > 0 {
            swing.is_some_and(|s| c1 > s) || c1 > range
        } else {
            swing.is_some_and(|s| c1 < s) || c1 < range
        }
    }

    /// Entry signal at closed bar `k` after every filter: +1 buy, −1 sell, 0 none.
    pub fn signal(&self, k: usize, p: &Params) -> i8 {
        if k < p.warmup().max(30) || k >= self.bars.len() {
            return 0;
        }
        let sig = self.pattern(k);
        if sig == 0 {
            return 0;
        }
        let c1 = self.bars[k].c;
        let s = sig as f64;
        if p.use_structure && !self.breaks_structure(k, sig, p) {
            return 0;
        }
        if p.use_ema && s * (c1 - self.ema[k]) < 0.0 {
            return 0;
        }
        if (c1 - self.bars[k - 2].o).abs() / self.atr[k] < p.min_displace_atr {
            return 0;
        }
        if p.htf_days > 0 {
            let (h, h1) = (self.htf[k], self.htf[k - 24]);
            if !(s * (c1 - h) > 0.0 && s * (h - h1) > 0.0) {
                return 0;
            }
        }
        sig
    }

    /// Initial stop for an entry at `entry` on the bar after closed bar `k`.
    pub fn initial_sl(&self, k: usize, side: i8, entry: f64, p: &Params) -> f64 {
        let s = side as f64;
        let mid = &self.bars[k - 1];
        let sl = if side > 0 { mid.l } else { mid.h };
        let min = p.sl_atr * self.atr[k];
        if s * (entry - sl) <= 0.0 || (entry - sl).abs() < min {
            entry - s * min
        } else {
            sl
        }
    }
}

/// New stop if the trailing rule moves it (only ever tightening), given the exit-side price.
pub fn trail(side: i8, entry: f64, sl: f64, px: f64, atr: f64, p: &Params) -> Option<f64> {
    let s = side as f64;
    if s * (px - entry) < p.trail_start_atr * atr {
        return None;
    }
    let nsl = px - s * p.trail_step_atr * atr;
    (sl == 0.0 || s * (nsl - sl) > 0.0).then_some(nsl)
}

/// "One signal per direction" memory: a buy fires once, then not again until a bar with no
/// signal (or a sell). Only updated on bars where the EA could trade, like the MQL5 original.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct OneShot {
    pub last_buy: bool,
    pub last_sell: bool,
}

impl OneShot {
    pub fn update(&mut self, sig: i8) -> Option<i8> {
        match sig {
            1 if !self.last_buy => {
                *self = OneShot { last_buy: true, last_sell: false };
                Some(1)
            }
            -1 if !self.last_sell => {
                *self = OneShot { last_buy: false, last_sell: true };
                Some(-1)
            }
            0 => {
                *self = OneShot::default();
                None
            }
            _ => None,
        }
    }
}

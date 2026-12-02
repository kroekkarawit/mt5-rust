//! Bar columns and indicator math. Pure Rust, panic-free for any input: every helper takes
//! the visible prefix of a column and returns a vector of the same length.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::{Candle, MAX_BARS};

/// Closed bars of the script's timeframe as shared columns, oldest first. Cloning is cheap, so
/// a runner builds this once per new bar and reuses it for every `manage` call in that bar.
#[derive(Clone, Debug)]
pub struct Bars {
    pub(crate) time: Arc<[f64]>,
    pub(crate) open: Arc<[f64]>,
    pub(crate) high: Arc<[f64]>,
    pub(crate) low: Arc<[f64]>,
    pub(crate) close: Arc<[f64]>,
    pub(crate) volume: Arc<[f64]>,
    pub(crate) raw: Arc<[mt5_ea::Bar]>,
}

impl Bars {
    /// Keeps the newest [`MAX_BARS`] candles.
    pub fn new(candles: &[Candle]) -> Bars {
        Bars::all(&candles[candles.len().saturating_sub(MAX_BARS)..])
    }

    /// Every candle (the backtest shows scripts a window of it per call).
    pub(crate) fn all(c: &[Candle]) -> Bars {
        let col = |f: fn(&Candle) -> f64| -> Arc<[f64]> { c.iter().map(f).collect() };
        Bars {
            time: col(|x| x.t.div_euclid(1000) as f64),
            open: col(|x| x.o),
            high: col(|x| x.h),
            low: col(|x| x.l),
            close: col(|x| x.c),
            volume: col(|x| x.v),
            raw: c
                .iter()
                .map(|x| mt5_ea::Bar {
                    t: x.t,
                    o: x.o,
                    h: x.h,
                    l: x.l,
                    c: x.c,
                })
                .collect(),
        }
    }

    pub fn len(&self) -> usize {
        self.close.len()
    }

    pub fn is_empty(&self) -> bool {
        self.close.is_empty()
    }

    /// Open time (unix ms) of bar `i`.
    pub fn time_ms(&self, i: usize) -> Option<i64> {
        self.raw.get(i).map(|b| b.t)
    }
}

/// A read-only number column seen by scripts: a window of shared data, so a backtest can hand
/// out the bars up to "now" without copying (and without lookahead).
#[derive(Clone, Debug)]
pub struct Series {
    pub(crate) data: Arc<[f64]>,
    pub(crate) start: usize,
    pub(crate) len: usize,
    /// values are whole numbers to return as INT (bar times)
    pub(crate) int: bool,
}

impl Series {
    pub(crate) fn new(v: Vec<f64>) -> Series {
        let len = v.len();
        Series {
            data: v.into(),
            start: 0,
            len,
            int: false,
        }
    }

    /// `len` values from `start`, clamped to the data.
    pub(crate) fn view(data: &Arc<[f64]>, start: usize, len: usize) -> Series {
        let start = start.min(data.len());
        Series {
            data: data.clone(),
            start,
            len: len.min(data.len() - start),
            int: false,
        }
    }

    pub(crate) fn slice(&self) -> &[f64] {
        &self.data[self.start..self.start + self.len]
    }

    /// Identity of the window for the indicator cache: address of its first value.
    pub(crate) fn addr(&self) -> usize {
        self.data.as_ptr() as usize + self.start * std::mem::size_of::<f64>()
    }

    /// Element `i`, negative = from the end (Rhai array convention).
    pub(crate) fn at(&self, i: i64) -> Option<f64> {
        let j = if i < 0 {
            (self.len as i64).checked_add(i)?
        } else {
            i
        };
        if j < 0 || j as u64 >= self.len as u64 {
            return None;
        }
        Some(self.data[self.start + j as usize])
    }
}

/// Simple moving average; the first `n-1` values average what exists (like `mt5_ea::atr`).
pub fn sma(x: &[f64], n: usize) -> Vec<f64> {
    let n = n.max(1);
    let mut out = Vec::with_capacity(x.len());
    let mut s = 0.0;
    for i in 0..x.len() {
        s += x[i];
        if i >= n {
            s -= x[i - n];
        }
        out.push(s / (i + 1).min(n) as f64);
    }
    out
}

/// EMA seeded with the first value (MT5 `iMA` MODE_EMA), shared with the built-in EAs.
pub fn ema(x: &[f64], n: usize) -> Vec<f64> {
    mt5_ea::ema(x, n.max(1))
}

/// RSI with Wilder smoothing (MT5 `iRSI`): from bar `n` on it equals MT5; before that the
/// averages are taken over the changes so far, and bar 0 (no change yet) is 50.
pub fn rsi(x: &[f64], n: usize) -> Vec<f64> {
    let n = n.max(1);
    let mut out = Vec::with_capacity(x.len());
    let (mut up, mut dn) = (0.0, 0.0);
    for i in 0..x.len() {
        if i == 0 {
            out.push(50.0);
            continue;
        }
        let d = x[i] - x[i - 1];
        let (g, l) = (d.max(0.0), (-d).max(0.0));
        if i <= n {
            // plain average of the first n changes, as MT5 seeds it
            up = (up * (i - 1) as f64 + g) / i as f64;
            dn = (dn * (i - 1) as f64 + l) / i as f64;
        } else {
            up = (up * (n - 1) as f64 + g) / n as f64;
            dn = (dn * (n - 1) as f64 + l) / n as f64;
        }
        out.push(if dn == 0.0 {
            if up == 0.0 {
                50.0
            } else {
                100.0
            }
        } else {
            100.0 - 100.0 / (1.0 + up / dn)
        });
    }
    out
}

/// Rolling maximum of the last `n` values including the current one (window shrinks at the start).
pub fn highest(x: &[f64], n: usize) -> Vec<f64> {
    rolling(x, n, |a, b| a >= b)
}

/// Rolling minimum, see [`highest`].
pub fn lowest(x: &[f64], n: usize) -> Vec<f64> {
    rolling(x, n, |a, b| a <= b)
}

// monotonic deque: O(len) whatever n is, so a script cannot make it quadratic
fn rolling(x: &[f64], n: usize, keep: fn(f64, f64) -> bool) -> Vec<f64> {
    let n = n.max(1);
    let mut q: VecDeque<usize> = VecDeque::new();
    let mut out = Vec::with_capacity(x.len());
    for i in 0..x.len() {
        while q.back().is_some_and(|&j| !keep(x[j], x[i])) {
            q.pop_back();
        }
        q.push_back(i);
        while q.front().is_some_and(|&j| i - j >= n) {
            q.pop_front();
        }
        out.push(q.front().map_or(f64::NAN, |&j| x[j]));
    }
    out
}

/// Population standard deviation over the last `n` values (MT5 `iStdDev`), window shrinks at
/// the start. Sums are taken relative to the first value to keep precision at gold prices.
pub fn stddev(x: &[f64], n: usize) -> Vec<f64> {
    let n = n.max(1);
    let base = x.first().copied().unwrap_or(0.0);
    let (mut s, mut s2) = (0.0, 0.0);
    let mut out = Vec::with_capacity(x.len());
    for i in 0..x.len() {
        let v = x[i] - base;
        s += v;
        s2 += v * v;
        if i >= n {
            let w = x[i - n] - base;
            s -= w;
            s2 -= w * w;
        }
        let m = (i + 1).min(n) as f64;
        out.push((s2 / m - (s / m) * (s / m)).max(0.0).sqrt());
    }
    out
}

/// ATR over candles (MT5 `iATR`, simple average of true range), shared with the built-in EAs.
pub fn atr(b: &[mt5_ea::Bar], n: usize) -> Vec<f64> {
    mt5_ea::atr(b, n.max(1))
}

/// Civil date from unix seconds: (year, month 1-12, day 1-31, hour, minute, weekday 0 = Sunday).
pub fn civil(t: i64) -> (i64, i64, i64, i64, i64, i64) {
    let days = t.div_euclid(86_400);
    let secs = t.rem_euclid(86_400);
    // Howard Hinnant's days_from_civil inverse
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    (
        y,
        m,
        d,
        secs / 3600,
        secs % 3600 / 60,
        (days + 4).rem_euclid(7),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indicators_on_edge_input() {
        for f in [sma, ema, rsi, highest, lowest, stddev] {
            assert!(f(&[], 5).is_empty());
            assert_eq!(f(&[1.0], 0).len(), 1);
            assert_eq!(f(&[1.0, f64::NAN, 3.0], usize::MAX).len(), 3);
        }
        assert!(atr(&[], 14).is_empty());
    }

    #[test]
    fn rolling_and_sma() {
        let x = [3.0, 1.0, 4.0, 1.0, 5.0, 9.0, 2.0];
        assert_eq!(highest(&x, 3), vec![3.0, 3.0, 4.0, 4.0, 5.0, 9.0, 9.0]);
        assert_eq!(lowest(&x, 3), vec![3.0, 1.0, 1.0, 1.0, 1.0, 1.0, 2.0]);
        assert_eq!(sma(&[2.0, 4.0, 6.0, 8.0], 2), vec![2.0, 3.0, 5.0, 7.0]);
        let sd = stddev(&[2.0, 4.0, 4.0, 4.0, 5.0, 5.0, 7.0, 9.0], 8);
        assert!((sd[7] - 2.0).abs() < 1e-12);
    }

    #[test]
    fn rsi_wilder() {
        // all gains: 100; flat: 50
        assert_eq!(*rsi(&[1.0, 2.0, 3.0, 4.0], 2).last().unwrap(), 100.0);
        assert_eq!(*rsi(&[1.0, 1.0, 1.0], 2).last().unwrap(), 50.0);
        let r = rsi(&[10.0, 11.0, 10.0, 12.0], 2);
        // seed after 2 changes: up 0.5, dn 0.5; then up (0.5+2)/2 = 1.25, dn 0.25 → 83.33
        assert!((r[3] - 100.0 * (1.0 - 1.0 / (1.0 + 5.0))).abs() < 1e-9);
    }

    #[test]
    fn civil_dates() {
        assert_eq!(civil(0), (1970, 1, 1, 0, 0, 4));
        // 2026-11-02 10:30 UTC, a Monday
        assert_eq!(
            civil(1_793_577_600 + 10 * 3600 + 30 * 60),
            (2026, 11, 2, 10, 30, 1)
        );
        assert_eq!(civil(-1).0, 1969);
    }

    #[test]
    fn series_index() {
        let s = Series::view(&Arc::from(vec![1.0, 2.0, 3.0]), 0, 2);
        assert_eq!(s.at(-1), Some(2.0));
        assert_eq!(s.at(2), None);
        let w = Series::view(&Arc::from(vec![1.0, 2.0, 3.0]), 1, 5);
        assert_eq!((w.len, w.at(0), w.slice()), (2, Some(2.0), &[2.0, 3.0][..]));
        assert_eq!(s.at(i64::MIN), None);
        assert_eq!(s.at(-3), None);
    }
}

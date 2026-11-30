//! M1-path backtest of ThreeCandle on H1 bars built from M1 data.
//!
//! Same model as the research engine `xau-h1-engine.mjs` (edge mode): one position at a time,
//! fixed size (results per 0.01 lot = 1 oz and in R), entry at the first M1 open of the new H1
//! bar, every M1 bar walked as O-L-H-C (or O-H-L-C): a stop crossed on the open fills at the
//! open (gap), otherwise at the stop; trailing uses ATR of the last closed H1 bar; three losses
//! in a row pause entries for 60 minutes; a position still open at the end is closed at the
//! last price. M1 OHLC cannot tell the real tick order, so both paths are only approximations.

use serde::Serialize;

use crate::threecandle::{trail, OneShot, Params, Series};
use crate::{gold_open, Bar, HOUR_MS};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Path {
    Olhc,
    Ohlc,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub path: Path,
    /// Round-trip cost per 1 oz in price units (0.12 ≈ Exness Zero on 0.01 lot of gold).
    pub cost: f64,
    /// Drop M1 bars outside gold market hours (research data from 24/7 crypto venues).
    pub session: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config { path: Path::Olhc, cost: 0.12, session: true }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Trade {
    /// open time of the H1 bar the trade was opened on (ms)
    pub t: i64,
    /// exit time (ms, M1 bar)
    pub t1: i64,
    pub side: i8,
    pub entry: f64,
    pub sl0: f64,
    pub exit: f64,
    /// result per 1 oz after cost (= $ per 0.01 lot of gold)
    pub per: f64,
    /// result in R (per / initial risk incl. cost)
    pub r: f64,
    /// "sl" | "trail" | "end"
    pub why: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    pub trades: usize,
    pub win_rate: f64,
    pub months: f64,
    pub r_per_month: f64,
    pub max_dd_r: f64,
    pub per_month: f64,
    pub max_dd: f64,
    pub from: i64,
    pub to: i64,
}

pub struct Data {
    pub m1: Vec<Bar>,
    pub h1: Vec<Bar>,
    /// index range of each H1 bar in `m1` (None: history bar without M1 data)
    span: Vec<Option<(usize, usize)>>,
}

impl Data {
    /// Validate and aggregate M1 bars (sorted, unique times) into H1.
    pub fn new(m1: Vec<Bar>, session: bool) -> Result<Data, String> {
        Data::with_history(vec![], m1, session)
    }

    /// Like [`Data::new`], with closed H1 bars before the M1 data as indicator history
    /// (brokers keep years of H1 but only months of M1). History bars are never traded.
    pub fn with_history(history: Vec<Bar>, m1: Vec<Bar>, session: bool) -> Result<Data, String> {
        let mut prev = i64::MIN;
        for x in &m1 {
            if !(x.o.is_finite() && x.h.is_finite() && x.l.is_finite() && x.c.is_finite()) || x.t <= prev || x.h < x.o.max(x.c) || x.l > x.o.min(x.c) {
                return Err(format!("invalid or unordered M1 bar at {}", x.t));
            }
            prev = x.t;
        }
        let m1: Vec<Bar> = if session { m1.into_iter().filter(|x| gold_open(x.t)).collect() } else { m1 };
        if m1.is_empty() {
            return Err("no M1 data".into());
        }
        let first = m1[0].t.div_euclid(HOUR_MS) * HOUR_MS;
        let mut h1: Vec<Bar> = history.into_iter().filter(|b| b.t < first).collect();
        let mut span: Vec<Option<(usize, usize)>> = vec![None; h1.len()];
        for (i, x) in m1.iter().enumerate() {
            let t = x.t.div_euclid(HOUR_MS) * HOUR_MS;
            match h1.last_mut() {
                Some(b) if b.t == t => {
                    b.h = b.h.max(x.h);
                    b.l = b.l.min(x.l);
                    b.c = x.c;
                    if let Some(sp) = span.last_mut().unwrap() {
                        sp.1 = i;
                    }
                }
                _ => {
                    h1.push(Bar { t, ..*x });
                    span.push(Some((i, i)));
                }
            }
        }
        Ok(Data { m1, h1, span })
    }
}

struct Pos {
    side: i8,
    entry: f64,
    sl: f64,
    sl0: f64,
    risk: f64,
    t: i64,
    armed: bool,
}

pub fn run(d: &Data, p: &Params, cfg: &Config) -> Vec<Trade> {
    let s = Series::new(d.h1.clone(), p);
    let n = d.h1.len();
    let mut trades = vec![];
    let mut pos: Option<Pos> = None;
    let mut shot = OneShot::default();
    let (mut losses, mut pause_until) = (0, i64::MIN);
    let first = d.span.iter().position(Option::is_some).unwrap_or(0);
    for k in first.saturating_sub(1).max(30)..n.saturating_sub(1) {
        let next = d.h1[k + 1].t;
        let Some((j0, j1)) = d.span[k + 1] else { continue };
        if pos.is_none() && next >= pause_until {
            if let Some(side) = shot.update(s.signal(k, p)) {
                let entry = d.m1[j0].o;
                let sl = s.initial_sl(k, side, entry, p);
                pos = Some(Pos { side, entry, sl, sl0: sl, risk: (entry - sl).abs() + cfg.cost, t: next, armed: false });
            }
        }
        let atr = s.atr[k];
        for x in &d.m1[j0..=j1] {
            let Some(q) = pos.as_mut() else { break };
            let sd = q.side as f64;
            let pts = match cfg.path {
                Path::Olhc => [x.o, x.l, x.h, x.c],
                Path::Ohlc => [x.o, x.h, x.l, x.c],
            };
            for (i, &px) in pts.iter().enumerate() {
                let q = pos.as_mut().unwrap();
                if sd * (px - q.sl) <= 0.0 {
                    let fill = if i == 0 { px } else { q.sl };
                    let why = if q.armed { "trail" } else { "sl" };
                    close(&mut pos, x.t, fill, why, cfg.cost, &mut trades, &mut losses, &mut pause_until);
                    break;
                }
                if let Some(nsl) = trail(q.side, q.entry, q.sl, px, atr, p) {
                    q.sl = nsl;
                    q.armed = true;
                } else if sd * (px - q.entry) >= p.trail_start_atr * atr {
                    q.armed = true;
                }
            }
        }
    }
    if pos.is_some() {
        let last = d.m1.last().unwrap();
        close(&mut pos, last.t, last.c, "end", cfg.cost, &mut trades, &mut losses, &mut pause_until);
    }
    trades
}

#[allow(clippy::too_many_arguments)]
fn close(pos: &mut Option<Pos>, t1: i64, exit: f64, why: &'static str, cost: f64, trades: &mut Vec<Trade>, losses: &mut u32, pause_until: &mut i64) {
    let q = pos.take().unwrap();
    let per = q.side as f64 * (exit - q.entry) - cost;
    trades.push(Trade { t: q.t, t1, side: q.side, entry: q.entry, sl0: q.sl0, exit, per, r: per / q.risk, why });
    if per < 0.0 {
        *losses += 1;
        if *losses >= 3 {
            *pause_until = t1 + HOUR_MS;
            *losses = 0;
        }
    } else {
        *losses = 0;
    }
}

pub fn summary(d: &Data, trades: &[Trade]) -> Summary {
    let (from, to) = (d.m1[0].t, d.m1.last().unwrap().t);
    let months = (to - from) as f64 / (30.44 * 86_400_000.0);
    let (mut eq, mut pk, mut dd, mut eqr, mut pkr, mut ddr) = (0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64);
    for t in trades {
        eq += t.per;
        pk = pk.max(eq);
        dd = dd.max(pk - eq);
        eqr += t.r;
        pkr = pkr.max(eqr);
        ddr = ddr.max(pkr - eqr);
    }
    Summary {
        trades: trades.len(),
        win_rate: trades.iter().filter(|t| t.per > 0.0).count() as f64 / trades.len().max(1) as f64,
        months,
        r_per_month: eqr / months,
        max_dd_r: ddr,
        per_month: eq / months,
        max_dd: dd,
        from,
        to,
    }
}

/// M1 bars from JSON: `[{t,o,h,l,c,..}]` or `[[t,o,h,l,c,..]]` (t in ms or s).
pub fn parse_m1(text: &str) -> Result<Vec<Bar>, String> {
    let v: serde_json::Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let arr = v.as_array().ok_or("expected a JSON array")?;
    let num = |x: Option<&serde_json::Value>| x.and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok()))).ok_or("bad number");
    let mut out = Vec::with_capacity(arr.len());
    for x in arr {
        let (t, o, h, l, c) = if let Some(a) = x.as_array() {
            (num(a.first())?, num(a.get(1))?, num(a.get(2))?, num(a.get(3))?, num(a.get(4))?)
        } else {
            (num(x.get("t").or(x.get("time")))?, num(x.get("o").or(x.get("open")))?, num(x.get("h").or(x.get("high")))?, num(x.get("l").or(x.get("low")))?, num(x.get("c").or(x.get("close")))?)
        };
        let t = if t < 1e11 { t * 1000.0 } else { t } as i64;
        out.push(Bar { t, o, h, l, c });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m1_hour(t: i64, o: f64, c: f64, h: f64, l: f64) -> Vec<Bar> {
        // 60 M1 bars that open at o, touch h and l, close at c
        (0..60)
            .map(|i| {
                let px = o + (c - o) * i as f64 / 59.0;
                let (hh, ll) = if i == 20 { (h, px.min(l + 0.0)) } else if i == 40 { (px.max(h), l) } else { (px + 0.01, px - 0.01) };
                Bar { t: t + i * 60_000, o: px, h: hh.max(px), l: ll.min(px), c: px }
            })
            .collect()
    }

    #[test]
    fn one_shot() {
        let mut s = OneShot::default();
        assert_eq!(s.update(1), Some(1));
        assert_eq!(s.update(1), None);
        assert_eq!(s.update(-1), Some(-1));
        assert_eq!(s.update(0), None);
        assert_eq!(s.update(-1), Some(-1));
    }

    #[test]
    fn trail_only_tightens() {
        let p = Params::default();
        assert_eq!(trail(1, 100.0, 95.0, 102.0, 1.0, &p), None); // +2 ATR < 3
        assert_eq!(trail(1, 100.0, 95.0, 104.0, 1.0, &p), Some(101.0));
        assert_eq!(trail(1, 100.0, 101.5, 104.0, 1.0, &p), None);
        assert_eq!(trail(-1, 100.0, 105.0, 96.0, 1.0, &p), Some(99.0));
    }

    #[test]
    fn session_hours() {
        // 2026-11-02 is a Monday
        let mon = 1_793_577_600_000i64;
        assert!(gold_open(mon + 10 * HOUR_MS));
        assert!(!gold_open(mon + 21 * HOUR_MS));
        assert!(!gold_open(mon + 5 * 86_400_000 + 3 * HOUR_MS)); // Saturday
        assert!(gold_open(mon - 86_400_000 + 22 * HOUR_MS + 1)); // Sunday 22:00
    }

    #[test]
    fn aggregates_and_runs() {
        let mon = 1_793_577_600_000i64;
        let mut m1 = vec![];
        let mut px = 100.0;
        for h in 0..20 {
            let c = px + if h % 2 == 0 { 1.0 } else { -0.5 };
            m1.extend(m1_hour(mon + h * HOUR_MS, px, c, px.max(c) + 0.3, px.min(c) - 0.3));
            px = c;
        }
        let d = Data::new(m1, true).unwrap();
        assert_eq!(d.h1.len(), 20);
        assert!(run(&d, &Params::default(), &Config::default()).is_empty()); // < warmup
    }
}

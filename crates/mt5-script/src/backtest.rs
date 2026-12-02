//! M1-path backtest of a script, the same model as `mt5_ea::backtest` generalised to the
//! script's timeframe: one position at a time, fixed size (results per 1 unit and in R), the
//! script runs at the first M1 open of each new bar and enters there, every M1 bar is walked as
//! O-L-H-C (or O-H-L-C) with `manage` called at each of the four prices; a stop or target
//! crossed on the open fills at the open (gap), otherwise at its level; N losses in a row pause
//! entries (host rule, like the live runner); a position still open at the end is closed at the
//! last price. The script is called exactly as a live runner calls it, with only closed bars.

use serde_json::Value as J;

pub use mt5_ea::backtest::{Path, Summary, Trade};

use crate::script::{Decision, Position, Snapshot, Symbol};
use crate::{Bars, Candle, Script, ScriptError, Timeframe};

pub struct Data {
    pub m1: Vec<Candle>,
    /// bars of the script's timeframe: history first, then aggregated from `m1`
    pub bars: Vec<Candle>,
    pub tf: Timeframe,
    /// index range of each bar in `m1` (None: history bar without M1 data)
    span: Vec<Option<(usize, usize)>>,
    all: Bars,
}

impl Data {
    /// Validate M1 (sorted, unique, sane OHLC) and aggregate it into `tf` bars. `history` are
    /// closed `tf` bars before the M1 data, used for indicators only (never traded).
    pub fn new(history: Vec<Candle>, m1: Vec<Candle>, tf: Timeframe) -> Result<Data, String> {
        let mut prev = i64::MIN;
        for x in &m1 {
            if !(x.o.is_finite() && x.h.is_finite() && x.l.is_finite() && x.c.is_finite())
                || x.t <= prev
                || x.h < x.o.max(x.c)
                || x.l > x.o.min(x.c)
            {
                return Err(format!("invalid or unordered M1 bar at {}", x.t));
            }
            prev = x.t;
        }
        if m1.is_empty() {
            return Err("no M1 data".into());
        }
        let step = tf.ms();
        let first = m1[0].t.div_euclid(step) * step;
        let mut bars: Vec<Candle> = history.into_iter().filter(|b| b.t < first).collect();
        if bars.windows(2).any(|w| w[0].t >= w[1].t) {
            return Err("history bars are not sorted by time".into());
        }
        let mut span: Vec<Option<(usize, usize)>> = vec![None; bars.len()];
        for (i, x) in m1.iter().enumerate() {
            let t = x.t.div_euclid(step) * step;
            match bars.last_mut() {
                Some(b) if b.t == t => {
                    b.h = b.h.max(x.h);
                    b.l = b.l.min(x.l);
                    b.c = x.c;
                    b.v += x.v;
                    if let Some(Some(sp)) = span.last_mut() {
                        sp.1 = i;
                    }
                }
                _ => {
                    bars.push(Candle { t, ..*x });
                    span.push(Some((i, i)));
                }
            }
        }
        if bars.len() > crate::MAX_BARS * 20 {
            return Err(format!("{} bars is too many for one backtest", bars.len()));
        }
        let all = Bars::all(&bars);
        Ok(Data {
            m1,
            bars,
            tf,
            span,
            all,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LossPause {
    pub losses: u32,
    pub minutes: i64,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub path: Path,
    /// Round-trip cost per unit in price units (spread + commission).
    pub cost: f64,
    /// `ctx.equity` = this + closed and floating results of 1 unit.
    pub start_equity: f64,
    /// Pause entries after N losses in a row (the live runner's rule: 3 losses, 60 min).
    pub loss_pause: Option<LossPause>,
    pub symbol: Symbol,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            path: Path::Olhc,
            cost: 0.12,
            start_equity: 10_000.0,
            loss_pause: Some(LossPause {
                losses: 3,
                minutes: 60,
            }),
            symbol: Symbol {
                name: "XAUUSD".into(),
                digits: 2,
                point: 0.01,
            },
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Outcome {
    pub trades: Vec<Trade>,
    pub on_bar_calls: usize,
    pub manage_calls: usize,
    /// script errors and rejected decisions (each one skipped, like a live runner would)
    pub errors: usize,
    pub first_errors: Vec<String>,
    /// last lines of the script's own log
    pub logs: Vec<String>,
    pub entries: usize,
}

struct Pos {
    p: Position,
    sl0: f64,
    risk: f64,
    moved: bool,
}

struct Book<'a> {
    cfg: &'a Config,
    pos: Option<Pos>,
    out: Outcome,
    realized: f64,
    losses: u32,
    pause_until: i64,
}

impl Book<'_> {
    fn close(&mut self, t1: i64, exit: f64, why: &'static str) {
        let Some(q) = self.pos.take() else { return };
        let side = q.p.side.dir();
        let per = side as f64 * (exit - q.p.entry) - self.cfg.cost;
        self.realized += per;
        self.out.trades.push(Trade {
            t: q.p.opened_ms,
            t1,
            side,
            entry: q.p.entry,
            sl0: q.sl0,
            exit,
            per,
            r: per / q.risk,
            why,
        });
        if per < 0.0 {
            self.losses += 1;
            if let Some(lp) = self.cfg.loss_pause.filter(|lp| self.losses >= lp.losses) {
                self.pause_until = t1 + lp.minutes * 60_000;
                self.losses = 0;
            }
        } else {
            self.losses = 0;
        }
    }

    fn equity(&self, px: f64) -> f64 {
        let open = self
            .pos
            .as_ref()
            .map_or(0.0, |q| q.p.side.dir() as f64 * (px - q.p.entry));
        self.cfg.start_equity + self.realized + open
    }

    fn error(&mut self, e: ScriptError) {
        self.out.errors += 1;
        if self.out.first_errors.len() < 20 {
            self.out.first_errors.push(e.to_string());
        }
    }

    /// Apply a validated decision at price `px` (time `t`).
    fn apply(&mut self, d: Decision, t: i64, px: f64) {
        match d {
            Decision::None => {}
            Decision::Open { side, sl, tp } => {
                self.out.entries += 1;
                self.pos = Some(Pos {
                    p: Position {
                        side,
                        entry: px,
                        sl: Some(sl),
                        tp,
                        opened_ms: t,
                    },
                    sl0: sl,
                    risk: (px - sl).abs() + self.cfg.cost,
                    moved: false,
                });
            }
            Decision::Close => self.close(t, px, "close"),
            Decision::Modify { sl, tp } => {
                if let Some(q) = self.pos.as_mut() {
                    if sl.is_some() && sl != q.p.sl {
                        q.p.sl = sl;
                        q.moved = true;
                    }
                    q.p.tp = tp.or(q.p.tp);
                }
            }
        }
    }
}

/// Run `script` with `inputs` (missing = defaults) over `d`.
pub fn run(
    script: &Script,
    inputs: &serde_json::Map<String, J>,
    d: &Data,
    cfg: &Config,
) -> Result<Outcome, ScriptError> {
    if d.tf != script.meta.timeframe {
        return Err(ScriptError::Invalid(format!(
            "data is {} but the script trades {}",
            d.tf.name(),
            script.meta.timeframe.name()
        )));
    }
    let mut ea = script.instantiate(inputs, cfg.symbol.clone())?;
    let mut b = Book {
        cfg,
        pos: None,
        out: Outcome::default(),
        realized: 0.0,
        losses: 0,
        pause_until: i64::MIN,
    };
    let n = d.bars.len();
    let first = d.span.iter().position(Option::is_some).unwrap_or(0);
    for k in first.saturating_sub(1)..n.saturating_sub(1) {
        let Some((j0, j1)) = d.span[k + 1] else {
            continue;
        };
        let next = d.bars[k + 1].t;
        let px = d.m1[j0].o;
        // bars 0..=k are closed; the script decides at the first price of bar k+1
        let snap = Snapshot {
            bars: &d.all,
            closed: k + 1,
            now_ms: next,
            bid: px,
            ask: px,
            position: b.pos.as_ref().map(|q| q.p.clone()),
            equity: b.equity(px),
            can_open: b.pos.is_none() && next >= b.pause_until,
        };
        b.out.on_bar_calls += 1;
        match ea.on_bar(&snap) {
            Ok(dec) => b.apply(dec, next, px),
            Err(e) => b.error(e),
        }
        for x in &d.m1[j0..=j1] {
            if b.pos.is_none() {
                break;
            }
            let pts = match cfg.path {
                Path::Olhc => [x.o, x.l, x.h, x.c],
                Path::Ohlc => [x.o, x.h, x.l, x.c],
            };
            for (i, &px) in pts.iter().enumerate() {
                let Some(q) = b.pos.as_ref() else { break };
                let sd = q.p.side.dir() as f64;
                if let Some(sl) = q.p.sl.filter(|&sl| sd * (px - sl) <= 0.0) {
                    let why = if q.moved { "trail" } else { "sl" };
                    b.close(x.t, if i == 0 { px } else { sl }, why);
                    break;
                }
                if let Some(tp) = q.p.tp.filter(|&tp| sd * (px - tp) >= 0.0) {
                    b.close(x.t, if i == 0 { px } else { tp }, "tp");
                    break;
                }
                if !ea.has_manage() {
                    continue;
                }
                let snap = Snapshot {
                    bars: &d.all,
                    closed: k + 1,
                    now_ms: x.t,
                    bid: px,
                    ask: px,
                    position: Some(q.p.clone()),
                    equity: b.equity(px),
                    can_open: false,
                };
                b.out.manage_calls += 1;
                match ea.manage(&snap) {
                    Ok(dec) => b.apply(dec, x.t, px),
                    Err(e) => b.error(e),
                }
            }
        }
        keep_logs(&mut b.out.logs, ea.take_logs());
    }
    if b.pos.is_some() {
        let last = d.m1[d.m1.len() - 1];
        b.close(last.t, last.c, "end");
    }
    Ok(b.out)
}

fn keep_logs(logs: &mut Vec<String>, new: Vec<String>) {
    logs.extend(new);
    if logs.len() > 1000 {
        logs.drain(..logs.len() - 1000);
    }
}

/// Same statistics as `mt5_ea::backtest::summary`.
pub fn summary(d: &Data, trades: &[Trade]) -> Summary {
    let (from, to) = (d.m1[0].t, d.m1[d.m1.len() - 1].t);
    let months = (to - from) as f64 / (30.44 * 86_400_000.0);
    let (mut eq, mut pk, mut dd, mut eqr, mut pkr, mut ddr) =
        (0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64, 0.0f64);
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

/// Bars from JSON `[{time|t, open|o, high|h, low|l, close|c, tick_volume|volume|v?}]` (time in
/// s or ms), the format MT5 exports and `mt5_ea::backtest::parse_m1` reads, plus volume.
pub fn parse_candles(text: &str) -> Result<Vec<Candle>, String> {
    let bars = mt5_ea::backtest::parse_m1(text)?;
    let v: J = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let arr = v.as_array().ok_or("expected a JSON array")?;
    Ok(bars
        .into_iter()
        .zip(arr)
        .map(|(b, x)| {
            let vol = x
                .get("tick_volume")
                .or(x.get("volume"))
                .or(x.get("v"))
                .or(x.get(5))
                .and_then(J::as_f64)
                .unwrap_or(0.0);
            Candle {
                v: vol,
                ..Candle::from(b)
            }
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SRC: &str = r#"
        fn meta() { #{ name: "t", version: "1", timeframe: "H1", history: 50 } }
        fn inputs() { [] }
        fn on_bar(ctx) {
            if ctx.flat && ctx.bars == 3 { return #{ action: "buy", sl: ctx.ask - 1.0, tp: ctx.ask + 2.0 }; }
        }
    "#;

    fn hour(t: i64, o: f64, c: f64) -> Vec<Candle> {
        (0..60)
            .map(|i| {
                let px = o + (c - o) * i as f64 / 59.0;
                Candle {
                    t: t + i * 60_000,
                    o: px,
                    h: px + 0.01,
                    l: px - 0.01,
                    c: px,
                    v: 1.0,
                }
            })
            .collect()
    }

    #[test]
    fn entry_next_open_and_tp() {
        let t0 = 1_793_577_600_000i64;
        let mut m1 = vec![];
        let mut px = 100.0;
        for h in 0..6 {
            m1.extend(hour(t0 + h * 3_600_000, px, px + 1.0));
            px += 1.0;
        }
        let d = Data::new(vec![], m1, Timeframe::H1).unwrap();
        assert_eq!(d.bars.len(), 6);
        let s = Script::compile(SRC).unwrap();
        let o = run(
            &s,
            &Default::default(),
            &d,
            &Config {
                cost: 0.0,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(o.errors, 0, "{:?}", o.first_errors);
        assert_eq!(o.trades.len(), 1);
        let t = &o.trades[0];
        // 3 bars closed → enters at the open of the 4th hour (103), tp 105 inside the 5th hour
        assert_eq!(
            (t.t, t.entry, t.exit, t.why),
            (t0 + 3 * 3_600_000, 103.0, 105.0, "tp")
        );
    }
}

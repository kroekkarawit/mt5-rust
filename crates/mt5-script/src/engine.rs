//! The sandboxed Rhai engine and the API scripts see (`ctx`, series, indicator helpers).
//!
//! Built from `Engine::new_raw()` plus only the pure packages (arithmetic, logic, strings,
//! iterators, math, arrays, maps). Left out on purpose: `LanguageCorePackage` (`sleep` blocks
//! the thread, `exit`, `parse_json`, function metadata), time, blobs, debugging. `eval` is
//! disabled and the crate is built with `no_module` (no `import`) and `no_time`.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rhai::packages::{
    ArithmeticPackage, BasicArrayPackage, BasicIteratorPackage, BasicMapPackage, BasicMathPackage,
    BasicStringPackage, LogicPackage, MoreStringPackage, Package,
};
use rhai::{Array, Dynamic, Engine, EvalAltResult, Map, OptimizationLevel, FLOAT, INT};

use crate::limits::*;
use crate::script::{Position, Side, Symbol};
use crate::series::{self, Bars, Series};
use crate::Timeframe;

type Res<T> = Result<T, Box<EvalAltResult>>;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
    f: &'static str,
    src: usize,
    len: usize,
    n: i64,
}

enum KeepAlive {
    F(#[allow(dead_code)] Arc<[f64]>),
    B(#[allow(dead_code)] Arc<[mt5_ea::Bar]>),
}

/// Per-instance host state shared with the registered closures.
pub(crate) struct Shared {
    logs: Mutex<VecDeque<String>>,
    epoch: Instant,
    /// call deadline, ns since `epoch`
    deadline: AtomicU64,
    /// series values the current call may still allocate
    budget: AtomicUsize,
    /// indicator results by (helper, input column, visible length, period): `manage` runs on
    /// every tick over the same closed bars. The input is kept alive so its address cannot be
    /// reused by another column while the entry exists.
    cache: Mutex<HashMap<Key, (KeepAlive, Series)>>,
}

impl Shared {
    pub(crate) fn new() -> Arc<Shared> {
        Arc::new(Shared {
            logs: Default::default(),
            epoch: Instant::now(),
            deadline: AtomicU64::new(u64::MAX),
            budget: AtomicUsize::new(0),
            cache: Default::default(),
        })
    }

    pub(crate) fn begin_call(&self) {
        let ns = self.epoch.elapsed().as_nanos() as u64 + MAX_CALL_MS * 1_000_000;
        self.deadline.store(ns, Ordering::Relaxed);
        self.budget.store(MAX_SERIES_VALUES, Ordering::Relaxed);
    }

    pub(crate) fn log(&self, line: &str) {
        let mut l = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        if l.len() >= MAX_LOG_LINES {
            l.pop_front();
        }
        l.push_back(line.chars().take(MAX_LOG_LINE).collect());
    }

    pub(crate) fn take_logs(&self) -> Vec<String> {
        self.logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    fn alloc(&self, n: usize) -> Res<()> {
        let left = self.budget.load(Ordering::Relaxed);
        if n > left {
            return Err(
                "series memory limit reached in this call (too many indicator results)".into(),
            );
        }
        self.budget.store(left - n, Ordering::Relaxed);
        Ok(())
    }

    fn cached(
        &self,
        key: Key,
        keep: impl FnOnce() -> KeepAlive,
        f: impl FnOnce() -> Vec<f64>,
    ) -> Res<Series> {
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, s)) = c.get(&key) {
            return Ok(s.clone());
        }
        self.alloc(key.len)?;
        let s = Series::new(f());
        if c.len() >= 64 {
            c.clear();
        }
        c.insert(key, (keep(), s.clone()));
        Ok(s)
    }
}

/// What `ctx` is inside a script call. Cheap to clone: columns, inputs and state are shared.
#[derive(Clone)]
pub(crate) struct Ctx {
    pub bars: Bars,
    /// visible window: bars[start..start + len]
    pub start: usize,
    pub len: usize,
    pub now: i64,
    pub bid: f64,
    pub ask: f64,
    pub equity: f64,
    pub can_open: bool,
    pub pos: Option<Position>,
    pub sym: Arc<Symbol>,
    pub tf: Timeframe,
    pub inputs: Arc<Map>,
    pub state: Arc<Mutex<Map>>,
}

/// `ctx.position` as the script sees it.
#[derive(Clone)]
struct Pos {
    p: Position,
    profit: f64,
}

pub(crate) fn sandbox(sh: &Arc<Shared>) -> Engine {
    let mut e = Engine::new_raw();
    e.register_global_module(ArithmeticPackage::new().as_shared_module());
    e.register_global_module(LogicPackage::new().as_shared_module());
    e.register_global_module(BasicStringPackage::new().as_shared_module());
    e.register_global_module(MoreStringPackage::new().as_shared_module());
    e.register_global_module(BasicIteratorPackage::new().as_shared_module());
    e.register_global_module(BasicMathPackage::new().as_shared_module());
    e.register_global_module(BasicArrayPackage::new().as_shared_module());
    e.register_global_module(BasicMapPackage::new().as_shared_module());

    // the optimizer may evaluate code at compile time; nothing runs outside a limited call
    e.set_optimization_level(OptimizationLevel::None);
    e.disable_symbol("eval");
    e.set_strict_variables(true);
    e.set_max_operations(MAX_OPERATIONS);
    e.set_max_call_levels(MAX_CALL_LEVELS);
    e.set_max_expr_depths(MAX_EXPR_DEPTH, MAX_FN_EXPR_DEPTH);
    e.set_max_string_size(MAX_STRING);
    e.set_max_array_size(MAX_ARRAY);
    e.set_max_map_size(MAX_MAP);
    e.set_max_variables(MAX_VARIABLES);
    e.set_max_functions(MAX_FUNCTIONS);

    let s = sh.clone();
    e.on_print(move |m| s.log(m));
    let s = sh.clone();
    e.on_debug(move |m, _, pos| s.log(&format!("[debug {pos}] {m}")));
    let s = sh.clone();
    e.on_progress(move |ops| {
        // wall clock as a second line of defence (e.g. slow native string work per operation)
        if ops % 1024 == 0
            && s.epoch.elapsed().as_nanos() as u64 > s.deadline.load(Ordering::Relaxed)
        {
            return Some(Dynamic::from(format!(
                "time limit of {MAX_CALL_MS} ms exceeded"
            )));
        }
        None
    });
    register_api(&mut e, sh);
    e
}

fn period(n: INT) -> Res<usize> {
    if !(1..=MAX_PERIOD).contains(&n) {
        return Err(format!("period must be between 1 and {MAX_PERIOD}, got {n}").into());
    }
    Ok(n as usize)
}

fn numbers(a: &Array) -> Res<Vec<f64>> {
    a.iter()
        .map(|v| {
            v.as_float()
                .ok()
                .or_else(|| v.as_int().ok().map(|i| i as f64))
                .ok_or_else(|| {
                    format!("expected an array of numbers, found {}", v.type_name()).into()
                })
        })
        .collect()
}

pub(crate) fn number(v: &Dynamic) -> Option<f64> {
    v.as_float()
        .ok()
        .or_else(|| v.as_int().ok().map(|i| i as f64))
}

fn series_at(s: &Series, i: INT) -> Res<Dynamic> {
    match s.at(i) {
        Some(v) if s.int => Ok(Dynamic::from_int(v as INT)),
        Some(v) => Ok(Dynamic::from_float(v)),
        None => Err(EvalAltResult::ErrorArrayBounds(s.len, i, rhai::Position::NONE).into()),
    }
}

fn register_indicator(
    e: &mut Engine,
    sh: &Arc<Shared>,
    name: &'static str,
    f: fn(&[f64], usize) -> Vec<f64>,
) {
    let s = sh.clone();
    e.register_fn(name, move |x: &mut Series, n: INT| -> Res<Series> {
        let n = period(n)?;
        let key = Key {
            f: name,
            src: x.addr(),
            len: x.len,
            n: n as i64,
        };
        s.cached(key, || KeepAlive::F(x.data.clone()), || f(x.slice(), n))
    });
    let s = sh.clone();
    e.register_fn(name, move |x: Array, n: INT| -> Res<Series> {
        let n = period(n)?;
        let v = numbers(&x)?;
        s.alloc(v.len())?;
        Ok(Series::new(f(&v, n)))
    });
}

/// Element-wise `a op b`, aligned at the newest value (the shorter length wins), so
/// `ema(c, 12) - ema(c, 26)` is a MACD line that `sma`/`ema` accept again.
fn zip(sh: &Shared, a: &Series, b: &Series, op: fn(f64, f64) -> f64) -> Res<Series> {
    let (x, y) = (a.slice(), b.slice());
    let n = x.len().min(y.len());
    sh.alloc(n)?;
    Ok(Series::new(
        x[x.len() - n..]
            .iter()
            .zip(&y[y.len() - n..])
            .map(|(p, q)| op(*p, *q))
            .collect(),
    ))
}

fn register_arithmetic(e: &mut Engine, sh: &Arc<Shared>) {
    type Op = fn(f64, f64) -> f64;
    let ops: [(&str, Op); 4] = [
        ("+", |a, b| a + b),
        ("-", |a, b| a - b),
        ("*", |a, b| a * b),
        ("/", |a, b| a / b),
    ];
    for (name, op) in ops {
        let s = sh.clone();
        e.register_fn(name, move |a: Series, b: Series| zip(&s, &a, &b, op));
        let s = sh.clone();
        e.register_fn(name, move |a: Series, k: FLOAT| {
            zip(&s, &a, &Series::new(vec![k; a.len]), op)
        });
        let s = sh.clone();
        e.register_fn(name, move |a: Series, k: INT| {
            zip(&s, &a, &Series::new(vec![k as f64; a.len]), op)
        });
        let s = sh.clone();
        e.register_fn(name, move |k: FLOAT, a: Series| {
            zip(&s, &Series::new(vec![k; a.len]), &a, op)
        });
        let s = sh.clone();
        e.register_fn(name, move |k: INT, a: Series| {
            zip(&s, &Series::new(vec![k as f64; a.len]), &a, op)
        });
    }
}

fn bands(sh: &Shared, x: &Series, n: INT, k: FLOAT) -> Res<Map> {
    let n = period(n)?;
    let src = x.addr();
    let mid = sh.cached(
        Key {
            f: "sma",
            src,
            len: x.len,
            n: n as i64,
        },
        || KeepAlive::F(x.data.clone()),
        || series::sma(x.slice(), n),
    )?;
    let sd = sh.cached(
        Key {
            f: "stddev",
            src,
            len: x.len,
            n: n as i64,
        },
        || KeepAlive::F(x.data.clone()),
        || series::stddev(x.slice(), n),
    )?;
    sh.alloc(2 * x.len)?;
    let m = mid.slice();
    let d = sd.slice();
    let up = Series::new(m.iter().zip(d).map(|(a, b)| a + k * b).collect());
    let lo = Series::new(m.iter().zip(d).map(|(a, b)| a - k * b).collect());
    let mut out = Map::new();
    out.insert("upper".into(), Dynamic::from(up));
    out.insert("middle".into(), Dynamic::from(mid));
    out.insert("lower".into(), Dynamic::from(lo));
    Ok(out)
}

fn register_api(e: &mut Engine, sh: &Arc<Shared>) {
    // ---- series
    e.register_type_with_name::<Series>("Series")
        .register_indexer_get(|s: &mut Series, i: INT| series_at(s, i))
        .register_get("len", |s: &mut Series| s.len as INT)
        .register_fn("len", |s: &mut Series| s.len as INT)
        .register_fn("is_empty", |s: &mut Series| s.len == 0)
        .register_fn("last", |s: &mut Series| series_at(s, -1))
        // MQL-style shift: ago(0) = newest
        .register_fn("ago", |s: &mut Series, i: INT| {
            series_at(s, if i < 0 { INT::MAX } else { -1 - i })
        })
        .register_fn("to_array", |s: &mut Series| -> Res<Array> {
            if s.len > MAX_ARRAY {
                return Err(format!(
                    "series of {} values is larger than the array limit {MAX_ARRAY}",
                    s.len
                )
                .into());
            }
            Ok(s.slice()
                .iter()
                .map(|&v| {
                    if s.int {
                        Dynamic::from_int(v as INT)
                    } else {
                        Dynamic::from_float(v)
                    }
                })
                .collect())
        })
        .register_fn("to_string", |s: &mut Series| {
            format!("Series(len={})", s.len)
        })
        .register_fn("to_debug", |s: &mut Series| {
            format!("Series(len={})", s.len)
        });

    register_arithmetic(e, sh);
    register_indicator(e, sh, "sma", series::sma);
    register_indicator(e, sh, "ema", series::ema);
    register_indicator(e, sh, "rsi", series::rsi);
    register_indicator(e, sh, "highest", series::highest);
    register_indicator(e, sh, "lowest", series::lowest);
    register_indicator(e, sh, "stddev", series::stddev);
    let s = sh.clone();
    e.register_fn("bands", move |x: &mut Series, n: INT, k: FLOAT| {
        bands(&s, x, n, k)
    });
    let s = sh.clone();
    e.register_fn("bands", move |x: &mut Series, n: INT, k: INT| {
        bands(&s, x, n, k as FLOAT)
    });
    let s = sh.clone();
    e.register_fn("bands", move |x: Array, n: INT, k: FLOAT| -> Res<Map> {
        let v = numbers(&x)?;
        s.alloc(v.len())?;
        bands(&s, &Series::new(v), n, k)
    });

    // ---- time and price helpers (bar times are data, there is no clock)
    e.register_fn("hour", |t: INT| series::civil(t).3);
    e.register_fn("minute", |t: INT| series::civil(t).4);
    e.register_fn("weekday", |t: INT| series::civil(t).5);
    e.register_fn("date", |t: INT| {
        let (y, mo, d, h, mi, wd) = series::civil(t);
        let mut m = Map::new();
        for (k, v) in [
            ("year", y),
            ("month", mo),
            ("day", d),
            ("hour", h),
            ("minute", mi),
            ("weekday", wd),
        ] {
            m.insert(k.into(), Dynamic::from_int(v));
        }
        m
    });
    e.register_fn("normalize", |x: FLOAT, digits: INT| {
        let p = 10f64.powi(digits.clamp(0, 10) as i32);
        (x * p).round() / p
    });

    // ---- position
    e.register_type_with_name::<Pos>("Position")
        .register_get("side", |p: &mut Pos| {
            if p.p.side == Side::Buy { "buy" } else { "sell" }.to_string()
        })
        .register_get("dir", |p: &mut Pos| p.p.side.dir() as INT)
        .register_get("entry", |p: &mut Pos| p.p.entry)
        .register_get("sl", |p: &mut Pos| p.p.sl.unwrap_or(0.0))
        .register_get("tp", |p: &mut Pos| p.p.tp.unwrap_or(0.0))
        .register_get("profit", |p: &mut Pos| p.profit)
        .register_get("opened", |p: &mut Pos| {
            p.p.opened_ms.div_euclid(1000) as INT
        })
        .register_fn("to_string", |p: &mut Pos| format!("{:?}", p.p))
        .register_fn("to_debug", |p: &mut Pos| format!("{:?}", p.p));

    // ---- ctx
    e.register_type_with_name::<Ctx>("Ctx")
        .register_get("bars", |c: &mut Ctx| c.len as INT)
        .register_get("time", |c: &mut Ctx| Series {
            int: true,
            ..Series::view(&c.bars.time, c.start, c.len)
        })
        .register_get("open", |c: &mut Ctx| {
            Series::view(&c.bars.open, c.start, c.len)
        })
        .register_get("high", |c: &mut Ctx| {
            Series::view(&c.bars.high, c.start, c.len)
        })
        .register_get("low", |c: &mut Ctx| {
            Series::view(&c.bars.low, c.start, c.len)
        })
        .register_get("close", |c: &mut Ctx| {
            Series::view(&c.bars.close, c.start, c.len)
        })
        .register_get("volume", |c: &mut Ctx| {
            Series::view(&c.bars.volume, c.start, c.len)
        })
        .register_get("now", |c: &mut Ctx| c.now)
        .register_get("bid", |c: &mut Ctx| c.bid)
        .register_get("ask", |c: &mut Ctx| c.ask)
        .register_get("spread", |c: &mut Ctx| c.ask - c.bid)
        .register_get("equity", |c: &mut Ctx| c.equity)
        .register_get("can_open", |c: &mut Ctx| c.can_open)
        .register_get("flat", |c: &mut Ctx| c.pos.is_none())
        .register_get("position", |c: &mut Ctx| match &c.pos {
            None => Dynamic::UNIT,
            Some(p) => {
                let profit = match p.side {
                    Side::Buy => c.bid - p.entry,
                    Side::Sell => p.entry - c.ask,
                };
                Dynamic::from(Pos {
                    p: p.clone(),
                    profit,
                })
            }
        })
        .register_get("symbol", |c: &mut Ctx| c.sym.name.clone())
        .register_get("digits", |c: &mut Ctx| c.sym.digits as INT)
        .register_get("point", |c: &mut Ctx| c.sym.point)
        .register_get("timeframe", |c: &mut Ctx| c.tf.name().to_string())
        .register_get("inputs", |c: &mut Ctx| (*c.inputs).clone())
        .register_fn("input", |c: &mut Ctx, name: &str| -> Res<Dynamic> {
            c.inputs
                .get(name)
                .cloned()
                .ok_or_else(|| format!("unknown input {name:?}").into())
        })
        .register_get_set(
            "state",
            |c: &mut Ctx| c.state.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            |c: &mut Ctx, m: Map| *c.state.lock().unwrap_or_else(|e| e.into_inner()) = m,
        )
        .register_fn("to_string", |c: &mut Ctx| format!("Ctx(bars={})", c.len))
        .register_fn("to_debug", |c: &mut Ctx| format!("Ctx(bars={})", c.len));
    let s = sh.clone();
    e.register_fn("atr", move |c: &mut Ctx, n: INT| -> Res<Series> {
        let n = period(n)?;
        let raw = &c.bars.raw;
        let w = &raw[c.start.min(raw.len())..(c.start + c.len).min(raw.len())];
        let key = Key {
            f: "atr",
            src: w.as_ptr() as usize,
            len: w.len(),
            n: n as i64,
        };
        s.cached(key, || KeepAlive::B(raw.clone()), || series::atr(w, n))
    });
}

/// Plain data → JSON for persistence; anything else (series, ctx, functions, NaN) is refused.
pub(crate) fn to_json(v: &Dynamic, depth: usize) -> Result<serde_json::Value, String> {
    use serde_json::Value as J;
    if depth > 32 {
        return Err("nested too deeply".into());
    }
    if v.is_unit() {
        return Ok(J::Null);
    }
    if let Ok(b) = v.as_bool() {
        return Ok(J::Bool(b));
    }
    if let Ok(i) = v.as_int() {
        return Ok(J::from(i));
    }
    if let Ok(f) = v.as_float() {
        return serde_json::Number::from_f64(f)
            .map(J::Number)
            .ok_or_else(|| format!("{f} cannot be stored"));
    }
    if v.is_string() {
        return Ok(J::String(v.clone().into_string().unwrap_or_default()));
    }
    if v.is_array() {
        let a = v.read_lock::<Array>().ok_or("unreadable array")?;
        return a
            .iter()
            .map(|x| to_json(x, depth + 1))
            .collect::<Result<Vec<_>, _>>()
            .map(J::Array);
    }
    if v.is_map() {
        let m = v.read_lock::<Map>().ok_or("unreadable map")?;
        let mut o = serde_json::Map::new();
        for (k, x) in m.iter() {
            o.insert(k.to_string(), to_json(x, depth + 1)?);
        }
        return Ok(J::Object(o));
    }
    Err(format!(
        "a value of type {} cannot be stored",
        v.type_name()
    ))
}

pub(crate) fn from_json(v: &serde_json::Value, depth: usize) -> Result<Dynamic, String> {
    use serde_json::Value as J;
    if depth > 32 {
        return Err("nested too deeply".into());
    }
    Ok(match v {
        J::Null => Dynamic::UNIT,
        J::Bool(b) => Dynamic::from_bool(*b),
        J::Number(n) => match n.as_i64() {
            Some(i) => Dynamic::from_int(i),
            None => Dynamic::from_float(n.as_f64().ok_or("bad number")?),
        },
        J::String(s) => Dynamic::from(s.clone()),
        J::Array(a) => Dynamic::from_array(
            a.iter()
                .map(|x| from_json(x, depth + 1))
                .collect::<Result<_, _>>()?,
        ),
        J::Object(o) => {
            let mut m = Map::new();
            for (k, x) in o {
                m.insert(k.as_str().into(), from_json(x, depth + 1)?);
            }
            Dynamic::from_map(m)
        }
    })
}

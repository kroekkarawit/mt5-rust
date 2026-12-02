#![allow(dead_code)]
use mt5_script::*;

pub const HEAD: &str = r#"
fn meta() { #{ name: "t", version: "1", timeframe: "H1", symbols: ["XAUUSD"] } }
fn inputs() { [ #{ name: "n", type: "int", value: 14, min: 1, max: 100 } ] }
"#;

/// A script whose on_bar body is `body` (plus `extra` functions).
pub fn script(body: &str, extra: &str) -> String {
    format!("{HEAD}\nfn on_bar(ctx) {{\n{body}\n}}\n{extra}")
}

pub fn candles(n: usize) -> Vec<Candle> {
    let mut px = 2000.0;
    (0..n)
        .map(|i| {
            let o = px;
            let c = o + ((i * 7919) % 13) as f64 - 6.0;
            px = c;
            Candle {
                t: 1_767_225_600_000 + i as i64 * 3_600_000,
                o,
                h: o.max(c) + 1.0,
                l: o.min(c) - 1.0,
                c,
                v: 100.0,
            }
        })
        .collect()
}

pub fn sym() -> Symbol {
    Symbol {
        name: "XAUUSD".into(),
        digits: 2,
        point: 0.01,
    }
}

pub fn snap<'a>(bars: &'a Bars, position: Option<Position>) -> Snapshot<'a> {
    let px = 2000.0;
    Snapshot {
        bars,
        closed: bars.len(),
        now_ms: 1_767_225_600_000 + bars.len() as i64 * 3_600_000,
        bid: px,
        ask: px + 0.2,
        position,
        equity: 1000.0,
        can_open: true,
    }
}

/// Compile `body` as on_bar and run it once over 500 bars.
pub fn run(body: &str) -> Result<Decision, ScriptError> {
    run_with(&script(body, ""))
}

pub fn run_with(src: &str) -> Result<Decision, ScriptError> {
    let s = Script::compile(src)?;
    let mut ea = s.instantiate(&Default::default(), sym())?;
    let bars = Bars::new(&candles(500));
    ea.on_bar(&snap(&bars, None))
}

pub fn err(r: Result<Decision, ScriptError>) -> String {
    match r {
        Ok(d) => panic!("expected an error, got {d:?}"),
        Err(e) => e.to_string(),
    }
}

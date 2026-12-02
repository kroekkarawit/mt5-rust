//! Import check: a pass/fail checklist plus warnings, shown to the user before a script may run.

use std::time::Instant;

use serde::Serialize;

use crate::backtest::{self, Config, Data};
use crate::limits::MAX_SOURCE_BYTES;
use crate::script::{hidden_chars, parse, sha256_hex, InputSpec, Meta};
use crate::{Candle, Script, ScriptError, Timeframe};

#[derive(Debug, Clone, Serialize)]
pub struct CheckItem {
    pub name: &'static str,
    pub ok: bool,
    pub detail: String,
}

/// The smoke run: the script over synthetic random-walk bars with default inputs.
#[derive(Debug, Clone, Serialize)]
pub struct Smoke {
    pub bars: usize,
    pub on_bar_calls: usize,
    pub manage_calls: usize,
    pub entries: usize,
    pub trades: usize,
    pub errors: usize,
    pub millis: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    /// every item passed
    pub ok: bool,
    /// hex SHA-256 of the checked source: run only the file with this hash
    pub sha256: String,
    pub bytes: usize,
    pub items: Vec<CheckItem>,
    /// worth a look, not failures
    pub warnings: Vec<String>,
    pub meta: Option<Meta>,
    pub inputs: Vec<InputSpec>,
    pub smoke: Option<Smoke>,
}

/// Compile and check a script without trusting anything in it.
pub fn check(src: &str) -> Report {
    let mut r = Report {
        ok: false,
        sha256: sha256_hex(src),
        bytes: src.len(),
        items: vec![],
        warnings: vec![],
        meta: None,
        inputs: vec![],
        smoke: None,
    };
    let item = |r: &mut Report, name: &'static str, res: Result<String, String>| -> bool {
        let ok = res.is_ok();
        r.items.push(CheckItem {
            name,
            ok,
            detail: res.unwrap_or_else(|e| e),
        });
        ok
    };
    let size = if src.len() <= MAX_SOURCE_BYTES {
        Ok(format!("{} bytes", src.len()))
    } else {
        Err(format!(
            "{} bytes, the limit is {MAX_SOURCE_BYTES}",
            src.len()
        ))
    };
    if !item(&mut r, "size", size) {
        return r;
    }
    let plain = match hidden_chars(src) {
        None => Ok("no hidden or control characters".into()),
        Some((line, c)) => Err(format!("line {line}: hidden or control character U+{:04X} (text could read differently from how it runs)", c as u32)),
    };
    if !item(&mut r, "plain text", plain) {
        return r;
    }
    let parsed = parse(src).map(|(_, manage)| {
        if manage {
            "meta, inputs, on_bar, manage".to_string()
        } else {
            "meta, inputs, on_bar (no manage)".to_string()
        }
    });
    if !item(
        &mut r,
        "parses and has the required functions",
        parsed.map_err(|e| e.to_string()),
    ) {
        return r;
    }
    let script = match Script::compile(src) {
        Ok(s) => s,
        Err(e) => {
            let name = match &e {
                ScriptError::Runtime { func: "meta", .. } => "meta() runs",
                ScriptError::Runtime { .. } => "inputs() runs",
                ScriptError::Invalid(m) if m.starts_with("meta") => "meta valid",
                _ => "inputs valid",
            };
            item(&mut r, name, Err(e.to_string()));
            return r;
        }
    };
    let m = &script.meta;
    item(
        &mut r,
        "meta valid",
        Ok(format!(
            "{} {} on {}",
            m.name,
            m.version,
            m.timeframe.name()
        )),
    );
    item(
        &mut r,
        "inputs valid",
        Ok(format!(
            "{} inputs, defaults within range",
            script.inputs.len()
        )),
    );
    r.meta = Some(script.meta.clone());
    r.inputs = script.inputs.clone();
    warnings(src, &script, &mut r.warnings);

    let t0 = Instant::now();
    let (hist, m1) = synthetic(script.meta.timeframe, script.meta.history.clamp(100, 1_500));
    let smoke = Data::new(hist, m1, script.meta.timeframe)
        .map_err(ScriptError::Invalid)
        .and_then(|d| {
            let o = backtest::run(&script, &script.default_inputs(), &d, &Config::default())?;
            Ok((d.bars.len(), o))
        });
    match smoke {
        Err(e) => {
            item(&mut r, "smoke run", Err(e.to_string()));
        }
        Ok((bars, o)) => {
            let runtime: Vec<&String> = o
                .first_errors
                .iter()
                .filter(|e| e.starts_with("script error"))
                .collect();
            let rejected: Vec<&String> = o
                .first_errors
                .iter()
                .filter(|e| e.starts_with("rejected"))
                .collect();
            item(
                &mut r,
                "smoke run",
                if runtime.is_empty() {
                    Ok(format!(
                        "{} on_bar and {} manage calls over {bars} synthetic bars",
                        o.on_bar_calls, o.manage_calls
                    ))
                } else {
                    Err(format!(
                        "{} failed calls, first: {}",
                        runtime.len(),
                        runtime[0]
                    ))
                },
            );
            item(
                &mut r,
                "decisions well-formed",
                if rejected.is_empty() {
                    Ok(format!("{} entries, all valid", o.entries))
                } else {
                    Err(format!(
                        "{} rejected, first: {}",
                        rejected.len(),
                        rejected[0]
                    ))
                },
            );
            if o.entries == 0 {
                r.warnings.push("no entries in the smoke run on random data (fine if the strategy needs more history or a specific market)".into());
            }
            r.smoke = Some(Smoke {
                bars,
                on_bar_calls: o.on_bar_calls,
                manage_calls: o.manage_calls,
                entries: o.entries,
                trades: o.trades.len(),
                errors: o.errors,
                millis: t0.elapsed().as_millis() as u64,
            });
        }
    }
    r.ok = r.items.iter().all(|i| i.ok);
    r
}

fn warnings(src: &str, s: &Script, w: &mut Vec<String>) {
    let code: String = src
        .lines()
        .map(|l| l.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    let has = |pat: &str| code.contains(pat);
    if has("loop") || has("while") {
        w.push("uses `loop`/`while`: make sure they end (the sandbox stops a call after its operation limit)".into());
    }
    if has("Fn(") || has(".call(") || has("curry") {
        w.push("calls functions by name (`Fn`/`call`/`curry`): harder to review".into());
    }
    if let Some((i, _)) = src
        .lines()
        .enumerate()
        .find(|(_, l)| l.chars().count() > 300)
    {
        w.push(format!(
            "line {} is over 300 characters: possible obfuscation",
            i + 1
        ));
    }
    if code
        .split('"')
        .skip(1)
        .step_by(2)
        .any(|lit| lit.len() > 200)
    {
        w.push("a string literal is over 200 characters: possible hidden data".into());
    }
    if !code.is_ascii() {
        w.push("non-ASCII characters outside comments".into());
    }
    for i in &s.inputs {
        let n = i.name.as_str();
        if ["lot", "volume", "risk", "martingale", "multiplier", "money"]
            .iter()
            .any(|k| n.contains(k))
        {
            w.push(format!("input `{n}` looks like position sizing: scripts cannot set the volume, the host's lot settings apply"));
        }
        if code.matches(&format!("\"{n}\"")).count() + code.matches(&format!(".{n}")).count() < 2 {
            w.push(format!("input `{n}` is declared but never read"));
        }
    }
    if s.meta.symbols.is_empty() {
        w.push(
            "meta.symbols is empty: the script does not say which symbol it was made for".into(),
        );
    }
}

/// Deterministic random walk: `hist` closed bars of `tf`, then about 300 bars (at most 20 000
/// minutes) of M1 with regime changes, so trend and range logic both get exercised.
fn synthetic(tf: Timeframe, hist: usize) -> (Vec<Candle>, Vec<Candle>) {
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut rnd = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as f64 / (1u64 << 53) as f64 - 0.5
    };
    let start = 1_767_225_600_000i64; // 2026-01-01
    let step = tf.ms();
    let mut px = 2000.0;
    let mut h = Vec::with_capacity(hist);
    let scale = (tf.minutes() as f64).sqrt() * 0.4;
    let mut drift = 0.0;
    for i in 0..hist {
        if i % 50 == 0 {
            drift = rnd() * 0.6 * scale;
        }
        let o = px;
        let c = o + drift + rnd() * 2.0 * scale;
        let (hi, lo) = (
            o.max(c) + rnd().abs() * scale,
            o.min(c) - rnd().abs() * scale,
        );
        h.push(Candle {
            t: start + i as i64 * step,
            o,
            h: hi,
            l: lo,
            c,
            v: 100.0,
        });
        px = c;
    }
    let m1_start = start + hist as i64 * step;
    let n = (300 * tf.minutes()).min(20_000) as usize;
    let mut m1 = Vec::with_capacity(n);
    for i in 0..n {
        if i % 3000 == 0 {
            drift = rnd() * 0.08;
        }
        let o = px;
        let c = o + drift + rnd() * 0.8;
        m1.push(Candle {
            t: m1_start + i as i64 * 60_000,
            o,
            h: o.max(c) + rnd().abs() * 0.3,
            l: o.min(c) - rnd().abs() * 0.3,
            c,
            v: 10.0,
        });
        px = c;
    }
    (h, m1)
}

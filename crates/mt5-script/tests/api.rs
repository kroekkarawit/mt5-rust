//! Contract, input handling, decision validation and the ctx API.

mod common;
use common::*;
use mt5_script::*;
use serde_json::json;

const THREECANDLE: &str = include_str!("../../../examples/threecandle.eas");

#[test]
fn threecandle_passes_check() {
    let r = check(THREECANDLE);
    for i in &r.items {
        eprintln!(
            "[{}] {}: {}",
            if i.ok { "ok" } else { "FAIL" },
            i.name,
            i.detail
        );
    }
    eprintln!("warnings: {:?}\nsmoke: {:?}", r.warnings, r.smoke);
    assert!(r.ok);
    assert_eq!(r.sha256.len(), 64);
    let m = r.meta.unwrap();
    assert_eq!(
        (m.name.as_str(), m.timeframe, m.history),
        ("ThreeCandle Script", Timeframe::H1, 10000)
    );
    assert_eq!(r.inputs.len(), 11);
    assert_eq!(r.inputs[0].name, "use_ema"); // declaration order is kept
    assert!(serde_json::to_string(&r.inputs)
        .unwrap()
        .contains(r#""type":"float""#));
}

#[test]
fn contract_errors() {
    let cases = [
        (
            script("", "").replace("fn inputs()", "fn inputz()"),
            "missing required function `fn inputs()`",
        ),
        (script("", "").replace("\"H1\"", "\"H2\""), "not one of M1"),
        (
            script("", "").replace("version: \"1\"", "version: 1"),
            "meta.version must be a string",
        ),
        (
            script("", "").replace("name: \"t\",", "name: \"t\", colour: 1,"),
            "unknown key `colour`",
        ),
        (
            script("", "").replace("value: 14", "value: 140"),
            "within min..max",
        ),
        (
            script("", "").replace("type: \"int\"", "type: \"text\""),
            "is not int, float, bool or enum",
        ),
        (
            script("", "fn manage(a, b) { }"),
            "`manage` must take exactly one parameter",
        ),
        (
            script("", "").replace("name: \"n\"", "name: \"Bad Name\""),
            "lower_snake_case",
        ),
        (script("let x = y;", ""), "syntax"), // strict variables: typos fail at import
    ];
    for (src, want) in cases {
        let e = Script::compile(&src)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(e.contains(want), "want {want:?}, got {e:?}");
        assert!(!check(&src).ok);
    }
}

#[test]
fn inputs_resolve_and_validate() {
    let s = Script::compile(&script("ctx.input(\"n\")", "")).unwrap();
    assert_eq!(
        s.default_inputs(),
        json!({ "n": 14 }).as_object().unwrap().clone()
    );
    let ea = s
        .instantiate(json!({ "n": 20 }).as_object().unwrap(), sym())
        .unwrap();
    assert_eq!(ea.inputs()["n"], 20);
    for bad in [
        json!({ "n": 0 }),
        json!({ "n": 1.5 }),
        json!({ "n": "x" }),
        json!({ "m": 1 }),
    ] {
        assert!(
            matches!(
                s.instantiate(bad.as_object().unwrap(), sym()),
                Err(ScriptError::Inputs(_))
            ),
            "{bad}"
        );
    }
}

#[test]
fn decisions_are_validated() {
    let ok = |b: &str| run(b).unwrap();
    assert_eq!(ok("()"), Decision::None);
    assert_eq!(
        ok("#{ action: \"buy\", sl: ctx.ask - 5.0, tp: ctx.ask + 10 }"),
        Decision::Open {
            side: Side::Buy,
            sl: 1995.2,
            tp: Some(2010.2)
        }
    );
    assert_eq!(
        ok("#{ action: \"sell\", sl: ctx.bid + 5.0 }"),
        Decision::Open {
            side: Side::Sell,
            sl: 2005.0,
            tp: None
        }
    );
    assert_eq!(ok("#{ action: \"close\" }"), Decision::None); // flat: ignored
    for (b, want) in [
        ("#{ action: \"buy\" }", "needs `sl`"),
        ("#{ action: \"buy\", sl: ctx.ask + 1.0 }", "wrong side"),
        ("#{ action: \"sell\", sl: ctx.bid - 1.0 }", "wrong side"),
        ("#{ action: \"buy\", sl: 1990.0, tp: 1999.0 }", "wrong side"),
        (
            "#{ action: \"buy\", sl: 1990.0, lots: 5.0 }",
            "unknown key `lots`",
        ),
        ("#{ action: \"buy\", sl: 0.0 / 0.0 }", "positive finite"),
        ("#{ action: \"buy\", sl: -1.0 }", "positive finite"),
        ("#{ action: \"hold\" }", "unknown action"),
        ("#{ sl: 1.0 }", "needs `action`"),
        ("#{ action: \"modify\", sl: 1990.0 }", "without a position"),
        ("42", "found i64"),
    ] {
        let e = err(run(b));
        assert!(e.contains(want), "{b}: {e}");
    }
}

#[test]
fn entry_rules_and_manage() {
    let src = script("#{ action: \"buy\", sl: ctx.ask - 5.0, note: \"go\" }", "fn manage(ctx) { if ctx.position.profit > 1.0 { #{ action: \"modify\", sl: ctx.bid - 0.5 } } else { #{ action: \"buy\", sl: 1.0 } } }");
    let s = Script::compile(&src).unwrap();
    assert!(s.has_manage);
    let mut ea = s.instantiate(&Default::default(), sym()).unwrap();
    let bars = Bars::new(&candles(100));
    let mut sn = snap(&bars, None);
    assert!(matches!(ea.on_bar(&sn).unwrap(), Decision::Open { .. }));
    assert!(ea.take_logs()[0].contains("go"));
    // same bar again: refused
    assert!(err(ea.on_bar(&sn)).contains("second entry"));
    // host not taking entries: ignored with a log line
    let more = Bars::new(&candles(101));
    sn = Snapshot {
        can_open: false,
        ..snap(&more, None)
    };
    assert_eq!(ea.on_bar(&sn).unwrap(), Decision::None);
    assert!(ea.take_logs().iter().any(|l| l.contains("ignored")));
    // manage: modify allowed, entries not; never called when flat
    let pos = Position {
        side: Side::Buy,
        entry: 1990.0,
        sl: Some(1985.0),
        tp: None,
        opened_ms: 0,
    };
    assert_eq!(
        ea.manage(&snap(&bars, Some(pos.clone()))).unwrap(),
        Decision::Modify {
            sl: Some(1999.5),
            tp: None
        }
    );
    let losing = Position {
        entry: 2010.0,
        sl: Some(1990.0),
        ..pos.clone()
    };
    assert!(err(ea.manage(&snap(&bars, Some(losing)))).contains("only be returned from on_bar"));
    assert_eq!(ea.manage(&snap(&bars, None)).unwrap(), Decision::None);
    // an entry while a position is open is a script bug
    let more2 = Bars::new(&candles(102));
    assert!(err(ea.on_bar(&snap(&more2, Some(pos)))).contains("one position at a time"));
}

#[test]
fn ctx_api() {
    let body = r#"
        let p = ctx.position;
        let st = ctx.state;
        st.chained_ok = true;
        ctx.state = st;
        ctx.state.direct = 7;   // property chains write back too
        let e = ema(ctx.close, 10);
        let a = ctx.atr(14);
        let bb = bands(ctx.close, 20, 2);
        #{ action: "buy", sl: ctx.ask - 5.0, note: `${ctx.bars}|${ctx.close[-1]}|${ctx.close.ago(0)}|${e[-1]}|${a[-1]}|${p == ()}|${ctx.flat}|${ctx.symbol}|${ctx.digits}|${ctx.timeframe}|${ctx.time[-1]}|${hour(ctx.time[-1])}|${bb.middle[-1] == sma(ctx.close, 20)[-1]}|${ctx.input("n")}|${type_of(ctx.time[0])}` }
    "#;
    let s = Script::compile(&script(body, "")).unwrap();
    let mut ea = s.instantiate(&Default::default(), sym()).unwrap();
    let c = candles(700);
    let bars = Bars::new(&c);
    // 600 closed of 700 given: the rest must stay invisible; the window is meta.history = 500
    let sn = Snapshot {
        closed: 600,
        ..snap(&bars, None)
    };
    ea.on_bar(&sn).unwrap();
    let log = ea.take_logs().pop().unwrap();
    let f: Vec<&str> = log.split(": ").last().unwrap().split('|').collect();
    let w = &c[100..600];
    let closes: Vec<f64> = w.iter().map(|x| x.c).collect();
    let raw: Vec<mt5_ea::Bar> = w
        .iter()
        .map(|x| mt5_ea::Bar {
            t: x.t,
            o: x.o,
            h: x.h,
            l: x.l,
            c: x.c,
        })
        .collect();
    assert_eq!(f[0], "500");
    assert_eq!(f[1].parse::<f64>().unwrap(), c[599].c);
    assert_eq!(f[2], f[1]);
    assert_eq!(
        f[3].parse::<f64>().unwrap(),
        *mt5_ea::ema(&closes, 10).last().unwrap()
    );
    assert_eq!(
        f[4].parse::<f64>().unwrap(),
        *mt5_ea::atr(&raw, 14).last().unwrap()
    );
    assert_eq!(&f[5..10], &["true", "true", "XAUUSD", "2", "H1"]);
    assert_eq!(f[10].parse::<i64>().unwrap(), c[599].t / 1000);
    assert_eq!(f[12], "true");
    assert_eq!(f[13], "14");
    assert_eq!(f[14], "i64");
    assert_eq!(ea.state(), json!({ "chained_ok": true, "direct": 7 }));
}

#[test]
fn position_fields() {
    let body = r#"let p = ctx.position; print(`${p.side} ${p.dir} ${p.entry} ${p.sl} ${p.tp} ${p.profit} ${p.opened}`);"#;
    let s = Script::compile(&script(body, "")).unwrap();
    let mut ea = s.instantiate(&Default::default(), sym()).unwrap();
    let bars = Bars::new(&candles(50));
    let pos = Position {
        side: Side::Sell,
        entry: 2001.0,
        sl: Some(2010.0),
        tp: None,
        opened_ms: 1_000_000,
    };
    ea.on_bar(&snap(&bars, Some(pos))).unwrap();
    // profit of a sell is measured at the ask (2000.2)
    assert_eq!(
        ea.take_logs(),
        vec![format!(
            "sell -1 2001.0 2010.0 0.0 {:?} 1000",
            2001.0 - 2000.2
        )]
    );
}

#[test]
fn series_arithmetic() {
    let body = r#"
        let c = ctx.close;
        let macd = ema(c, 12) - ema(c, 26);
        let sig = sma(macd, 9);
        let k = (c - lowest(ctx.low, 14)) / (highest(ctx.high, 14) - lowest(ctx.low, 14)) * 100.0;
        let short = c - ema(c, 3).to_array();
        print(`${macd.len} ${sig[-1]} ${k[-1]} ${(2 * c)[-1] == 2.0 * c[-1]} ${(c + 1)[0] == c[0] + 1.0}`);
    "#;
    let r = run(body);
    assert!(err(r).contains("Function not found: - (Series, array)")); // only series and numbers mix
    let body = body.replace("let short = c - ema(c, 3).to_array();", "");
    let s = Script::compile(&script(&body, "")).unwrap();
    let mut ea = s.instantiate(&Default::default(), sym()).unwrap();
    let c = candles(100);
    let bars = Bars::new(&c);
    ea.on_bar(&snap(&bars, None)).unwrap();
    let log = ea.take_logs().pop().unwrap();
    let f: Vec<&str> = log.split(' ').collect();
    let closes: Vec<f64> = c.iter().map(|x| x.c).collect();
    let macd: Vec<f64> = mt5_ea::ema(&closes, 12)
        .iter()
        .zip(mt5_ea::ema(&closes, 26))
        .map(|(a, b)| a - b)
        .collect();
    assert_eq!(f[0], "100");
    assert_eq!(
        f[1].parse::<f64>().unwrap(),
        *mt5_script::series::sma(&macd, 9).last().unwrap()
    );
    let k: f64 = f[2].parse().unwrap();
    assert!((0.0..=100.0).contains(&k));
    assert_eq!(&f[3..], &["true", "true"]);
}

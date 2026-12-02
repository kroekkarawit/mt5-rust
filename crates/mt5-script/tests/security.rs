//! Every sandbox limit, and that hostile input errors instead of hanging, panicking or
//! reaching anything outside the API.

mod common;
use common::*;
use mt5_script::limits::*;
use mt5_script::*;
use std::time::{Duration, Instant};

// operations in release builds; the wall clock can come first in slow debug builds
fn limit_hit(e: &str) -> bool {
    e.contains("Too many operations") || e.contains("time limit")
}

fn quick<T>(f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let r = f();
    assert!(
        t.elapsed() < Duration::from_secs(10),
        "took {:?}",
        t.elapsed()
    );
    r
}

#[test]
fn infinite_loops_abort() {
    for body in [
        "loop { }",
        "while true { }",
        "let i = 0; loop { i += 1; }",
        "for i in 0..9223372036854775807 { }",
    ] {
        let e = quick(|| err(run(body)));
        assert!(limit_hit(&e), "{body}: {e}");
    }
    // the operation budget also covers callbacks run by native functions
    let e = quick(|| {
        err(run(
            "let a = []; a.pad(4000, 1); loop { a.sort(|x, y| x - y); }",
        ))
    });
    assert!(limit_hit(&e), "{e}");
}

#[test]
fn memory_limits() {
    let cases = [
        ("let a = []; loop { a.push(1); }", "Size of array"),
        ("let a = []; a.pad(100000000, 0);", "Size of array"),
        // nested arrays count toward one total
        (
            "let a = []; for i in 0..100 { let b = []; b.pad(100, 0); a.push(b); }",
            "Size of array",
        ),
        ("let s = \"x\"; loop { s += s; }", "Length of string"),
        ("let s = \"\"; s.pad(100000000, \"x\");", "Length of string"),
        // Rhai checks a map when it is next used, not on every insert; growth in between is
        // bounded by the operation limit (measured: < 20 MB peak)
        (
            "let m = #{}; for i in 0..2000 { m[`k${i}`] = i; } m.len()",
            "Size of object map",
        ),
    ];
    for (body, want) in cases {
        let e = quick(|| err(run(body)));
        assert!(e.contains(want) || limit_hit(&e), "{body}: {e}");
    }
}

#[test]
fn series_to_array_respects_array_limit() {
    let src = script("ctx.close.to_array().len()", "").replace(
        "symbols: [\"XAUUSD\"]",
        "symbols: [\"XAUUSD\"], history: 20000",
    );
    let s = Script::compile(&src).unwrap();
    let mut ea = s.instantiate(&Default::default(), sym()).unwrap();
    let bars = Bars::new(&candles(MAX_ARRAY + 1));
    let e = ea.on_bar(&snap(&bars, None)).unwrap_err().to_string();
    assert!(e.contains("array limit"), "{e}");
}

#[test]
fn series_allocation_budget() {
    // indicator results live outside Rhai's size checks: 10 000 EMAs over 500 bars > budget
    let e = quick(|| err(run("for i in 1..10000 { let x = ema(ctx.close, i); }")));
    assert!(e.contains("series memory limit"), "{e}");
    const { assert!(500 * 10_000 > MAX_SERIES_VALUES) };
}

#[test]
fn recursion_and_nesting() {
    let e = quick(|| err(run_with(&script("f(0)", "fn f(x) { f(x + 1) }"))));
    assert!(e.contains("Stack overflow") || e.contains("call"), "{e}");
    // deep nesting is refused by the parser, without overflowing the Rust stack
    let deep = format!("let x = {}1{};", "(".repeat(5000), ")".repeat(5000));
    let e = quick(|| err(run(&deep)));
    assert!(e.contains("syntax"), "{e}");
    let deep_blocks = format!("{}{}", "if true { ".repeat(3000), "}".repeat(3000));
    let e = quick(|| err(run(&deep_blocks)));
    assert!(e.contains("syntax"), "{e}");
}

#[test]
fn no_import_eval_or_outside_access() {
    for (src, want) in [
        (
            format!("import \"std\" as s;\n{}", script("", "")),
            "syntax",
        ),
        (script("eval(\"1 + 1\")", ""), "syntax"),
        (script("let f = Fn(\"eval\"); f.call(\"1\")", ""), ""),
    ] {
        let e = err(run_with(&src));
        assert!(e.contains(want), "{src}: {e}");
    }
    // functions of the full standard library that are deliberately absent
    for call in [
        "sleep(10)",
        "sleep(1.0)",
        "exit()",
        "timestamp()",
        "parse_json(\"{}\")",
        "get_fn_metadata_list()",
        "open_file(\"/etc/passwd\")",
        "system(\"ls\")",
        "blob(10)",
    ] {
        let e = quick(|| err(run(call)));
        assert!(e.contains("Function not found"), "{call}: {e}");
    }
    // host data is read-only
    for body in ["ctx.bars = 5;", "ctx.bid = 1.0;", "ctx.close[0] = 1.0;"] {
        assert!(run(body).is_err(), "{body}");
    }
}

#[test]
fn top_level_code_never_runs() {
    let src = format!("print(\"side effect\");\n{}", script("", ""));
    let e = Script::compile(&src)
        .err()
        .expect("must be rejected")
        .to_string();
    assert!(e.contains("top level"), "{e}");
    let src = format!("let x = 1;\n{}", script("", ""));
    assert!(Script::compile(&src).is_err());
    let src = format!("const X = 1;\n{}", script("", ""));
    assert!(Script::compile(&src).is_err());
}

#[test]
fn source_size_and_hidden_characters() {
    let big = format!("{}\n// {}", script("", ""), "x".repeat(MAX_SOURCE_BYTES));
    assert!(err(run_with(&big)).contains("limit"));
    assert!(!check(&big).ok);
    // Trojan Source: a right-to-left override inside a comment
    let bidi = script(
        "// harmless \u{202E} } if true { return #{ action: \"buy\", sl: 1.0 }; } {",
        "",
    );
    assert!(err(run_with(&bidi)).contains("U+202E"));
    let r = check(&bidi);
    assert!(!r.ok && r.items.iter().any(|i| i.name == "plain text" && !i.ok));
}

#[test]
fn print_goes_to_capped_log() {
    let s = Script::compile(&script(
        "for i in 0..1000 { print(`line ${i}`); } debug(\"d\");",
        "",
    ))
    .unwrap();
    let mut ea = s.instantiate(&Default::default(), sym()).unwrap();
    let bars = Bars::new(&candles(50));
    ea.on_bar(&snap(&bars, None)).unwrap();
    let logs = ea.take_logs();
    assert_eq!(logs.len(), MAX_LOG_LINES);
    assert!(logs.last().unwrap().contains("[debug"));
    assert!(ea.take_logs().is_empty());
    let s = Script::compile(&script("let s = \"x\"; s.pad(10000, \"y\"); print(s);", "")).unwrap();
    let mut ea = s.instantiate(&Default::default(), sym()).unwrap();
    ea.on_bar(&snap(&bars, None)).unwrap();
    assert_eq!(ea.take_logs()[0].chars().count(), MAX_LOG_LINE);
}

#[test]
fn bad_arguments_to_host_functions_error_without_panic() {
    let bodies = [
        "ema(ctx.close, 0)",
        "ema(ctx.close, -5)",
        "sma(ctx.close, 9223372036854775807)",
        "rsi([1, \"a\"], 3)",
        "highest([], -1)",
        "ctx.atr(0)",
        "ctx.close[100000]",
        "ctx.close[-100000]",
        "ctx.close[-9223372036854775808]",
        "ctx.close.ago(-1)",
        "ctx.close.ago(9223372036854775807)",
        "ctx.input(\"nope\")",
        "ctx.input(5)",
        "bands(ctx.close, 0, 2.0)",
        "9223372036854775807 + 1",
        "1 / 0",
        "ctx.state = 5;",
        "let p = ctx.position; p.entry",
    ];
    for b in bodies {
        let r = std::panic::catch_unwind(|| run(b));
        assert!(matches!(r, Ok(Err(_))), "{b}: {r:?}");
    }
    // edge values that are valid compute something finite or NaN, never panic
    for b in [
        "let x = sma([], 3); x.len",
        "highest(ctx.close, 100000)[-1]",
        "hour(-9223372036854775808)",
        "date(9223372036854775807)",
        "normalize(1.25, -100)",
        "stddev([1.0], 1)[0]",
    ] {
        let r = std::panic::catch_unwind(|| run(&format!("{b};\n()")));
        assert!(matches!(r, Ok(Ok(_))), "{b}: {r:?}");
    }
}

#[test]
fn state_limits_and_rollback() {
    let src = script(
        r#"let st = ctx.state; st.n = (st.n ?? 0) + 1; ctx.state = st;
           if st.n == 2 { let s = ctx.state; s.big = []; s.big.pad(4000, 1.2345678901234567); ctx.state = s; }
           if st.n == 3 { let s = ctx.state; s.bad = ctx.close; ctx.state = s; }"#,
        "",
    );
    let s = Script::compile(&src).unwrap();
    let mut ea = s.instantiate(&Default::default(), sym()).unwrap();
    let bars = Bars::new(&candles(50));
    ea.on_bar(&snap(&bars, None)).unwrap();
    assert_eq!(ea.state(), serde_json::json!({ "n": 1 }));
    // second call: n = 2 plus ~150 KB of numbers → over the cap → error and rolled back
    let e = ea.on_bar(&snap(&bars, None)).unwrap_err().to_string();
    assert!(e.contains("state is"), "{e}");
    assert_eq!(ea.state(), serde_json::json!({ "n": 1 }));
    assert!(ea.on_bar(&snap(&bars, None)).is_err());
    // restoring state is checked too
    assert!(ea.set_state(&serde_json::json!({ "n": 2 })).is_ok());
    let e = ea.on_bar(&snap(&bars, None)).unwrap_err().to_string();
    assert!(e.contains("cannot be stored"), "{e}");
    assert_eq!(ea.state(), serde_json::json!({ "n": 2 }));
    assert!(ea.set_state(&serde_json::json!([1])).is_err());
    assert!(ea
        .set_state(&serde_json::json!({ "x": "y".repeat(MAX_STATE_BYTES) }))
        .is_err());
}

#[test]
fn instances_are_isolated() {
    let src = script(
        "let st = ctx.state; st.n = (st.n ?? 0) + 1; ctx.state = st;",
        "",
    );
    let s = Script::compile(&src).unwrap();
    let (mut a, b) = (
        s.instantiate(&Default::default(), sym()).unwrap(),
        s.instantiate(&Default::default(), sym()).unwrap(),
    );
    let bars = Bars::new(&candles(50));
    a.on_bar(&snap(&bars, None)).unwrap();
    assert_eq!(a.state(), serde_json::json!({ "n": 1 }));
    assert_eq!(b.state(), serde_json::json!({}));
}

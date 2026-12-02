//! The EAS port of ThreeCandle (`examples/threecandle.eas`) must trade exactly like the
//! built-in Rust EA in the same backtest model. Needs real data, not committed:
//! `EAS_PARITY_DATA=/dir/with/{m1.json,h1.json} cargo test -p mt5-script --test parity -- --nocapture`
//! (skipped when unset or missing). Both paths are compared.

use mt5_ea::backtest as rs;
use mt5_ea::threecandle::Params;
use mt5_script::backtest::{self as es, parse_candles, Path};
use mt5_script::{Candle, Script, Timeframe};

const SRC: &str = include_str!("../../../examples/threecandle.eas");
const HOUR: i64 = 3_600_000;

fn load() -> Option<(Vec<Candle>, Vec<Candle>)> {
    let dir = std::path::PathBuf::from(std::env::var_os("EAS_PARITY_DATA")?);
    let (m1, h1) = (
        std::fs::read_to_string(dir.join("m1.json")).ok()?,
        std::fs::read_to_string(dir.join("h1.json")).ok()?,
    );
    let mut m1 = parse_candles(&m1).expect("m1.json");
    m1.sort_by_key(|b| b.t);
    m1.dedup_by_key(|b| b.t);
    // only finished hours, like `mt5 ea backtest`
    let last = m1.last()?.t;
    if last.rem_euclid(HOUR) != 59 * 60_000 {
        let open_hour = last.div_euclid(HOUR) * HOUR;
        m1.retain(|b| b.t < open_hour);
    }
    Some((parse_candles(&h1).expect("h1.json"), m1))
}

fn bar(c: &Candle) -> mt5_ea::Bar {
    mt5_ea::Bar {
        t: c.t,
        o: c.o,
        h: c.h,
        l: c.l,
        c: c.c,
    }
}

#[test]
fn threecandle_script_matches_rust() {
    let Some((h1, m1)) = load() else {
        eprintln!("skipped: set EAS_PARITY_DATA to a directory with m1.json and h1.json");
        return;
    };
    let script = Script::compile(SRC).expect("compile");
    let rd = rs::Data::with_history(
        h1.iter().map(bar).collect(),
        m1.iter().map(bar).collect(),
        false,
    )
    .unwrap();
    let sd = es::Data::new(h1.clone(), m1.clone(), Timeframe::H1).unwrap();
    assert_eq!(rd.h1.len(), sd.bars.len());
    for (path, rpath) in [(Path::Olhc, rs::Path::Olhc), (Path::Ohlc, rs::Path::Ohlc)] {
        let rt = rs::run(
            &rd,
            &Params::default(),
            &rs::Config {
                path: rpath,
                cost: 0.2,
                session: false,
            },
        );
        let t0 = std::time::Instant::now();
        let out = es::run(
            &script,
            &Default::default(),
            &sd,
            &es::Config {
                path,
                cost: 0.2,
                ..Default::default()
            },
        )
        .unwrap();
        let ms = t0.elapsed().as_millis();
        let st = &out.trades;
        let (rr, sr): (f64, f64) = (rt.iter().map(|t| t.r).sum(), st.iter().map(|t| t.r).sum());
        let (rp, sp): (f64, f64) = (
            rt.iter().map(|t| t.per).sum(),
            st.iter().map(|t| t.per).sum(),
        );
        eprintln!("{path:?}: rust {} trades, {rr:.2} R, {rp:+.1}/0.01 lot | script {} trades, {sr:.2} R, {sp:+.1}/0.01 lot ({} on_bar, {} manage calls, {ms} ms, {} errors)", rt.len(), st.len(), out.on_bar_calls, out.manage_calls, out.errors);
        assert_eq!(out.errors, 0, "{:?}", out.first_errors);
        for (i, (a, b)) in rt.iter().zip(st).enumerate() {
            let same = a.t == b.t
                && a.t1 == b.t1
                && a.side == b.side
                && a.entry == b.entry
                && a.sl0 == b.sl0
                && a.exit == b.exit
                && a.why == b.why;
            assert!(same, "trade {i} differs:\n rust   {a:?}\n script {b:?}");
        }
        assert_eq!(rt.len(), st.len());
        assert!((rr - sr).abs() < 1e-9);
    }
}

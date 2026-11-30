//! cargo run --release -p mt5-ea --example bt -- <m1.json> [olhc|ohlc]  → trades + summary as JSON
use mt5_ea::backtest::{parse_m1, run, summary, Config, Data, Path};
use mt5_ea::threecandle::Params;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let m1 = parse_m1(&std::fs::read_to_string(&a[1]).unwrap()).unwrap();
    let path = if a.get(2).map(String::as_str) == Some("ohlc") { Path::Ohlc } else { Path::Olhc };
    let d = Data::new(m1, true).unwrap();
    let t = run(&d, &Params::default(), &Config { path, ..Config::default() });
    println!("{}", serde_json::json!({ "summary": summary(&d, &t), "trades": t }));
}

//! EAS ("EA Script", `.eas`): expert advisors as small sandboxed [Rhai](https://rhai.rs)
//! scripts, so EAs can be shared without the app running arbitrary code. The format is
//! specified for script authors (and the AI that converts `.mq5` files) in `docs/eas.md`.
//!
//! A script only computes: it sees closed bars, its inputs, its position and a small persistent
//! `state` map, and returns a decision map. It has no file, network, process, clock or module
//! access, never chooses the lot size, and every call runs under operation, time, memory and
//! depth limits ([`limits`]). Decisions are validated here before a runner may act on them.
//!
//! # Runner API
//!
//! ```no_run
//! use mt5_script::*;
//! # fn demo(src: &str, candles: Vec<Candle>, saved_state: serde_json::Value) -> Result<(), ScriptError> {
//! // import: show the checklist, pin the reviewed file by hash
//! let report = check(src);
//! assert!(report.ok, "{:?}", report.items);
//!
//! // compile once (meta + input schema are read here), instantiate with the user's settings
//! let script = Script::compile(src)?;
//! let symbol = Symbol { name: "XAUUSD".into(), digits: 2, point: 0.01 };
//! let mut ea = script.instantiate(&serde_json::Map::new(), symbol)?;
//! ea.set_state(&saved_state)?;
//!
//! // once per closed bar of `script.meta.timeframe`, at the first tick of the next bar
//! let bars = Bars::new(&candles); // closed bars only, oldest first
//! let snap = Snapshot { bars: &bars, closed: bars.len(), now_ms: 0, bid: 1.0, ask: 1.1, position: None, equity: 1000.0, can_open: true };
//! match ea.on_bar(&snap)? {
//!     Decision::Open { side, sl, tp } => { /* host picks the volume, sends the order */ }
//!     Decision::Close | Decision::Modify { .. } | Decision::None => {}
//! }
//! // on every tick while a position is open (only Modify / Close / None come back)
//! if ea.has_manage() { let _ = ea.manage(&snap)?; }
//! let _persist = ea.state();     // JSON, at most `limits::MAX_STATE_BYTES`
//! let _lines = ea.take_logs();   // the script's print/debug output and ignored decisions
//! # Ok(()) }
//! ```
//!
//! [`backtest::run`] replays a script over M1 data with the same model as
//! `mt5_ea::backtest` and calls the instance exactly like a live runner would.

pub mod backtest;
mod check;
mod engine;
mod script;
pub mod series;

use serde::{Deserialize, Serialize};

pub use check::{check, CheckItem, Report, Smoke};
pub use script::{
    Decision, InputKind, InputSpec, Instance, Meta, Position, Script, Side, Snapshot, Symbol,
};
pub use series::Bars;

/// Sandbox limits. A script that hits one gets an error for that call; it never hangs or
/// exhausts the host.
pub mod limits {
    /// Source file size.
    pub const MAX_SOURCE_BYTES: usize = 256 * 1024;
    /// Rhai operations per call (`on_bar`, `manage`, `meta`, `inputs`): well under a second.
    pub const MAX_OPERATIONS: u64 = 2_000_000;
    /// Wall-clock budget per call, checked between operations.
    pub const MAX_CALL_MS: u64 = 2_000;
    /// Nested function calls (script recursion).
    pub const MAX_CALL_LEVELS: usize = 12;
    /// Expression nesting at global level / inside functions (also bounds the parser).
    pub const MAX_EXPR_DEPTH: usize = 64;
    pub const MAX_FN_EXPR_DEPTH: usize = 32;
    /// Total characters of strings in one value.
    pub const MAX_STRING: usize = 16 * 1024;
    /// Total elements of arrays in one value (nested arrays count).
    pub const MAX_ARRAY: usize = 4_096;
    /// Total properties of maps in one value.
    pub const MAX_MAP: usize = 1_000;
    /// Variables in one scope, and script functions.
    pub const MAX_VARIABLES: usize = 64;
    pub const MAX_FUNCTIONS: usize = 256;
    /// Numbers indicator helpers may allocate per call (≈ 32 MB): series live outside Rhai's
    /// own size checks, so they get their own budget.
    pub const MAX_SERIES_VALUES: usize = 4_000_000;
    /// Persistent `state` as JSON.
    pub const MAX_STATE_BYTES: usize = 64 * 1024;
    /// Log lines kept until [`take_logs`](crate::Instance::take_logs), and characters per line.
    pub const MAX_LOG_LINES: usize = 200;
    pub const MAX_LOG_LINE: usize = 500;
    /// Inputs per script; largest indicator period.
    pub const MAX_INPUTS: usize = 64;
    pub const MAX_PERIOD: i64 = 100_000;
}

/// Bars a script can see at once (older ones are dropped by [`Bars::new`]).
pub const MAX_BARS: usize = 50_000;

/// One OHLCV bar; `t` = open time in unix ms (broker clock), `v` = tick volume (0 if unknown).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Candle {
    pub t: i64,
    pub o: f64,
    pub h: f64,
    pub l: f64,
    pub c: f64,
    #[serde(default)]
    pub v: f64,
}

impl From<mt5_ea::Bar> for Candle {
    fn from(b: mt5_ea::Bar) -> Candle {
        Candle {
            t: b.t,
            o: b.o,
            h: b.h,
            l: b.l,
            c: b.c,
            v: 0.0,
        }
    }
}

/// Timeframes a script may declare in `meta().timeframe`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Timeframe {
    M1,
    M5,
    M15,
    M30,
    H1,
    H4,
    D1,
}

impl Timeframe {
    pub const ALL: [Timeframe; 7] = [
        Timeframe::M1,
        Timeframe::M5,
        Timeframe::M15,
        Timeframe::M30,
        Timeframe::H1,
        Timeframe::H4,
        Timeframe::D1,
    ];

    pub fn minutes(self) -> i64 {
        match self {
            Timeframe::M1 => 1,
            Timeframe::M5 => 5,
            Timeframe::M15 => 15,
            Timeframe::M30 => 30,
            Timeframe::H1 => 60,
            Timeframe::H4 => 240,
            Timeframe::D1 => 1440,
        }
    }

    pub fn ms(self) -> i64 {
        self.minutes() * 60_000
    }

    pub fn name(self) -> &'static str {
        match self {
            Timeframe::M1 => "M1",
            Timeframe::M5 => "M5",
            Timeframe::M15 => "M15",
            Timeframe::M30 => "M30",
            Timeframe::H1 => "H1",
            Timeframe::H4 => "H4",
            Timeframe::D1 => "D1",
        }
    }

    pub fn parse(s: &str) -> Option<Timeframe> {
        Timeframe::ALL
            .into_iter()
            .find(|t| t.name().eq_ignore_ascii_case(s))
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ScriptError {
    /// The file is not a valid EAS script (syntax, size, contract, meta or inputs).
    #[error("invalid script: {0}")]
    Invalid(String),
    /// Input values do not fit the script's input schema.
    #[error("invalid inputs: {0}")]
    Inputs(String),
    /// The script failed or hit a sandbox limit during a call.
    #[error("script error in {func}: {msg}")]
    Runtime { func: &'static str, msg: String },
    /// The script returned a decision that cannot be executed (no order must be sent).
    #[error("rejected decision from {func}: {msg}")]
    Decision { func: &'static str, msg: String },
    /// Persistent state is not plain JSON-able data, or too large.
    #[error("state: {0}")]
    State(String),
}

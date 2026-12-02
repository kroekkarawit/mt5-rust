# EAS — EA Script format (`.eas`)

EAS is the format for expert advisors (EAs) that people share and import into mt5-rust.
An EAS file is a small script in the [Rhai](https://rhai.rs/book/) language that runs in a
sandbox. It only computes: it reads closed bars, its inputs, its open position and a small
saved `state`, and returns a decision (buy, sell, close, modify, or nothing). The app does
everything else — order sending, lot size, risk limits — so a shared EA can never touch files,
the network, other programs, or your account settings.

**This document is written for the AI that converts MQL5 EAs.** Give it this file plus the
`.mq5` source with the instruction *"convert this MQL5 EA to EAS"*. Everything the converter
needs is here: the contract, the API, what is not supported and what to do about it, a mapping
table, the output rules, and a complete worked example.

---

## 1. Conversion rules (read first)

1. Output **one** `.eas` file and nothing else in the file. Plain ASCII only.
2. Start the file with a header comment (see §9): original EA name and version, that it was
   converted, and an explicit list of everything **approximated** or **dropped**.
3. Keep the strategy's decisions the same wherever the format allows. When something cannot
   be expressed exactly, approximate it in the closest way, and list it in the header.
4. The script **never chooses the lot size**. Drop every lot, risk-percent, money-management,
   martingale-multiplier input and calculation; note it in the header.
5. One symbol, one timeframe, at most one position at a time, market orders only. If the EA's
   core idea depends on something outside that (grid, hedging, martingale, several positions,
   several symbols, pending-order ladders, DLLs, web requests), **do not convert**: reply with a
   short explanation of why instead of a file.
6. Every entry must have a stop loss. If the original has none, add a reasonable one (for
   example 2 × ATR(14)) as an input, and say so in the header.
7. Only `fn` definitions at the top level. No top-level `let`, `const` or statements.

---

## 2. File structure

```rhai
// header comment (§9)

fn meta()   { #{ ... } }          // required: what the EA is
fn inputs() { [ ... ] }           // required: user settings
fn on_bar(ctx) { ... }            // required: once per closed bar → decision or ()
fn manage(ctx) { ... }            // optional: every tick while a position is open

fn helper(ctx, k) { ... }         // any number of your own functions
```

Functions cannot see variables defined outside them (Rhai has no globals). Pass `ctx` and any
values as parameters. Data that must survive between calls goes into `ctx.state`.

### 2.1 `fn meta()`

Returns a map:

| key | type | required | meaning |
|---|---|---|---|
| `name` | string ≤ 64 chars | yes | EA name |
| `version` | string ≤ 32 chars | yes | e.g. `"1.0"` (a string, not a number) |
| `author` | string | no | original author |
| `description` | string ≤ 2000 chars | no | one-paragraph strategy summary |
| `timeframe` | string | yes | one of `"M1" "M5" "M15" "M30" "H1" "H4" "D1"` |
| `symbols` | array of strings | no | symbols it was made for, e.g. `["XAUUSD"]` |
| `history` | int 1..50000 | no (500) | closed bars the script needs to see; `ctx` shows at most this many |

Unknown keys are an error.

`history` matters: indicators are computed over the bars the script sees, so a 200-period EMA
needs more than 200 bars to settle (MT5 seeds an EMA with the first value it has). Use at
least 3 × the longest period, or more for long EMAs.

### 2.2 `fn inputs()`

Returns an **array** of maps, one per setting, in the order they should be shown:

```rhai
fn inputs() {
    [
        #{ name: "fast", type: "int", value: 12, min: 2, max: 200, label: "Fast EMA" },
        #{ name: "risk_atr", type: "float", value: 1.5, min: 0.1, max: 10.0, step: 0.1, label: "Stop (ATR)" },
        #{ name: "use_filter", type: "bool", value: true, label: "Trend filter" },
        #{ name: "mode", type: "enum", value: "breakout", options: ["breakout", "pullback"], label: "Mode" },
    ]
}
```

| key | applies to | meaning |
|---|---|---|
| `name` | all | `lower_snake_case`, ≤ 32 chars, unique |
| `type` | all | `"int"`, `"float"`, `"bool"` or `"enum"` |
| `value` | all | the **default** value (`default` is a reserved word in Rhai) |
| `min`, `max`, `step` | int, float | optional bounds; `value` must lie inside |
| `options` | enum | array of strings; `value` must be one of them |
| `label` | all | short text for the settings form (defaults to `name`) |
| `help` | all | optional longer explanation |

At most 64 inputs. Read them with `ctx.input("name")` (an `int` input gives an integer, a
`float` input a float, `bool` a boolean, `enum` a string). An unknown name is an error.

### 2.3 `fn on_bar(ctx)`

Called **once per closed bar** of `meta.timeframe`, at the first tick of the next bar. `ctx`
shows the closed bars only — the bar that just started is not in it; its opening price is
`ctx.bid` / `ctx.ask`. Return a decision (§4) or `()` (nothing; also what a function returns
when it ends without a value).

Entries are only made here, at most one per bar.

### 2.4 `fn manage(ctx)` (optional)

Called on **every tick while the EA has a position** (in backtests: at the open, low, high and
close of every M1 bar). Same `ctx` as the last `on_bar` (closed bars), with the current
`bid`/`ask`. May return only `modify`, `close` or `()`. Use it for trailing stops, break-even,
and exits that MQL5 did in `OnTick`. Keep it cheap: it runs very often.

---

## 3. `ctx` — what the script can read

All read-only, except `ctx.state`.

### Bars (closed bars of the script's timeframe, oldest first, newest last)

| expression | type | meaning |
|---|---|---|
| `ctx.bars` | int | number of closed bars visible (≤ `meta.history`) |
| `ctx.time` | series of int | bar open time, unix seconds (broker clock) |
| `ctx.open`, `ctx.high`, `ctx.low`, `ctx.close` | series of float | prices |
| `ctx.volume` | series of float | tick volume (0 when unknown) |

A **series** behaves like a read-only array:

| expression | meaning |
|---|---|
| `s[i]` | element `i` (0 = oldest); negative counts from the end: `s[-1]` newest closed bar |
| `s.len` or `s.len()` | length |
| `s.last()` | `s[-1]` |
| `s.ago(i)` | MQL5 series shift: `s.ago(0)` = newest closed bar = `s[-1]`, `s.ago(1)` = `s[-2]` |
| `s.to_array()` | copy into a normal array (only for ≤ 4096 values) |
| `a + b`, `a - b`, `a * b`, `a / b` | element-wise, series with series or with a number; series are aligned at the newest value (result has the shorter length) |

An index outside the series is an error (the call fails, no decision is taken).

**MQL5 shift ↔ EAS index:** `iClose(_Symbol, tf, s)` for `s ≥ 1` is `ctx.close[-s]`
(equivalently `ctx.close.ago(s - 1)`). Shift 0 (the forming bar) does not exist in `ctx`; its
open is the current price `ctx.bid`.

### Market, account, position

| expression | type | meaning |
|---|---|---|
| `ctx.now` | int | time of the current tick, unix seconds (broker clock) |
| `ctx.bid`, `ctx.ask`, `ctx.spread` | float | current prices (`spread = ask - bid`) |
| `ctx.symbol` | string | symbol name |
| `ctx.digits`, `ctx.point` | int, float | price digits and point size |
| `ctx.timeframe` | string | `meta.timeframe` |
| `ctx.equity` | float | account equity (in backtests: start + results of 1 unit) |
| `ctx.flat` | bool | no position |
| `ctx.can_open` | bool | the app would accept an entry now (flat and not paused by its risk rules) |
| `ctx.position` | position or `()` | the EA's open position |
| `ctx.input("name")` | value | an input; `ctx.inputs` is the whole map |
| `ctx.state` | map | saved data, see below |

Position fields: `p.side` (`"buy"`/`"sell"`), `p.dir` (1 / -1), `p.entry`, `p.sl` (0.0 if
none), `p.tp` (0.0 if none), `p.profit` (open profit **in price units** per unit, measured at
the closing price: bid for a buy, ask for a sell), `p.opened` (unix seconds).
Test for a position with `ctx.flat` or `ctx.position == ()`.

### `ctx.state` — memory between calls

A map that is saved as JSON and survives restarts. Use it for what MQL5 kept in global or
`static` variables. Read missing keys with `??`:

```rhai
let st = ctx.state;
let count = (st.count ?? 0) + 1;
st.count = count;
ctx.state = st;            // or directly: ctx.state.count = count;
```

Only `()`, booleans, numbers, strings, arrays and maps can be stored (no series, no NaN), at
most 64 KB as JSON. If a call fails, its state changes are discarded.

---

## 4. Decisions

`on_bar` / `manage` return `()` for "do nothing" or one map:

| map | meaning |
|---|---|
| `#{ action: "buy", sl: price, tp: price }` | market buy; `sl` required, `tp` optional |
| `#{ action: "sell", sl: price, tp: price }` | market sell |
| `#{ action: "close" }` | close the position |
| `#{ action: "modify", sl: price, tp: price }` | move stop and/or target (at least one) |

Any decision may also carry `note: "text"`, which is written to the EA log.

The app checks every decision; an invalid one is logged and **nothing is sent**:

- prices are positive, finite numbers; unknown keys (e.g. `lots`) are errors;
- buy: `sl < ask`, `tp > ask`; sell: `sl > bid`, `tp < bid`;
- modify: for a buy `sl < bid` and `tp > bid`, for a sell `sl > ask` and `tp < ask`;
- entries only from `on_bar`, only when flat, at most one per bar;
- an entry while `ctx.can_open` is false, or `close` without a position, is ignored (logged).

The app picks the volume, rounds prices to `ctx.digits`, and applies its own limits (maximum
lots, daily loss limit, maximum spread, and a 60-minute pause after 3 losses in a row — that
pause is what `ctx.can_open` reflects). Do not re-implement those in the script.

---

## 5. Built-in functions

### Indicators (computed in Rust; each returns a series as long as its input)

The input can be a series or an array of numbers; `n` is an integer 1..100000 (anything else
is an error). Windows shrink at the start: the first `n-1` values use what exists.

| function | meaning (MT5 equivalent) |
|---|---|
| `sma(x, n)` | simple moving average (`iMA` MODE_SMA) |
| `ema(x, n)` | exponential MA, `k = 2/(n+1)`, seeded with the first value (`iMA` MODE_EMA) |
| `rsi(x, n)` | RSI with Wilder smoothing (`iRSI`); equal to MT5 from index `n` on; index 0 is 50 |
| `ctx.atr(n)` | ATR = simple average of true range over the visible bars (`iATR`) |
| `highest(x, n)`, `lowest(x, n)` | highest / lowest **value** of the last `n` incl. current (MQL5 `iHighest`/`iLowest` return an index — use the value) |
| `stddev(x, n)` | population standard deviation (`iStdDev`, MODE_SMA) |
| `bands(x, n, k)` | map `#{ upper, middle, lower }` of series: `sma ± k × stddev` (`iBands`) |

Results are cached per bar, so calling `ema(ctx.close, 50)` in several helpers is cheap.

### Time and prices

| function | meaning |
|---|---|
| `hour(t)`, `minute(t)` | from unix seconds (broker clock) |
| `weekday(t)` | 0 = Sunday … 6 = Saturday (MQL5 `DayOfWeek`) |
| `date(t)` | `#{ year, month, day, hour, minute, weekday }` |
| `normalize(x, digits)` | round to digits (`NormalizeDouble`) |

### Language built-ins available

Math: `abs`, `min(a, b)`, `max(a, b)`, `floor`, `ceiling`, `round`, `sqrt`, `exp`, `ln`, `log`,
`sin`/`cos`/…, `PI()`, `to_int`, `to_float`, `is_nan`, `x ** y` (power). Float functions need a
float argument (`sqrt(to_float(n))`, not `sqrt(n)`).
Arrays: `push`, `pop`, `len`, `sort`, `map`, `filter`, `reduce`, `contains`, `pad`, negative
indices. Maps: `#{ a: 1 }`, `m.a`, `m["a"]`, `"a" in m`, `keys`, `values`. Strings with
`` `interpolation ${x}` ``. `print(x)` and `debug(x)` write to the EA log.

Not available: files, network, clock (`timestamp`), `sleep`, `eval`, `import`, random numbers.

---

## 6. Rhai in five minutes (for MQL5 authors)

```rhai
let x = 5;              // no type names; x is an integer
let y = 5.0;            // float; 5 / 2 == 2 (integer division), 5.0 / 2 == 2.5
let ok = x > 3 && !false;
let v = if ok { 1 } else { -1 };       // if is an expression; there is no ?: operator
for i in 0..10 { }       // 0..9;  0..=10 includes 10;  range(0, 10, 2) steps by 2
while x > 0 { x -= 1; }  // also loop { ... break; }, continue
let a = [1, 2, 3];  a.push(4);  a[-1];           // arrays
let m = #{ side: "buy", n: 2 };  m.n += 1;       // maps (object literals start with #)
fn twice(v) { v * 2 }    // the last expression without ';' is the return value
fn f(ctx) { if ctx.flat { return; } 42 }          // `return;` returns ()
let s = `bar ${ctx.bars}`;                        // string interpolation uses backticks
let d = ctx.state.missing ?? 0;                   // ?? gives a default for ()
```

- Undefined variables are errors when the file is imported (typos are caught early).
- Integers and floats mix in arithmetic and comparisons (`1 + 0.5`, `2 < 2.5`).
- Reserved words cannot be names: `default`, `case`, `static`, `var`, `new`, `this`, `print`, …
- Arguments are passed by value; to return several values, return a map or array.

---

## 7. Limits

A call that exceeds a limit fails (logged, no decision). They are far above what normal EAs
use.

| limit | value |
|---|---|
| source file | 256 KB, plain text, no hidden/bidirectional control characters |
| operations per call | 2,000,000 (a loop over 10,000 bars is ~100,000) |
| time per call | 2 s |
| nested function calls | 12 (no deep recursion) |
| expression nesting | 64 (32 inside functions) |
| one array / map / string | 4096 elements / 1000 keys / 16 KB (nested contents count) |
| variables per function | 64; functions per file: 256 |
| indicator results per call | 4,000,000 numbers |
| `ctx.state` | 64 KB as JSON |
| log | 200 lines kept, 500 characters per line |
| bars visible | `meta.history`, at most 50,000 |

---

## 8. Converting MQL5: mapping table

| MQL5 | EAS |
|---|---|
| `input int Period = 14;` | `inputs()` entry `#{ name: "period", type: "int", value: 14, min: .., max: .. }`, read with `ctx.input("period")` |
| `input double Lots`, risk %, `MaximumRisk`, `DecreaseFactor`, martingale multipliers | **drop** — the app sizes positions; list in header |
| `input ENUM_...` | `type: "enum"` with string options |
| `input ulong Magic` | **drop** (the app tracks its own position) |
| `OnInit()` | `meta()` / `inputs()`; one-off setup → lazily in `on_bar` with `ctx.state` |
| `OnDeinit()` | drop |
| `OnTick()` with "new bar" check | `on_bar(ctx)` |
| `OnTick()` per-tick trailing / exits | `manage(ctx)` |
| `OnTick()` per-tick **entries** | approximate: evaluate in `on_bar` and enter at the next bar's open (note it) |
| `OnTimer`, `OnTrade`, `OnTradeTransaction`, `OnChartEvent` | not supported; read `ctx.position` in each call instead |
| global / `static` variables | `ctx.state` |
| `CopyRates`, `iOpen/iHigh/iLow/iClose/iTime/iVolume(_Symbol, tf, s)` | `ctx.open[-s]` … (`s ≥ 1`); shift 0 → `ctx.bid` |
| `ArraySetAsSeries(arr, true)` + `arr[i]` | `series.ago(i)` (i = 0 newest **closed**) — or think in `[-i-1]` |
| `Bars(_Symbol, tf)` | `ctx.bars` |
| `iMA(..., MODE_SMA/MODE_EMA, PRICE_CLOSE)` + `CopyBuffer(h, 0, s, ...)` | `sma(ctx.close, n)[-s]` / `ema(ctx.close, n)[-s]` |
| `iMA` on other prices | median `(ctx.high + ctx.low) / 2`, typical `(ctx.high + ctx.low + ctx.close) / 3` |
| `iMA` MODE_SMMA | approximate `ema(x, 2 * n - 1)` (same smoothing, different seed) — note it |
| `iMA` MODE_LWMA | compute the last value(s) with a loop over `x[-1]..x[-n]` |
| `iMA` with `ma_shift` | read further back: `ema(...)[-s - shift]` |
| `iATR(_Symbol, tf, n)` | `ctx.atr(n)` |
| `iRSI(..., n, PRICE_CLOSE)` | `rsi(ctx.close, n)` |
| `iBands(..., n, shift, k, PRICE_CLOSE)` | `bands(ctx.close, n, k)` → `.upper/.middle/.lower` |
| `iStdDev` | `stddev(x, n)` |
| `iMACD(12, 26, 9)` | `let m = ema(c, 12) - ema(c, 26); let sig = sma(m, 9);` (MT5's signal line is an SMA) |
| `iStochastic(k, d, slowing)` | `let raw = (c - lowest(ctx.low, k)) / (highest(ctx.high, k) - lowest(ctx.low, k)) * 100.0;` then `sma` for slowing and %D (note the MODE_SMA/STO_LOWHIGH assumption) |
| `iHighest/iLowest(..., n, start)` | value: `highest(ctx.high, n)[-start]`; if the **index** is needed, loop |
| `iCustom(...)` | port the indicator's math into script functions, or refuse if impossible |
| other timeframe (`PERIOD_D1` from an H1 EA) | approximate on the script's bars (e.g. a D1 EMA(n) ≈ `ema(ctx.close, 24 * n)` on H1; or build daily values from `ctx.time` with `date()`) — note it |
| other symbols | not supported → refuse if essential |
| `SymbolInfoDouble(_Symbol, SYMBOL_BID/ASK)`, `SymbolInfoTick` | `ctx.bid`, `ctx.ask` |
| `_Point`, `_Digits`, `SYMBOL_SPREAD` | `ctx.point`, `ctx.digits`, `ctx.spread / ctx.point` |
| `NormalizeDouble(x, _Digits)` | `normalize(x, ctx.digits)` (optional: the app rounds anyway) |
| `TimeCurrent()` | `ctx.now` |
| `TimeToStruct`, `MqlDateTime.hour/day_of_week` | `date(t).hour`, `weekday(t)` |
| `AccountInfoDouble(ACCOUNT_EQUITY)` | `ctx.equity`; balance, margin, free margin: not available |
| `PositionsTotal()`, `PositionSelect(_Symbol)` | `!ctx.flat`, `ctx.position` |
| `PositionGetDouble(POSITION_PRICE_OPEN / SL / TP)` | `p.entry`, `p.sl`, `p.tp` |
| `POSITION_PROFIT` (money) | `p.profit` is in **price units**; convert thresholds to price distance |
| `POSITION_TYPE` | `p.side` / `p.dir` |
| `POSITION_TIME` | `p.opened` |
| `trade.Buy(lots, sym, price, sl, tp)` / `OrderSend` DEAL BUY | `return #{ action: "buy", sl: sl, tp: tp };` |
| `trade.Sell(...)` | `#{ action: "sell", ... }` |
| `trade.PositionClose(...)` | `#{ action: "close" }` |
| `trade.PositionModify(ticket, sl, tp)` | `#{ action: "modify", sl: sl, tp: tp }` |
| pending orders (`BuyStop`, `BuyLimit`, …) | not supported: approximate as a market entry in `on_bar` when the last close has crossed the level (note it), or refuse |
| partial close, multiple positions, hedging, grid, martingale | not supported → refuse if essential, drop if a minor feature |
| `Print`, `Comment`, `Alert`, `SendNotification` | `print(...)` (goes to the EA log) |
| `Sleep`, `FileOpen`, `WebRequest`, `#import` DLL, `GlobalVariableSet` | not supported → drop; refuse if the logic depends on it |
| `MathAbs/MathMax/MathMin/MathSqrt/MathPow/MathRound/MathFloor` | `abs`, `max`, `min`, `sqrt`, `**`, `round`, `floor` |
| `DBL_MAX` / `EMPTY_VALUE` | use a flag variable (`let found = false;`) instead of sentinels |

---

## 9. Output requirements

The file must:

1. Begin with a comment block like:

   ```rhai
   // <EA name> <version> — converted from <file>.mq5 to EAS by an AI.
   // Strategy: <two or three sentences>.
   // Approximated: <each item, or "nothing">.
   // Dropped: lot size / money management (the app sizes positions), <others>.
   ```

2. Contain only `fn` definitions after that: `meta`, `inputs`, `on_bar`, optionally `manage`,
   and helpers.
3. Declare every MQL5 input that still matters in `inputs()`, with the original defaults, and
   sensible `min`/`max`. Read each of them somewhere (unused inputs produce a warning).
4. Set `meta.timeframe` to the timeframe the EA was designed for and `meta.history` large
   enough for its indicators.
5. Put a stop loss on every entry.
6. Be plain ASCII.

When imported, the app shows a checklist: size, plain text, parses with the required
functions, valid meta and inputs, a smoke run over synthetic bars without errors, and
well-formed decisions; plus warnings (unbounded loops, sizing-looking inputs, unused inputs,
long lines). It also records the file's SHA-256, so only the reviewed file can run.

---

## 10. Complete example: ThreeCandle

The built-in ThreeCandle EA as EAS. In backtests it makes exactly the same trades as the Rust
implementation.

```rhai
// ThreeCandle v3.10–3.12 (H1 trend setup) — EAS port of ThreeCandle_v3.mq5, written to make
// the same decisions as the built-in Rust EA (crates/mt5-ea/src/threecandle.rs).
//
// Buy (sell mirrored) on the open of a new H1 bar when the last three closed bars are all
// green, the last close breaks the previous swing high or the 20-bar range before the
// pattern, it is above EMA50 and above the 30-day EMA (720 H1 bars) whose value is higher
// than 24 bars ago, and the pattern moved at least 1 ATR(14). One shot per direction until a
// bar without a signal. Initial SL: low of the middle bar, widened to 1.5 ATR. Trailing: once
// 3 ATR in profit, SL = price - 3 ATR, only tightening. No TP.
//
// Host rules that are NOT in this file (the app applies them to every EA): lot size, daily
// loss limit, max spread, and the pause of 60 min after 3 losses in a row (ctx.can_open).

fn meta() {
    #{
        name: "ThreeCandle Script",
        version: "3.12",
        author: "mt5-rust",
        description: "H1 three-candle trend continuation with structure, EMA50 and 30-day EMA filters; ATR stop and ATR trailing.",
        timeframe: "H1",
        symbols: ["XAUUSD"],
        // ~400 days of H1, like the built-in runner loads: the 30-day EMA needs a long run-in
        history: 10000,
    }
}

fn inputs() {
    [
        #{ name: "use_ema", type: "bool", value: true, label: "EMA filter" },
        #{ name: "ema_period", type: "int", value: 50, min: 2, max: 500, label: "EMA period" },
        #{ name: "use_structure", type: "bool", value: true, label: "Require a structure break" },
        #{ name: "swing_lookback", type: "int", value: 20, min: 1, max: 200, label: "Swing lookback (bars)" },
        #{ name: "range_lookback", type: "int", value: 20, min: 1, max: 200, label: "Range lookback (bars)" },
        #{ name: "min_displace_atr", type: "float", value: 1.0, min: 0.0, max: 10.0, step: 0.1, label: "Min pattern move (ATR)" },
        #{ name: "htf_days", type: "int", value: 30, min: 0, max: 200, label: "Higher-timeframe EMA (days, 0 = off)" },
        #{ name: "atr_period", type: "int", value: 14, min: 1, max: 200, label: "ATR period" },
        #{ name: "sl_atr", type: "float", value: 1.5, min: 0.1, max: 20.0, step: 0.1, label: "Minimum stop (ATR)" },
        #{ name: "trail_start_atr", type: "float", value: 3.0, min: 0.1, max: 50.0, step: 0.1, label: "Trail starts at profit (ATR)" },
        #{ name: "trail_step_atr", type: "float", value: 3.0, min: 0.1, max: 50.0, step: 0.1, label: "Trail distance (ATR)" },
    ]
}

// Closed bars needed before the first trade (30-day EMA plus its 1-day slope).
fn warmup(ctx) {
    let days = ctx.input("htf_days");
    let w = if days > 0 { 24 * days + 24 } else { 30 };
    max(w, 30)
}

// Unfiltered pattern at closed bar k: 1, -1 or 0.
fn pattern(ctx, k) {
    if k < 2 { return 0; }
    let o = ctx.open;
    let c = ctx.close;
    if c[k] > o[k] && c[k - 1] > o[k - 1] && c[k - 2] > o[k - 2] {
        1
    } else if c[k] < o[k] && c[k - 1] < o[k - 1] && c[k - 2] < o[k - 2] {
        -1
    } else {
        0
    }
}

// Close of bar k beyond the last swing or the range of the bars before the pattern. MQL shift
// i (bars back from the bar about to open, k + 1) is index k + 1 - i; the pattern is shifts 1..3.
fn breaks_structure(ctx, k, sig) {
    let h = ctx.high;
    let l = ctx.low;
    let c1 = ctx.close[k];
    let has_swing = false;
    let swing = 0.0;
    for i in 4..=3 + ctx.input("swing_lookback") {
        let j = k + 1 - i;
        if j - 1 < 0 { break; }
        let hit = if sig > 0 { h[j] > h[j + 1] && h[j] >= h[j - 1] } else { l[j] < l[j + 1] && l[j] <= l[j - 1] };
        if hit {
            has_swing = true;
            swing = if sig > 0 { h[j] } else { l[j] };
            break;
        }
    }
    let has_range = false;
    let range = 0.0;
    for i in 4..=3 + ctx.input("range_lookback") {
        let j = k + 1 - i;
        if j < 0 { break; }
        let v = if sig > 0 { h[j] } else { l[j] };
        if !has_range {
            range = v;
            has_range = true;
        } else if sig > 0 {
            range = max(range, v);
        } else {
            range = min(range, v);
        }
    }
    if sig > 0 {
        (has_swing && c1 > swing) || (has_range && c1 > range)
    } else {
        (has_swing && c1 < swing) || (has_range && c1 < range)
    }
}

// Entry signal at closed bar k after every filter: 1 buy, -1 sell, 0 none.
fn signal(ctx, k) {
    if k < warmup(ctx) { return 0; }
    let sig = pattern(ctx, k);
    if sig == 0 { return 0; }
    let c1 = ctx.close[k];
    let s = to_float(sig);
    if ctx.input("use_structure") && !breaks_structure(ctx, k, sig) { return 0; }
    let e = ema(ctx.close, ctx.input("ema_period"));
    if ctx.input("use_ema") && s * (c1 - e[k]) < 0.0 { return 0; }
    let atr = ctx.atr(ctx.input("atr_period"));
    if (c1 - ctx.open[k - 2]).abs() / atr[k] < ctx.input("min_displace_atr") { return 0; }
    let days = ctx.input("htf_days");
    if days > 0 {
        let htf = ema(ctx.close, 24 * days);
        let h = htf[k];
        let h1 = htf[k - 24];
        if !(s * (c1 - h) > 0.0 && s * (h - h1) > 0.0) { return 0; }
    }
    sig
}

// Initial stop for an entry at `entry` on the bar after closed bar k.
fn initial_sl(ctx, k, side, entry) {
    let s = to_float(side);
    let sl = if side > 0 { ctx.low[k - 1] } else { ctx.high[k - 1] };
    let atr = ctx.atr(ctx.input("atr_period"));
    let min_dist = ctx.input("sl_atr") * atr[k];
    if s * (entry - sl) <= 0.0 || (entry - sl).abs() < min_dist {
        entry - s * min_dist
    } else {
        sl
    }
}

fn on_bar(ctx) {
    // like the original, the one-shot memory only moves on bars where a trade could open
    if !ctx.can_open { return; }
    let k = ctx.bars - 1;
    let sig = signal(ctx, k);
    let st = ctx.state;
    let fire = 0;
    if sig == 1 && !(st.last_buy ?? false) {
        fire = 1;
        st.last_buy = true;
        st.last_sell = false;
    } else if sig == -1 && !(st.last_sell ?? false) {
        fire = -1;
        st.last_buy = false;
        st.last_sell = true;
    } else if sig == 0 {
        st.last_buy = false;
        st.last_sell = false;
    }
    ctx.state = st;
    if fire == 0 { return; }
    let entry = if fire > 0 { ctx.ask } else { ctx.bid };
    let sl = initial_sl(ctx, k, fire, entry);
    #{ action: if fire > 0 { "buy" } else { "sell" }, sl: sl }
}

// Trailing stop on every tick: ATR of the last closed H1 bar.
fn manage(ctx) {
    let p = ctx.position;
    let s = to_float(p.dir);
    let px = if p.dir > 0 { ctx.bid } else { ctx.ask };
    let atr = ctx.atr(ctx.input("atr_period"))[ctx.bars - 1];
    if s * (px - p.entry) < ctx.input("trail_start_atr") * atr { return; }
    let nsl = px - s * ctx.input("trail_step_atr") * atr;
    if p.sl == 0.0 || s * (nsl - p.sl) > 0.0 {
        #{ action: "modify", sl: nsl }
    }
}
```

//! Commands made for scripts and AI agents: size by risk, check an order without sending it,
//! wait for an event, indicators in one line, one-call snapshots, trade statistics, notes on
//! trades, idempotent orders, server time and market sessions, and the economic calendar.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use mt5_client::{Client, Event, Position, Timeframe, TradeOutcome};
use serde_json::{json, Map, Value};

use crate::{accounts, cents, now, ta};

// ------------------------------------------------------------------ helpers

/// `login@server` of the logged-in account: per-account files (notes, order ids) live under it.
pub fn acct_key(c: &Client) -> String {
    match c.cached_account() {
        Some(a) => format!("{}@{}", a.login, a.server),
        None => "unknown".into(),
    }
}

/// `2026-12-03T10:45:00Z` from unix seconds.
pub fn iso(t: i64) -> String {
    let s = crate::human::fmt_time(t);
    format!("{}:{:02}Z", s.replace(' ', "T"), t.rem_euclid(60))
}

fn round_to(x: f64, digits: u32) -> f64 {
    let k = 10f64.powi(digits as i32);
    (x * k).round() / k
}

fn num(x: f64, digits: u32) -> Value {
    if x.is_finite() {
        json!(round_to(x, digits))
    } else {
        Value::Null
    }
}

fn dir_for(key: &str) -> PathBuf {
    accounts::base().join("agent").join(key.replace(['/', '\\'], "_"))
}

fn load_map(p: &std::path::Path) -> Map<String, Value> {
    std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Write-then-rename, 0600 (notes can say what the account trades).
fn save_map(p: &std::path::Path, m: &Map<String, Value>) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension("tmp");
    let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&tmp)?;
    f.write_all(serde_json::to_string_pretty(m)?.as_bytes())?;
    f.sync_all()?;
    std::fs::rename(&tmp, p)?;
    Ok(())
}

// ------------------------------------------------------------------ notes

/// Why a trade was taken, kept on this computer by ticket (MT5 comments hold 31 characters).
pub fn note_set(key: &str, ticket: i64, text: &str) -> Result<()> {
    let p = dir_for(key).join("notes.json");
    let mut m = load_map(&p);
    if text.trim().is_empty() {
        m.remove(&ticket.to_string());
    } else {
        m.insert(ticket.to_string(), json!({ "note": text.trim(), "time": now() }));
    }
    save_map(&p, &m)
}

pub fn notes(key: &str) -> HashMap<i64, String> {
    load_map(&dir_for(key).join("notes.json")).into_iter().filter_map(|(k, v)| Some((k.parse().ok()?, v["note"].as_str()?.to_string()))).collect()
}

pub fn note_of(key: &str, ticket: i64) -> Option<String> {
    notes(key).remove(&ticket)
}

// ------------------------------------------------------------------ symbol money

/// Money per 1.0 price move per lot, cached for a minute (asked for every position listing).
async fn per_unit(c: &Client, symbol: &str) -> Result<(mt5_client::Symbol, mt5_client::SymbolSpec, f64)> {
    type Cache = std::sync::Mutex<HashMap<String, (std::time::Instant, mt5_client::Symbol, mt5_client::SymbolSpec, f64)>>;
    static CACHE: std::sync::OnceLock<Cache> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let k = format!("{}|{symbol}", acct_key(c));
    if let Some((t, s, sp, v)) = cache.lock().unwrap().get(&k).cloned() {
        if t.elapsed() < Duration::from_secs(60) {
            return Ok((s, sp, v));
        }
    }
    let (s, sp, v) = c.money_per_price_unit(symbol).await?;
    cache.lock().unwrap().insert(k, (std::time::Instant::now(), s.clone(), sp.clone(), v));
    Ok((s, sp, v))
}

/// `mt5 symbol`: the trading spec plus what a tick and a point are worth.
pub async fn symbol_info(c: &Client, name: &str) -> Result<Value> {
    let (s, spec, unit) = per_unit(c, name).await?;
    let ccy = c.cached_account().map(|a| a.currency).unwrap_or_default();
    Ok(json!({
        "symbol": s,
        "spec": spec,
        "account_currency": ccy,
        // money in the account currency, per 1 lot
        "tick_value": unit * spec.tick_size,
        "point_value": unit * spec.point,
        "price_unit_value": unit,
        "trade_mode_name": trade_mode_name(spec.trade_mode),
    }))
}

fn trade_mode_name(m: u32) -> &'static str {
    match m {
        0 => "disabled",
        1 => "long_only",
        2 => "short_only",
        3 => "close_only",
        4 => "full",
        _ => "unknown",
    }
}

/// Equity = balance + credit + floating P/L.
pub async fn equity(c: &Client) -> Result<(mt5_client::Account, f64, Vec<Position>, Vec<mt5_client::Order>)> {
    let a = c.account_recent(Duration::from_secs(30)).await?;
    let (pos, ord) = c.positions_and_orders().await?;
    let fl: f64 = pos.iter().map(|p| p.profit).sum();
    Ok((a.clone(), cents(a.balance + a.credit + fl), pos, ord))
}

/// `1%` of equity, or an amount in the account currency.
pub fn parse_risk(s: &str, equity: f64) -> Result<f64> {
    let s = s.trim();
    let v = if let Some(p) = s.strip_suffix('%') {
        let p: f64 = p.trim().parse().with_context(|| format!("bad --risk {s:?}"))?;
        if !(0.0..=100.0).contains(&p) {
            bail!("--risk {s}: percent must be 0-100");
        }
        equity * p / 100.0
    } else {
        s.parse::<f64>().with_context(|| format!("bad --risk {s:?}: give money (100) or a percent of equity (1%)"))?
    };
    if v <= 0.0 {
        bail!("--risk must be more than 0");
    }
    Ok(v)
}

/// Largest volume (in steps) whose loss at the stop stays within `risk`.
fn lots_for(risk: f64, dist: f64, unit: f64, spec: &mt5_client::SymbolSpec) -> f64 {
    let per_lot = dist * unit;
    if per_lot <= 0.0 {
        return 0.0;
    }
    let step = if spec.volume_step > 0.0 { spec.volume_step } else { 0.01 };
    let raw = risk / per_lot;
    let lots = (raw / step + 1e-9).floor() * step;
    round_to(lots.min(spec.volume_max.max(step)), 8)
}

// ------------------------------------------------------------------ orders

/// One order as the agent asked for it.
#[derive(Clone, Debug)]
pub struct OrderSpec {
    pub symbol: String,
    /// buy | sell | buy_limit | sell_limit | buy_stop | sell_stop
    pub kind: String,
    pub lots: Option<f64>,
    pub risk: Option<String>,
    /// pending price (market: None)
    pub price: Option<f64>,
    pub sl: f64,
    pub tp: f64,
    pub sl_points: Option<f64>,
    pub tp_points: Option<f64>,
    pub comment: String,
    pub deviation: u32,
    pub check: bool,
    pub client_id: Option<String>,
    pub note: Option<String>,
}

impl OrderSpec {
    fn is_buy(&self) -> bool {
        self.kind.starts_with("buy")
    }
    fn is_market(&self) -> bool {
        self.kind == "buy" || self.kind == "sell"
    }
}

/// Everything an order resolves to before it is sent.
struct Resolved {
    sym: mt5_client::Symbol,
    spec: mt5_client::SymbolSpec,
    unit: f64,
    bid: f64,
    ask: f64,
    entry: f64,
    sl: f64,
    tp: f64,
    lots: f64,
    risk_money: Option<f64>,
    equity: f64,
    account: mt5_client::Account,
    margin_used: f64,
}

async fn resolve(c: &Client, o: &OrderSpec) -> Result<Resolved> {
    let (sym, spec, unit) = per_unit(c, &o.symbol).await?;
    let q = c.quote(&sym.name, Duration::from_secs(10)).await.context("no price (market closed?)")?;
    let entry = match (o.is_market(), o.price) {
        (true, _) => {
            if o.is_buy() {
                q.ask
            } else {
                q.bid
            }
        }
        (false, Some(p)) => p,
        (false, None) => bail!("a pending order needs a price"),
    };
    let pt = if spec.point > 0.0 { spec.point } else { 10f64.powi(-(sym.digits as i32)) };
    let dir = if o.is_buy() { 1.0 } else { -1.0 };
    let mut sl = o.sl;
    let mut tp = o.tp;
    if let Some(p) = o.sl_points {
        sl = round_to(entry - dir * p * pt, sym.digits);
    }
    if let Some(p) = o.tp_points {
        tp = round_to(entry + dir * p * pt, sym.digits);
    }
    let (account, eq, pos, _) = equity(c).await?;
    let lev = account.leverage.max(1) as f64;
    // a rough margin of what is open (contract × price / leverage, in the account currency)
    let mut margin_used = 0.0;
    for p in &pos {
        if let Ok((_, _, u)) = per_unit(c, &p.symbol).await {
            margin_used += p.volume * u * p.price_current.max(p.price_open) / lev;
        }
    }
    let (lots, risk_money) = match (&o.risk, o.lots) {
        (Some(_), Some(_)) => bail!("give lots or --risk, not both"),
        (Some(r), None) => {
            if sl <= 0.0 {
                bail!("--risk needs a stop loss (--sl or --sl-points): the risk is the distance to it");
            }
            let money = parse_risk(r, eq)?;
            let dist = round_to((entry - sl).abs(), sym.digits);
            let lots = lots_for(money, dist, unit, &spec);
            if lots < spec.volume_min {
                let min_risk = cents(spec.volume_min * dist * unit);
                bail!("risking {money:.2} with the stop {dist} away gives {lots} lots, below the minimum {}; the minimum risks {min_risk} {}", spec.volume_min, account.currency);
            }
            (lots, Some(cents(lots * dist * unit)))
        }
        (None, Some(l)) => (l, (sl > 0.0).then(|| cents(l * (entry - sl).abs() * unit))),
        (None, None) => bail!("how much? give lots, or --risk 1% / --risk 100 with a stop loss"),
    };
    Ok(Resolved { sym, spec, unit, bid: q.bid, ask: q.ask, entry, sl, tp, lots, risk_money, equity: eq, account, margin_used })
}

/// What would make the server refuse the order (or make it a bad idea), without sending it.
fn problems(o: &OrderSpec, r: &Resolved) -> Vec<String> {
    let mut p = vec![];
    let (s, d) = (&r.spec, r.sym.digits);
    match s.trade_mode {
        0 => p.push(format!("{} is not tradable (trade mode disabled)", r.sym.name)),
        3 => p.push(format!("{} is close-only", r.sym.name)),
        1 if !o.is_buy() => p.push(format!("{} is long-only", r.sym.name)),
        2 if o.is_buy() => p.push(format!("{} is short-only", r.sym.name)),
        _ => {}
    }
    if r.lots < s.volume_min - 1e-9 {
        p.push(format!("volume {} is below the minimum {}", r.lots, s.volume_min));
    }
    if r.lots > s.volume_max + 1e-9 {
        p.push(format!("volume {} is above the maximum {}", r.lots, s.volume_max));
    }
    if s.volume_step > 0.0 {
        let k = r.lots / s.volume_step;
        if (k - k.round()).abs() > 1e-6 {
            p.push(format!("volume {} is not a multiple of the step {}", r.lots, s.volume_step));
        }
    }
    let buy = o.is_buy();
    if r.sl > 0.0 && ((buy && r.sl >= r.entry) || (!buy && r.sl <= r.entry)) {
        p.push(format!("stop loss {} is on the wrong side of the entry {}", r.sl, round_to(r.entry, d)));
    }
    if r.tp > 0.0 && ((buy && r.tp <= r.entry) || (!buy && r.tp >= r.entry)) {
        p.push(format!("take profit {} is on the wrong side of the entry {}", r.tp, round_to(r.entry, d)));
    }
    let side_ok = match o.kind.as_str() {
        "buy_limit" => r.entry < r.ask,
        "sell_limit" => r.entry > r.bid,
        "buy_stop" => r.entry > r.ask,
        "sell_stop" => r.entry < r.bid,
        _ => true,
    };
    if !side_ok {
        let rule = match o.kind.as_str() {
            "buy_limit" => "below the ask",
            "sell_limit" => "above the bid",
            "buy_stop" => "above the ask",
            _ => "below the bid",
        };
        p.push(format!("{} price {} must be {rule} (bid {} ask {})", o.kind, r.entry, r.bid, r.ask));
    }
    if r.account.leverage > 0 {
        let need = r.lots * r.unit * r.entry / r.account.leverage as f64;
        if need > (r.equity - r.margin_used) {
            p.push(format!("margin about {:.2} {} is more than the free margin about {:.2}", need, r.account.currency, r.equity - r.margin_used));
        }
    }
    let sl_ok = r.sl > 0.0 && if buy { r.sl < r.entry } else { r.sl > r.entry };
    if let Some(m) = r.risk_money.filter(|_| sl_ok) {
        if r.equity > 0.0 && m > r.equity * 0.5 {
            p.push(format!("the stop loss would lose {m} {}, more than half the equity {}", r.account.currency, r.equity));
        }
    }
    p
}

/// What a `--check` answers, and what goes with every placed order.
fn plan_json(o: &OrderSpec, r: &Resolved) -> Value {
    let d = r.sym.digits;
    let margin = if r.account.leverage > 0 { r.lots * r.unit * r.entry / r.account.leverage as f64 } else { 0.0 };
    let reward = (r.tp > 0.0).then(|| cents(r.lots * (r.tp - r.entry).abs() * r.unit));
    json!({
        "symbol": r.sym.name,
        "kind": o.kind,
        "lots": r.lots,
        "entry": num(r.entry, d),
        "sl": r.sl,
        "tp": r.tp,
        "bid": r.bid,
        "ask": r.ask,
        "risk_money": r.risk_money,
        "reward_money": reward,
        "risk_pct_of_equity": r.risk_money.filter(|_| r.equity > 0.0).map(|m| round_to(m / r.equity * 100.0, 2)),
        "rr": match (r.risk_money, reward) { (Some(a), Some(b)) if a > 0.0 => json!(round_to(b / a, 2)), _ => Value::Null },
        "margin_estimate": cents(margin),
        "free_margin_estimate": cents(r.equity - r.margin_used),
        "currency": r.account.currency,
    })
}

/// A short tag for the order comment so a retry can find an order whose answer was lost.
fn cid_tag(id: &str) -> String {
    use sha2::{Digest, Sha256};
    let h = Sha256::digest(id.as_bytes());
    format!("cid{}", h.iter().take(4).map(|b| format!("{b:02x}")).collect::<String>())
}

fn with_tag(comment: &str, tag: &str) -> String {
    let max = 31usize;
    if comment.is_empty() {
        return tag.to_string();
    }
    let room = max.saturating_sub(tag.len() + 1);
    let c: String = comment.chars().take(room).collect();
    format!("{c} {tag}")
}

/// Send (or only check) one order. Called in the session that holds the account.
pub async fn place(ctx: &crate::Ctx, o: OrderSpec) -> Result<(Value, i32)> {
    let c = &ctx.client;
    let key = acct_key(c);
    let ledger_path = dir_for(&key).join("client_ids.json");
    let r = resolve(c, &o).await?;
    let probs = problems(&o, &r);
    let mut plan = plan_json(&o, &r);
    if o.check {
        let ok = probs.is_empty();
        plan["ok"] = json!(ok);
        plan["checked_only"] = json!(true);
        plan["problems"] = json!(probs);
        return Ok((plan, if ok { 0 } else { 2 }));
    }
    // the hard refusals; warnings about size are the caller's call
    if let Some(p) = probs.iter().find(|p| !p.starts_with("margin") && !p.starts_with("the stop loss would lose")) {
        bail!("not sent: {p} (see --check)");
    }
    let mut comment = o.comment.clone();
    let tag = o.client_id.as_deref().map(cid_tag);
    if let Some(t) = &tag {
        comment = with_tag(&comment, t);
    }
    let _lock = ctx.trade_lock.lock().await;
    // the same client id again: answer from the ledger, or find the order the lost answer was for
    if let (Some(id), Some(t)) = (&o.client_id, &tag) {
        let ledger = load_map(&ledger_path);
        if let Some(prev) = ledger.get(id) {
            if prev["outcome"].is_object() {
                let mut v = prev["outcome"].clone();
                v["duplicate"] = json!(true);
                v["note"] = json!("this client id was sent before: nothing new was sent");
                return Ok((v, 0));
            }
            let (pos, ord) = c.positions_and_orders().await?;
            let t0 = now() - 86400;
            let (deals, _) = c.history(t0, now() + 86400).await.unwrap_or_default();
            let found = pos.iter().find(|p| p.comment.contains(t.as_str())).map(|p| json!({ "position": p.ticket })).or_else(|| ord.iter().find(|x| x.comment.contains(t.as_str())).map(|x| json!({ "order": x.ticket }))).or_else(|| deals.iter().find(|d| d.comment.contains(t.as_str())).map(|d| json!({ "deal": d.ticket, "position": d.position_id })));
            if let Some(f) = found {
                return Ok((json!({ "ok": true, "duplicate": true, "found": f, "note": "an earlier try with this client id did execute: nothing new was sent" }), 0));
            }
        }
        let mut ledger = ledger;
        ledger.insert(id.clone(), json!({ "time": now(), "outcome": null, "symbol": r.sym.name, "kind": o.kind, "lots": r.lots }));
        save_map(&ledger_path, &ledger)?;
    }
    struct Reset<'a>(&'a Client);
    impl Drop for Reset<'_> {
        fn drop(&mut self) {
            self.0.allow_live_trading(false);
        }
    }
    c.allow_live_trading(ctx.live);
    let _reset = Reset(c);
    let res: mt5_client::Result<TradeOutcome> = if o.is_market() {
        c.market_order(&r.sym.name, &o.kind, r.lots, r.sl, r.tp, &comment, o.deviation).await
    } else {
        c.pending_order(&r.sym.name, &o.kind, r.lots, r.entry, r.sl, r.tp, &comment).await
    };
    drop(_reset);
    drop(_lock);
    let outcome = res?;
    let mut v = serde_json::to_value(&outcome)?;
    if let Some(id) = &o.client_id {
        let mut ledger = load_map(&ledger_path);
        // keep a month of ids
        let cut = now() - 30 * 86400;
        ledger.retain(|_, x| x["time"].as_i64().unwrap_or(0) > cut);
        ledger.insert(id.clone(), json!({ "time": now(), "outcome": v.clone() }));
        let _ = save_map(&ledger_path, &ledger);
    }
    plan.as_object_mut().map(|m| m.remove("bid").zip(m.remove("ask")));
    v["plan"] = plan;
    if outcome.ok {
        if let Some(n) = o.note.as_deref() {
            let _ = note_set(&key, outcome.order, n);
            v["note"] = json!(n);
        }
        // the state after the change, so no second call is needed to see it
        let t = outcome.order;
        for _ in 0..20 {
            let (pos, ord) = c.positions_and_orders().await?;
            if o.is_market() {
                if let Some(p) = pos.iter().find(|p| p.ticket == t) {
                    v["position"] = serde_json::to_value(p)?;
                    break;
                }
            } else if let Some(x) = ord.iter().find(|x| x.ticket == t) {
                v["order_state"] = serde_json::to_value(x)?;
                v["price"] = json!(x.price);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let code = if outcome.ok { 0 } else { 2 };
    Ok((v, code))
}

/// After a modify: the position or order as it now is (waits briefly for the server's push).
pub async fn state_after(c: &Client, ticket: i64, sl: Option<f64>, tp: Option<f64>, price: Option<f64>) -> Value {
    let same = |a: f64, b: Option<f64>| b.map_or(true, |b| (a - b).abs() < 1e-9);
    let mut last = Value::Null;
    for _ in 0..20 {
        if let Ok((pos, ord)) = c.positions_and_orders().await {
            if let Some(p) = pos.iter().find(|p| p.ticket == ticket) {
                last = json!({ "position": p });
                if same(p.sl, sl) && same(p.tp, tp) {
                    return last;
                }
            } else if let Some(o) = ord.iter().find(|o| o.ticket == ticket) {
                last = json!({ "order": o });
                if same(o.sl, sl) && same(o.tp, tp) && same(o.price, price) {
                    return last;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    last
}

/// `mt5 calc`: lots for a risk, or the risk of some lots.
pub async fn calc(c: &Client, symbol: &str, side: &str, entry: Option<f64>, sl: f64, tp: f64, risk: Option<String>, lots: Option<f64>) -> Result<Value> {
    let kind = match (side, entry) {
        ("buy", None) | ("sell", None) => side.to_string(),
        (s, Some(_)) => s.to_string() + "_limit",
        (s, None) => bail!("--side must be buy or sell, got {s}"),
    };
    let o = OrderSpec { symbol: symbol.into(), kind, lots, risk, price: entry, sl, tp, sl_points: None, tp_points: None, comment: String::new(), deviation: 20, check: true, client_id: None, note: None };
    let r = resolve(c, &o).await?;
    let mut v = plan_json(&o, &r);
    v.as_object_mut().map(|m| m.remove("kind"));
    v["side"] = json!(side);
    v["money_per_lot_at_sl"] = if r.sl > 0.0 { json!(cents((r.entry - r.sl).abs() * r.unit)) } else { Value::Null };
    v["min_lots"] = json!(r.spec.volume_min);
    v["lot_step"] = json!(r.spec.volume_step);
    Ok(v)
}

// ------------------------------------------------------------------ positions with distances

/// Positions with distance to SL/TP, what each would make, the move in R, and the note.
pub async fn positions_rich(c: &Client, pos: Vec<Position>) -> Vec<Value> {
    let key = acct_key(c);
    let notes = notes(&key);
    let mut out = vec![];
    for p in pos {
        let mut v = serde_json::to_value(&p).unwrap_or_default();
        let dir = if p.side == "BUY" { 1.0 } else { -1.0 };
        let unit = per_unit(c, &p.symbol).await.map(|x| x.2).ok();
        let d = p.digits;
        if p.sl > 0.0 {
            v["sl_distance"] = num((p.price_current - p.sl).abs(), d);
            if let Some(u) = unit {
                v["pl_at_sl"] = json!(cents(dir * (p.sl - p.price_open) * p.volume * u));
            }
            let risk = (p.price_open - p.sl).abs();
            // in R only while the stop still marks the risk taken (not once moved past entry)
            if dir * (p.price_open - p.sl) > 0.0 && risk > 0.0 {
                v["r_multiple"] = num(dir * (p.price_current - p.price_open) / risk, 2);
            }
        }
        if p.tp > 0.0 {
            v["tp_distance"] = num((p.tp - p.price_current).abs(), d);
            if let Some(u) = unit {
                v["pl_at_tp"] = json!(cents(dir * (p.tp - p.price_open) * p.volume * u));
            }
        }
        if let Some(n) = notes.get(&p.ticket) {
            v["note"] = json!(n);
        }
        out.push(v);
    }
    out
}

// ------------------------------------------------------------------ time and sessions

/// Server clock minus UTC, from a tick's time (MT5 times are the broker's wall clock).
pub fn server_offset(tick_ms: i64) -> Option<i64> {
    let d = tick_ms / 1000 - now();
    if d.abs() > 15 * 3600 {
        return None;
    }
    Some(((d as f64) / 1800.0).round() as i64 * 1800)
}

/// Days since 1970-01-01 of the n-th Sunday of a month (n = -1: the last).
fn sunday(y: i64, m: i64, n: i64) -> i64 {
    let first = crate::human::parse_time(&format!("{y:04}-{m:02}-01")).unwrap_or(0) / 86400;
    let dow = (first + 4).rem_euclid(7); // 0 = Sunday
    let first_sun = first + (7 - dow) % 7;
    if n > 0 {
        first_sun + 7 * (n - 1)
    } else {
        let next = crate::human::parse_time(&if m == 12 { format!("{:04}-01-01", y + 1) } else { format!("{y:04}-{:02}-01", m + 1) }).unwrap_or(0) / 86400;
        let mut d = next - 1;
        while (d + 4).rem_euclid(7) != 0 {
            d -= 1;
        }
        d
    }
}

/// Which of the big FX sessions are open at UTC time `t`.
pub fn sessions(t: i64) -> Vec<&'static str> {
    let day = t.div_euclid(86400);
    let h = t.rem_euclid(86400) as f64 / 3600.0;
    let year = crate::human::fmt_time(t)[..4].parse::<i64>().unwrap_or(1970);
    let us_dst = day >= sunday(year, 3, 2) && day < sunday(year, 11, 1);
    let eu_dst = day >= sunday(year, 3, -1) && day < sunday(year, 10, -1);
    let dow = (day + 4).rem_euclid(7);
    let mut v = vec![];
    if dow == 6 || (dow == 0 && h < 21.0) || (dow == 5 && h >= 22.0) {
        return vec!["weekend"];
    }
    let within = |a: f64, b: f64| if a < b { h >= a && h < b } else { h >= a || h < b };
    if within(21.0, 6.0) {
        v.push("sydney");
    }
    if within(0.0, 9.0) {
        v.push("tokyo");
    }
    let lon = if eu_dst { 7.0 } else { 8.0 };
    if within(lon, lon + 9.0) {
        v.push("london");
    }
    let ny = if us_dst { 12.0 } else { 13.0 };
    if within(ny, ny + 9.0) {
        v.push("new_york");
    }
    v
}

/// `mt5 time`: UTC, the server's clock and offset, open sessions.
pub async fn time_json(c: &Client, symbol: Option<&str>) -> Result<Value> {
    let name = match symbol {
        Some(s) => s.to_string(),
        None => c.symbol("XAUUSD").await.or(c.symbol("EURUSD").await).map(|s| s.name)?,
    };
    let q = c.quote(&name, Duration::from_secs(10)).await.ok();
    let off = q.as_ref().and_then(|q| server_offset(q.time_ms));
    let t = now();
    Ok(json!({
        "utc": iso(t),
        "unix": t,
        "server_time": off.map(|o| crate::human::fmt_time(t + o)),
        "server_utc_offset_h": off.map(|o| o as f64 / 3600.0),
        "note": "bar and tick times are the server clock as unix seconds: subtract the offset for UTC",
        "sessions": sessions(t),
        "last_tick": q.map(|q| json!({ "symbol": q.symbol, "server_time": crate::human::fmt_time(q.time_ms / 1000), "age_s": off.map(|o| t + o - q.time_ms / 1000) })),
    }))
}

// ------------------------------------------------------------------ bars and indicators

/// Bars as `{cols, rows}` with no repeated keys; times optionally ISO.
pub fn bars_compact(bars: &[mt5_client::Candle], digits: Option<u32>, iso_time: bool) -> Value {
    let d = digits.unwrap_or(5);
    let rows: Vec<Value> = bars
        .iter()
        .map(|b| {
            let t = if iso_time { json!(crate::human::fmt_time(b.time)) } else { json!(b.time) };
            json!([t, num(b.open, d), num(b.high, d), num(b.low, d), num(b.close, d), b.tick_volume])
        })
        .collect();
    json!({ "cols": ["time", "open", "high", "low", "close", "volume"], "time_zone": "server clock", "rows": rows })
}

/// One line of indicators for one timeframe.
pub async fn analyze_tf(c: &Client, symbol: &str, tf_name: &str, digits: u32) -> Result<Value> {
    let tf: Timeframe = tf_name.parse()?;
    let bars = c.last_candles(symbol, tf, 600).await?;
    if bars.len() < 30 {
        bail!("{symbol} {tf_name}: only {} bars", bars.len());
    }
    let close: Vec<f64> = bars.iter().map(|b| b.close).collect();
    let high: Vec<f64> = bars.iter().map(|b| b.high).collect();
    let low: Vec<f64> = bars.iter().map(|b| b.low).collect();
    let last = |v: Vec<f64>| v.last().copied().unwrap_or(f64::NAN);
    let (e9, e21, e50, e200) = (last(ta::ema(&close, 9)), last(ta::ema(&close, 21)), last(ta::ema(&close, 50)), last(ta::ema(&close, 200)));
    let rsi = last(ta::rsi(&close, 14));
    let atr = last(ta::atr(&high, &low, &close, 14));
    let n = bars.len();
    let w = &bars[n.saturating_sub(20)..];
    let hi = w.iter().map(|b| b.high).fold(f64::MIN, f64::max);
    let lo = w.iter().map(|b| b.low).fold(f64::MAX, f64::min);
    let cl = close[n - 1];
    let trend = if e21 > e50 && cl > e50 && (e200.is_nan() || e50 > e200) {
        "up"
    } else if e21 < e50 && cl < e50 && (e200.is_nan() || e50 < e200) {
        "down"
    } else {
        "mixed"
    };
    let b = bars[n - 1];
    Ok(json!({
        "tf": tf_name.to_ascii_uppercase(),
        "bar_time": crate::human::fmt_time(b.time),
        "close": num(cl, digits),
        "ema9": num(e9, digits), "ema21": num(e21, digits), "ema50": num(e50, digits), "ema200": num(e200, digits),
        "rsi14": num(rsi, 1),
        "atr14": num(atr, digits),
        "hi20": num(hi, digits), "lo20": num(lo, digits),
        "trend": trend,
        "bar": [num(b.open, digits), num(b.high, digits), num(b.low, digits), num(b.close, digits)],
    }))
}

pub async fn analyze(c: &Client, symbol: &str, tfs: &[String]) -> Result<Value> {
    let s = c.symbol(symbol).await?;
    let mut rows = vec![];
    for tf in tfs {
        rows.push(analyze_tf(c, &s.name, tf, s.digits).await.unwrap_or_else(|e| json!({ "tf": tf, "error": format!("{e:#}") })));
    }
    Ok(json!({ "symbol": s.name, "indicators": rows, "note": "ema/rsi/atr on closed and forming bars; hi20/lo20 = last 20 bars; times are the server clock" }))
}

/// Account, positions, orders, price, last bars, indicators, sessions and near news, at once.
pub async fn snapshot(c: &Client, symbol: &str, tfs: &[String], bars_n: usize) -> Result<Value> {
    let s = c.symbol(symbol).await?;
    let (a, eq, pos, ord) = equity(c).await?;
    let q = c.quote(&s.name, Duration::from_secs(10)).await.ok();
    let off = q.as_ref().and_then(|q| server_offset(q.time_ms));
    let key = acct_key(c);
    let notes = notes(&key);
    let positions = positions_rich(c, pos).await;
    let orders: Vec<Value> = ord
        .iter()
        .map(|o| {
            let mut v = json!({ "ticket": o.ticket, "symbol": o.symbol, "type": o.order_type, "lots": o.volume_current, "price": o.price, "sl": o.sl, "tp": o.tp, "comment": o.comment });
            if let Some(n) = notes.get(&o.ticket) {
                v["note"] = json!(n);
            }
            v
        })
        .collect();
    let tf0: Timeframe = tfs.first().map(String::as_str).unwrap_or("M5").parse()?;
    let bars = c.last_candles(&s.name, tf0, bars_n).await.unwrap_or_default();
    let ind = analyze(c, &s.name, tfs).await?;
    let fl = cents(eq - a.balance - a.credit);
    let ccys = symbol_currencies(c, &s.name).await;
    let news = calendar(&CalendarQuery { impact: "high".into(), hours: 4.0, past_hours: 0.5, currencies: ccys }).await.ok();
    Ok(json!({
        "time": { "utc": iso(now()), "server_utc_offset_h": off.map(|o| o as f64 / 3600.0), "sessions": sessions(now()) },
        "account": { "login": a.login, "name": crate::alerts::account_label(&a.server, a.login), "server": a.server, "real": !a.is_demo, "currency": a.currency, "balance": a.balance, "equity": eq, "floating": fl },
        "quote": q,
        "positions": positions,
        "orders": orders,
        "bars": { "tf": tfs.first().cloned().unwrap_or_else(|| "M5".into()), "data": bars_compact(&bars, Some(s.digits), true) },
        "indicators": ind["indicators"],
        "news": news.map(|n| n["events"].clone()),
    }))
}

async fn symbol_currencies(c: &Client, name: &str) -> Vec<String> {
    match c.symbol_spec(name).await {
        Ok((_, sp)) => {
            let mut v: Vec<String> = [sp.currency_base, sp.currency_profit].into_iter().filter(|x| !x.is_empty()).collect();
            // metals and crypto move on US news
            if v.iter().any(|x| x == "XAU" || x == "XAG" || x == "BTC" || x == "ETH") && !v.iter().any(|x| x == "USD") {
                v.push("USD".into());
            }
            v.dedup();
            v
        }
        Err(_) => vec![],
    }
}

// ------------------------------------------------------------------ wait

#[derive(Debug, Clone)]
enum Cond {
    Candle(String, i64),
    PriceAbove(f64),
    PriceBelow(f64),
    PosClosed(Option<i64>),
    PosOpened,
    OrderGone(Option<i64>),
    EquityBelow(f64),
    EquityAbove(f64),
}

fn parse_cond(s: &str) -> Result<Cond> {
    let s = s.trim().to_ascii_lowercase().replace(' ', "");
    let num = |x: &str| x.parse::<f64>().with_context(|| format!("bad number in {s:?}"));
    let tk = |x: Option<&str>| -> Result<Option<i64>> { x.filter(|x| !x.is_empty()).map(|x| x.parse::<i64>().with_context(|| format!("bad ticket in {s:?}"))).transpose() };
    Ok(if let Some(tf) = s.strip_prefix("candle:").or_else(|| s.strip_prefix("candle-close:")) {
        let t: Timeframe = tf.parse()?;
        let secs = t.seconds() as i64;
        if secs == 0 || secs > 86400 {
            bail!("candle: M1 … D1");
        }
        Cond::Candle(tf.to_ascii_uppercase(), secs)
    } else if let Some(x) = s.strip_prefix("price>") {
        Cond::PriceAbove(num(x)?)
    } else if let Some(x) = s.strip_prefix("price<") {
        Cond::PriceBelow(num(x)?)
    } else if let Some(x) = s.strip_prefix("equity<") {
        Cond::EquityBelow(num(x)?)
    } else if let Some(x) = s.strip_prefix("equity>") {
        Cond::EquityAbove(num(x)?)
    } else if s == "position-opened" || s == "filled" {
        Cond::PosOpened
    } else if let Some(x) = s.strip_prefix("position-closed") {
        Cond::PosClosed(tk(x.strip_prefix(':'))?)
    } else if let Some(x) = s.strip_prefix("order-gone").or_else(|| s.strip_prefix("order-filled")) {
        Cond::OrderGone(tk(x.strip_prefix(':'))?)
    } else {
        bail!("unknown condition {s:?}: candle:M5, price>X, price<X, position-opened, position-closed[:ticket], order-gone[:ticket], equity<X, equity>X")
    })
}

/// Block until one of the conditions happens (or the timeout), then answer in one object.
pub async fn wait(c: &Arc<Client>, symbol: Option<&str>, conds: &[String], timeout: u64) -> Result<Value> {
    let conds: Vec<Cond> = conds.iter().flat_map(|s| s.split(['|', ','])).filter(|s| !s.trim().is_empty()).map(parse_cond).collect::<Result<_>>()?;
    if conds.is_empty() {
        bail!("wait for what? --until candle:M5 | price>X | price<X | position-opened | position-closed[:t] | order-gone[:t] | equity<X | equity>X");
    }
    let needs_sym = conds.iter().any(|c| matches!(c, Cond::Candle(..) | Cond::PriceAbove(_) | Cond::PriceBelow(_)));
    let sym = match symbol {
        Some(s) => Some(c.symbol(s).await?),
        None if needs_sym => bail!("price and candle conditions need a symbol: mt5 wait XAUUSD --until …"),
        None => None,
    };
    let started = std::time::Instant::now();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout.max(1));
    let mut ev = c.events();
    let mut q = None;
    if let Some(s) = &sym {
        q = Some(c.quote(&s.name, Duration::from_secs(10)).await?);
    }
    let (_, eq0, pos0, ord0) = equity(c).await?;
    let pos0: HashMap<i64, Position> = pos0.into_iter().map(|p| (p.ticket, p)).collect();
    let ord0: HashMap<i64, mt5_client::Order> = ord0.into_iter().map(|o| (o.ticket, o)).collect();
    for (k, v) in [("position", conds.iter().find_map(|c| if let Cond::PosClosed(Some(t)) = c { Some(*t) } else { None })), ("order", conds.iter().find_map(|c| if let Cond::OrderGone(Some(t)) = c { Some(*t) } else { None }))] {
        if let Some(t) = v {
            let there = if k == "position" { pos0.contains_key(&t) } else { ord0.contains_key(&t) };
            if !there {
                bail!("no open {k} {t}");
            }
        }
    }
    // the bar open now, by the server's clock
    let off = q.as_ref().and_then(|q| server_offset(q.time_ms)).unwrap_or(0);
    let candle_end: Vec<(String, i64)> = conds
        .iter()
        .filter_map(|c| if let Cond::Candle(n, secs) = c { Some((n.clone(), ((now() + off) / secs) * secs + secs)) } else { None })
        .collect();
    let base = |what: &str, cond: String| json!({ "event": what, "condition": cond, "waited_s": started.elapsed().as_secs(), "utc": iso(now()) });
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut last_eq = eq0;
    loop {
        // price conditions on the latest quote
        if let (Some(qq), Some(s)) = (&q, &sym) {
            for cd in &conds {
                let hit = match cd {
                    Cond::PriceAbove(x) if qq.bid >= *x => Some(format!("price>{x}")),
                    Cond::PriceBelow(x) if qq.bid <= *x => Some(format!("price<{x}")),
                    _ => None,
                };
                if let Some(h) = hit {
                    let mut v = base(if h.contains('>') { "price_above" } else { "price_below" }, h);
                    v["symbol"] = json!(s.name);
                    v["bid"] = json!(qq.bid);
                    v["ask"] = json!(qq.ask);
                    return Ok(v);
                }
            }
        }
        tokio::select! {
            e = ev.recv() => match e {
                Some(Event::Tick(t)) if sym.as_ref().is_some_and(|s| s.name == t.symbol) => { q = Some(t); continue; }
                Some(Event::Transaction(_)) => {}
                Some(Event::Disconnected) | None => bail!("connection lost while waiting"),
                _ => continue,
            },
            _ = tick.tick() => {}
            _ = tokio::time::sleep_until(deadline) => {
                let mut v = base("timeout", format!("{timeout}s"));
                v["equity"] = json!(last_eq);
                if let Some(qq) = &q { v["bid"] = json!(qq.bid); v["ask"] = json!(qq.ask); }
                return Ok(v);
            }
        }
        // positions, orders, equity, candles
        let (_, eq, pos, ord) = match equity(c).await {
            Ok(x) => x,
            Err(_) => continue,
        };
        last_eq = eq;
        for cd in &conds {
            match cd {
                Cond::EquityBelow(x) if eq <= *x => {
                    let mut v = base("equity_below", format!("equity<{x}"));
                    v["equity"] = json!(eq);
                    return Ok(v);
                }
                Cond::EquityAbove(x) if eq >= *x => {
                    let mut v = base("equity_above", format!("equity>{x}"));
                    v["equity"] = json!(eq);
                    return Ok(v);
                }
                Cond::PosOpened => {
                    if let Some(p) = pos.iter().find(|p| !pos0.contains_key(&p.ticket)) {
                        let mut v = base("position_opened", "position-opened".into());
                        v["position"] = serde_json::to_value(p)?;
                        return Ok(v);
                    }
                }
                Cond::PosClosed(t) => {
                    let gone: Vec<&Position> = pos0.values().filter(|p| t.map_or(true, |t| t == p.ticket) && !pos.iter().any(|x| x.ticket == p.ticket)).collect();
                    if let Some(p) = gone.first() {
                        let mut v = base("position_closed", format!("position-closed{}", t.map(|t| format!(":{t}")).unwrap_or_default()));
                        v["position"] = json!({ "ticket": p.ticket, "symbol": p.symbol, "side": p.side, "volume": p.volume, "price_open": p.price_open, "sl": p.sl, "tp": p.tp });
                        if let Ok((deals, _)) = c.history(now() - 3 * 86400, now() + 86400).await {
                            let ds: Vec<_> = deals.iter().filter(|d| d.position_id == p.ticket && matches!(d.entry, 1 | 3)).collect();
                            if let Some(d) = ds.last() {
                                v["close_price"] = json!(d.price);
                                v["profit"] = json!(cents(ds.iter().map(|d| d.profit).sum::<f64>()));
                                v["reason"] = json!(if d.comment.starts_with("[sl") { "sl" } else if d.comment.starts_with("[tp") { "tp" } else if d.comment.starts_with("[so") { "stop_out" } else { "close" });
                            }
                        }
                        return Ok(v);
                    }
                }
                Cond::OrderGone(t) => {
                    let gone: Vec<&mt5_client::Order> = ord0.values().filter(|o| t.map_or(true, |t| t == o.ticket) && !ord.iter().any(|x| x.ticket == o.ticket)).collect();
                    if let Some(o) = gone.first() {
                        let filled = pos.iter().find(|p| p.ticket == o.ticket);
                        let mut v = base(if filled.is_some() { "order_filled" } else { "order_gone" }, format!("order-gone{}", t.map(|t| format!(":{t}")).unwrap_or_default()));
                        v["order"] = json!({ "ticket": o.ticket, "symbol": o.symbol, "type": o.order_type, "price": o.price });
                        if let Some(p) = filled {
                            v["position"] = serde_json::to_value(p)?;
                        }
                        return Ok(v);
                    }
                }
                _ => {}
            }
        }
        if let Some(s) = &sym {
            let srv = now() + off;
            for (name, end) in &candle_end {
                if srv >= end + 1 {
                    let tf: Timeframe = name.parse()?;
                    let bars = c.last_candles(&s.name, tf, 3).await.unwrap_or_default();
                    let closed = bars.iter().rev().find(|b| b.time < *end);
                    let mut v = base("candle_closed", format!("candle:{name}"));
                    v["symbol"] = json!(s.name);
                    if let Some(b) = closed {
                        v["bar"] = json!({ "time": crate::human::fmt_time(b.time), "open": b.open, "high": b.high, "low": b.low, "close": b.close, "volume": b.tick_volume });
                    }
                    if let Some(qq) = &q {
                        v["bid"] = json!(qq.bid);
                        v["ask"] = json!(qq.ask);
                    }
                    return Ok(v);
                }
            }
        }
    }
}

// ------------------------------------------------------------------ trades and stats

/// Deals grouped into trades (entry → exits → P/L), oldest first.
pub fn trades(deals: &[mt5_client::Deal], orders: &[mt5_client::Order], notes: &HashMap<i64, String>) -> Vec<Value> {
    let mut by: BTreeMap<i64, Vec<&mt5_client::Deal>> = BTreeMap::new();
    for d in deals.iter().filter(|d| !d.symbol.is_empty() && d.position_id != 0) {
        by.entry(d.position_id).or_default().push(d);
    }
    let mut out = vec![];
    for (pid, ds) in by {
        let Some(inn) = ds.iter().find(|d| d.entry == 0) else { continue };
        let exits: Vec<&&mt5_client::Deal> = ds.iter().filter(|d| matches!(d.entry, 1 | 3)).collect();
        if exits.is_empty() {
            continue; // still open
        }
        let vol: f64 = exits.iter().map(|d| d.volume).sum();
        let close = exits.iter().map(|d| d.price * d.volume).sum::<f64>() / vol.max(1e-12);
        let profit: f64 = ds.iter().map(|d| d.profit).sum();
        let first_sl = orders.iter().find(|o| o.ticket == inn.order).map(|o| o.sl).filter(|s| *s > 0.0);
        let dir = if inn.side == "BUY" { 1.0 } else { -1.0 };
        let r = first_sl.and_then(|sl| {
            let risk = (inn.price - sl).abs();
            (risk > 0.0).then(|| (dir * (close - inn.price) / risk * 100.0).round() / 100.0)
        });
        let last = exits.last().unwrap();
        let reason = if last.comment.starts_with("[sl") {
            "sl"
        } else if last.comment.starts_with("[tp") {
            "tp"
        } else if last.comment.starts_with("[so") {
            "stop_out"
        } else {
            "close"
        };
        let mut v = json!({
            "position": pid, "symbol": inn.symbol, "side": inn.side, "volume": inn.volume,
            "open_time": crate::human::fmt_time(inn.time as i64), "open_price": inn.price,
            "close_time": crate::human::fmt_time(last.time as i64), "close_price": (close * 1e5).round() / 1e5,
            "profit": cents(profit), "r": r, "initial_sl": first_sl, "reason": reason, "comment": inn.comment,
        });
        if let Some(n) = notes.get(&pid).or_else(|| notes.get(&inn.order)) {
            v["note"] = json!(n);
        }
        out.push(v);
    }
    out
}

/// Win rate, expectancy, profit factor, drawdown, by setup (comment).
pub fn stats(tr: &[Value]) -> Value {
    fn block(tr: &[&Value]) -> Value {
        let p: Vec<f64> = tr.iter().map(|t| t["profit"].as_f64().unwrap_or(0.0)).collect();
        let n = p.len();
        let wins: Vec<f64> = p.iter().copied().filter(|x| *x > 0.0).collect();
        let losses: Vec<f64> = p.iter().copied().filter(|x| *x < 0.0).collect();
        let gp: f64 = wins.iter().sum::<f64>() + 0.0; // an empty sum is -0.0
        let gl: f64 = -losses.iter().sum::<f64>() + 0.0;
        let rs: Vec<f64> = tr.iter().filter_map(|t| t["r"].as_f64()).collect();
        let (mut eq, mut peak, mut dd) = (0.0f64, 0.0f64, 0.0f64);
        for x in &p {
            eq += x;
            peak = peak.max(eq);
            dd = dd.max(peak - eq);
        }
        json!({
            "trades": n,
            "wins": wins.len(), "losses": losses.len(),
            "win_rate": if n > 0 { json!((wins.len() as f64 / n as f64 * 1000.0).round() / 10.0) } else { Value::Null },
            "net": cents(p.iter().sum()),
            "avg_win": if wins.is_empty() { Value::Null } else { json!(cents(gp / wins.len() as f64)) },
            "avg_loss": if losses.is_empty() { Value::Null } else { json!(cents(-gl / losses.len() as f64)) },
            "expectancy": if n > 0 { json!(cents(p.iter().sum::<f64>() / n as f64)) } else { Value::Null },
            "profit_factor": if gl > 0.0 { json!((gp / gl * 100.0).round() / 100.0) } else { Value::Null },
            "avg_r": if rs.is_empty() { Value::Null } else { json!((rs.iter().sum::<f64>() / rs.len() as f64 * 100.0).round() / 100.0) },
            "trades_with_r": rs.len(),
            "max_drawdown": cents(dd),
        })
    }
    let all: Vec<&Value> = tr.iter().collect();
    let mut by: BTreeMap<String, Vec<&Value>> = BTreeMap::new();
    for t in tr {
        let c = t["comment"].as_str().unwrap_or("").trim();
        // the client-id tag is not part of the setup name
        let c = c.split(' ').filter(|w| !(w.starts_with("cid") && w.len() == 11)).collect::<Vec<_>>().join(" ");
        let c = if c.is_empty() || c.starts_with("cid") { "(no comment)".to_string() } else { c };
        by.entry(c).or_default().push(t);
    }
    let mut v = block(&all);
    v["by_comment"] = json!(by.into_iter().map(|(k, v)| (k, block(&v))).collect::<Map<String, Value>>());
    v
}

// ------------------------------------------------------------------ economic calendar

pub struct CalendarQuery {
    /// high | medium | low | all
    pub impact: String,
    pub hours: f64,
    pub past_hours: f64,
    pub currencies: Vec<String>,
}

/// Parse `2026-12-03T08:30:00-05:00` into unix seconds (UTC).
fn parse_iso_offset(s: &str) -> Option<i64> {
    let (main, sign, off) = if let Some(i) = s.rfind(['+', '-']).filter(|i| *i > 10) { (&s[..i], if &s[i..i + 1] == "-" { -1 } else { 1 }, &s[i + 1..]) } else { (s.trim_end_matches('Z'), 1, "00:00") };
    let t = crate::human::parse_time(main)?;
    let (h, m) = off.split_once(':').unwrap_or((off, "0"));
    let o = h.parse::<i64>().ok()? * 3600 + m.parse::<i64>().ok()? * 60;
    Some(t - sign * o)
}

/// This week's calendar (ForexFactory's public feed), cached for an hour; an old copy is used
/// when the feed cannot be reached.
async fn calendar_feed() -> Result<(Vec<Value>, bool, i64)> {
    let path = accounts::base().join("cache").join("calendar.json");
    let cached: Option<(i64, Vec<Value>)> = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str::<Value>(&t).ok()).and_then(|v| Some((v["fetched"].as_i64()?, v["events"].as_array()?.clone())));
    if let Some((t, ev)) = &cached {
        if now() - t < 3600 {
            return Ok((ev.clone(), false, *t));
        }
    }
    let fetched = async {
        let r = reqwest::Client::builder().user_agent("mt5-rust").timeout(Duration::from_secs(15)).build()?.get("https://nfs.faireconomy.media/ff_calendar_thisweek.json").send().await?;
        if !r.status().is_success() {
            bail!("calendar feed answered {}", r.status());
        }
        let v: Vec<Value> = r.json().await?;
        Ok::<_, anyhow::Error>(v)
    }
    .await;
    match fetched {
        Ok(ev) => {
            if let Some(d) = path.parent() {
                let _ = std::fs::create_dir_all(d);
            }
            let _ = std::fs::write(&path, json!({ "fetched": now(), "events": ev }).to_string());
            Ok((ev, false, now()))
        }
        Err(e) => match cached {
            Some((t, ev)) => Ok((ev, true, t)),
            None => Err(e.context("economic calendar unavailable")),
        },
    }
}

pub async fn calendar(q: &CalendarQuery) -> Result<Value> {
    let (feed, stale, fetched) = calendar_feed().await?;
    let t = now();
    let want_imp: Vec<&str> = match q.impact.to_ascii_lowercase().as_str() {
        "high" => vec!["High"],
        "medium" => vec!["High", "Medium"],
        "low" | "all" => vec!["High", "Medium", "Low", "Holiday"],
        x => bail!("--impact high | medium | low, got {x}"),
    };
    let ccys: Vec<String> = q.currencies.iter().map(|c| c.to_ascii_uppercase()).collect();
    let mut events: Vec<Value> = feed
        .iter()
        .filter_map(|e| {
            let at = parse_iso_offset(e["date"].as_str()?)?;
            let imp = e["impact"].as_str().unwrap_or("");
            let ccy = e["country"].as_str().unwrap_or("");
            let mins = (at - t) / 60;
            let in_window = at >= t - (q.past_hours * 3600.0) as i64 && at <= t + (q.hours * 3600.0) as i64;
            (in_window && want_imp.contains(&imp) && (ccys.is_empty() || ccys.iter().any(|c| c == ccy))).then(|| {
                json!({ "utc": iso(at), "in_minutes": mins, "currency": ccy, "impact": imp, "title": e["title"], "forecast": e["forecast"], "previous": e["previous"] })
            })
        })
        .collect();
    events.sort_by_key(|e| e["in_minutes"].as_i64().unwrap_or(0));
    Ok(json!({ "events": events, "source": "ForexFactory weekly feed (this week only)", "fetched_utc": iso(fetched), "stale": stale }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_offsets() {
        assert_eq!(parse_iso_offset("2026-12-03T08:30:00-05:00"), crate::human::parse_time("2026-12-03 13:30"));
        assert_eq!(parse_iso_offset("2026-12-03T08:30:00+01:00"), crate::human::parse_time("2026-12-03 07:30"));
        assert_eq!(iso(crate::human::parse_time("2026-12-03 07:30").unwrap()), "2026-12-03T07:30:00Z");
    }

    #[test]
    fn conditions() {
        assert!(matches!(parse_cond("price>3722").unwrap(), Cond::PriceAbove(x) if x == 3722.0));
        assert!(matches!(parse_cond("candle:m5").unwrap(), Cond::Candle(_, 300)));
        assert!(matches!(parse_cond("position-closed:42").unwrap(), Cond::PosClosed(Some(42))));
        assert!(matches!(parse_cond("position-closed").unwrap(), Cond::PosClosed(None)));
        assert!(matches!(parse_cond("equity<508").unwrap(), Cond::EquityBelow(x) if x == 508.0));
        assert!(parse_cond("nonsense").is_err());
    }

    #[test]
    fn sizing() {
        let spec = mt5_client::SymbolSpec { contract_size: 1.0, trade_mode: 4, volume_min: 0.01, volume_max: 200.0, volume_step: 0.01, point: 0.001, tick_size: 0.001, currency_base: "XAU".into(), currency_profit: "USD".into(), currency_margin: "XAU".into() };
        // cent gold: 1 lot × 1.0 move = 100 USC; risk 100 USC with a 10.0 stop → 0.1 lots
        assert_eq!(lots_for(100.0, 10.0, 100.0, &spec), 0.1);
        assert_eq!(lots_for(99.0, 10.0, 100.0, &spec), 0.09);
        assert_eq!(parse_risk("1%", 1111.7).unwrap(), 11.117);
        assert_eq!(parse_risk("50", 0.0).unwrap(), 50.0);
        assert!(parse_risk("-1", 10.0).is_err());
    }

    #[test]
    fn session_hours() {
        // Wednesday 2026-12-02 (winter): 14:00 UTC → London and New York
        let t = crate::human::parse_time("2026-12-02 14:00").unwrap();
        assert_eq!(sessions(t), vec!["london", "new_york"]);
        let t = crate::human::parse_time("2026-12-02 02:00").unwrap();
        assert_eq!(sessions(t), vec!["sydney", "tokyo"]);
        let t = crate::human::parse_time("2026-12-05 12:00").unwrap(); // Saturday
        assert_eq!(sessions(t), vec!["weekend"]);
    }

    #[test]
    fn tags() {
        assert_eq!(cid_tag("abc").len(), 11);
        assert!(with_tag("pullback to EMA200 on H1 uptrend now", &cid_tag("x")).chars().count() <= 31);
    }
}

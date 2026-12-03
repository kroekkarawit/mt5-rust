//! Guards: safety rules the background session enforces on its own account, so they keep
//! working after the program (or AI agent) that set them has gone. They do not decide trades;
//! they only cancel, move a stop or close: one-cancels-other, breakeven, trailing stop, and an
//! equity floor that closes everything.
//!
//! Stored in `~/.config/mt5-rust/guards/<login@server>.json`; checked every second.

use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use mt5_client::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{accounts, ea::ClientFn, now, Ctx, Out};

#[derive(Subcommand, Clone, Debug)]
pub enum GuardCmd {
    /// Rules in force, and what they did lately
    List,
    /// One-cancels-other: when either pending order fills or goes, cancel the other
    Oco { a: i64, b: i64 },
    /// Move the stop to entry (+offset) once price has gone --at-r R (multiples of the risk to the
    /// current stop) or reached --at-price
    Breakeven {
        ticket: i64,
        #[arg(long, conflicts_with = "at_price")]
        at_r: Option<f64>,
        #[arg(long)]
        at_price: Option<f64>,
        /// Price distance beyond entry to put the stop (locks a little profit)
        #[arg(long, default_value_t = 0.0)]
        offset: f64,
    },
    /// Trailing stop: keep the stop --distance behind the price, only ever tighter
    Trail {
        ticket: i64,
        /// Price distance (e.g. 5.0 on gold)
        #[arg(long)]
        distance: f64,
        /// Start trailing only after R multiples of profit (risk = distance to the stop now)
        #[arg(long, conflicts_with = "start_price")]
        start_r: Option<f64>,
        #[arg(long)]
        start_price: Option<f64>,
        /// Smallest move of the stop (default: a tenth of the distance)
        #[arg(long)]
        step: Option<f64>,
    },
    /// When equity falls to this, cancel every pending order and close every position
    EquityFloor {
        amount: f64,
        /// Only cancel orders; leave positions open
        #[arg(long)]
        keep_positions: bool,
        /// Only close positions; leave pending orders
        #[arg(long)]
        keep_orders: bool,
    },
    /// Remove a rule by id, or `all`
    Remove { id: String },
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Kind {
    Oco { a: i64, b: i64 },
    Breakeven { ticket: i64, trigger: f64, sl_to: f64 },
    Trail { ticket: i64, distance: f64, start: Option<f64>, step: f64 },
    EquityFloor { floor: f64, close_positions: bool, cancel_orders: bool },
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Rule {
    id: String,
    #[serde(flatten)]
    kind: Kind,
    /// set with --live: may trade on a real account
    live: bool,
    created: i64,
    #[serde(default)]
    last_action: i64,
    #[serde(default)]
    failures: u32,
}

#[derive(Serialize, Deserialize, Default)]
struct File {
    next: u64,
    rules: Vec<Rule>,
}

pub struct Guards {
    path: PathBuf,
    log_path: PathBuf,
    client: ClientFn,
    trade_lock: Arc<tokio::sync::Mutex<()>>,
    label: String,
    file: StdMutex<File>,
}

fn round_to(x: f64, digits: u32) -> f64 {
    let k = 10f64.powi(digits as i32);
    (x * k).round() / k
}

impl Guards {
    pub fn new(account_key: &str, client: ClientFn, trade_lock: Arc<tokio::sync::Mutex<()>>) -> Arc<Guards> {
        let dir = accounts::base().join("guards");
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(format!("{account_key}.json"));
        let log_path = dir.join(format!("{account_key}.log"));
        let file = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let label = account_key.split_once('@').and_then(|(l, s)| Some(crate::alerts::account_label(s, l.parse().ok()?))).unwrap_or_else(|| account_key.to_string());
        let g = Arc::new(Guards { path, log_path, client, trade_lock, label, file: StdMutex::new(file) });
        tokio::spawn(run(g.clone()));
        g
    }

    fn save(&self, f: &File) {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let tmp = self.path.with_extension("tmp");
        let ok = (|| -> std::io::Result<()> {
            let mut o = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&tmp)?;
            o.write_all(serde_json::to_string_pretty(f).unwrap_or_default().as_bytes())?;
            o.sync_all()?;
            std::fs::rename(&tmp, &self.path)
        })();
        if let Err(e) = ok {
            tracing::error!("cannot save guards: {e}");
        }
    }

    fn log(&self, msg: &str, alert: bool) {
        use std::io::Write;
        tracing::info!("guard: {msg}");
        let t = now();
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.log_path) {
            let _ = f.write_all(format!("{}:{:02} UTC  {msg}\n", crate::human::fmt_time(t), t % 60).as_bytes());
        }
        if alert {
            crate::alerts::notify(&self.label, "guard", "🛡 Guard".into(), msg.to_string());
        }
    }

    fn recent_log(&self, n: usize) -> Vec<String> {
        let t = std::fs::read_to_string(&self.log_path).unwrap_or_default();
        let lines: Vec<&str> = t.lines().collect();
        lines[lines.len().saturating_sub(n)..].iter().map(|s| s.to_string()).collect()
    }

    fn add(&self, kind: Kind, live: bool) -> Rule {
        let mut f = self.file.lock().unwrap();
        f.next += 1;
        let r = Rule { id: format!("g{}", f.next), kind, live, created: now(), last_action: 0, failures: 0 };
        f.rules.push(r.clone());
        self.save(&f);
        drop(f);
        self.log(&format!("{} added: {}", r.id, describe(&r.kind)), false);
        r
    }

    fn finish(&self, id: &str, why: &str, alert: bool) {
        let mut f = self.file.lock().unwrap();
        f.rules.retain(|r| r.id != id);
        self.save(&f);
        drop(f);
        self.log(&format!("{id} done: {why}"), alert);
    }

    fn touch(&self, id: &str, failed: bool) {
        let mut f = self.file.lock().unwrap();
        if let Some(r) = f.rules.iter_mut().find(|r| r.id == id) {
            r.last_action = now();
            r.failures = if failed { r.failures + 1 } else { 0 };
        }
        self.save(&f);
    }

    /// One trade call under the session's trade lock with the rule's live permission.
    async fn trade<F, Fut>(&self, c: &Arc<Client>, live: bool, f: F) -> Result<mt5_client::TradeOutcome>
    where
        F: FnOnce(Arc<Client>) -> Fut,
        Fut: std::future::Future<Output = mt5_client::Result<mt5_client::TradeOutcome>>,
    {
        struct Reset<'a>(&'a Client);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.allow_live_trading(false);
            }
        }
        let _g = self.trade_lock.lock().await;
        c.allow_live_trading(live);
        let _reset = Reset(c);
        Ok(f(c.clone()).await?)
    }
}

fn describe(k: &Kind) -> String {
    match k {
        Kind::Oco { a, b } => format!("OCO #{a} ⇄ #{b}"),
        Kind::Breakeven { ticket, trigger, sl_to } => format!("breakeven #{ticket}: at {trigger} move the stop to {sl_to}"),
        Kind::Trail { ticket, distance, start, .. } => format!("trail #{ticket} {distance} behind the price{}", start.map(|s| format!(" from {s}")).unwrap_or_default()),
        Kind::EquityFloor { floor, close_positions, cancel_orders } => {
            let what = match (close_positions, cancel_orders) {
                (true, true) => "close all and cancel orders",
                (true, false) => "close all positions",
                (false, true) => "cancel all orders",
                _ => "alert only",
            };
            format!("equity floor {floor}: {what}")
        }
    }
}

fn outcome_text(r: &Result<mt5_client::TradeOutcome>) -> (bool, String) {
    match r {
        Ok(o) if o.ok => (true, "ok".into()),
        Ok(o) => (false, format!("{} {}", o.retcode_name, o.comment)),
        Err(e) => (false, format!("{e:#}")),
    }
}

async fn run(g: Arc<Guards>) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tick.tick().await;
        let rules = g.file.lock().unwrap().rules.clone();
        if rules.is_empty() {
            continue;
        }
        let Ok(c) = (g.client)().await else { continue };
        if let Err(e) = step(&g, &c, rules).await {
            tracing::warn!("guards: {e:#}");
        }
    }
}

async fn step(g: &Guards, c: &Arc<Client>, rules: Vec<Rule>) -> Result<()> {
    let (acct, eq, pos, ord) = crate::agent::equity(c).await?;
    for r in rules {
        // after a failure wait longer each time (10 s, 20 s … 5 min)
        if r.failures > 0 && now() - r.last_action < (10 * r.failures as i64).min(300) {
            continue;
        }
        if !acct.is_demo && !r.live {
            continue; // refused at creation; an old file could still hold one
        }
        match &r.kind {
            Kind::Oco { a, b } => {
                let (ha, hb) = (ord.iter().any(|o| o.ticket == *a), ord.iter().any(|o| o.ticket == *b));
                if ha && hb {
                    continue;
                }
                let (gone, other) = if !ha { (*a, *b) } else { (*b, *a) };
                let filled = pos.iter().any(|p| p.ticket == gone);
                if !ord.iter().any(|o| o.ticket == other) {
                    g.finish(&r.id, "both orders are gone", false);
                    continue;
                }
                let res = g.trade(c, r.live, move |c| async move { c.cancel_order(other).await }).await;
                let (ok, txt) = outcome_text(&res);
                if ok {
                    g.finish(&r.id, &format!("#{gone} {}; cancelled #{other}", if filled { "filled" } else { "went" }), true);
                } else {
                    g.touch(&r.id, true);
                    g.log(&format!("{}: cancelling #{other} failed: {txt}", r.id), r.failures == 0);
                }
            }
            Kind::Breakeven { ticket, trigger, sl_to } => {
                let Some(p) = pos.iter().find(|p| p.ticket == *ticket) else {
                    g.finish(&r.id, &format!("position #{ticket} closed"), false);
                    continue;
                };
                let buy = p.side == "BUY";
                let reached = if buy { p.price_current >= *trigger } else { p.price_current <= *trigger };
                if !reached {
                    continue;
                }
                let already = p.sl > 0.0 && if buy { p.sl >= *sl_to - 1e-9 } else { p.sl <= *sl_to + 1e-9 };
                if already {
                    g.finish(&r.id, &format!("#{ticket} stop already at {}", p.sl), false);
                    continue;
                }
                let (t, sl) = (*ticket, *sl_to);
                let res = g.trade(c, r.live, move |c| async move { c.modify_position(t, Some(sl), None).await }).await;
                let (ok, txt) = outcome_text(&res);
                if ok {
                    g.finish(&r.id, &format!("#{ticket} {} reached {trigger}: stop moved to {sl}", p.symbol), true);
                } else {
                    g.touch(&r.id, true);
                    g.log(&format!("{}: moving #{ticket} stop to {sl} failed: {txt}", r.id), r.failures == 0);
                }
            }
            Kind::Trail { ticket, distance, start, step } => {
                let Some(p) = pos.iter().find(|p| p.ticket == *ticket) else {
                    g.finish(&r.id, &format!("position #{ticket} closed"), false);
                    continue;
                };
                if now() - r.last_action < 3 {
                    continue;
                }
                let buy = p.side == "BUY";
                if let Some(s) = start {
                    if (buy && p.price_current < *s) || (!buy && p.price_current > *s) {
                        continue;
                    }
                }
                let want = round_to(if buy { p.price_current - distance } else { p.price_current + distance }, p.digits);
                let better = p.sl <= 0.0 || if buy { want >= p.sl + step } else { want <= p.sl - step };
                if !better {
                    continue;
                }
                let (t, old) = (*ticket, p.sl);
                let res = g.trade(c, r.live, move |c| async move { c.modify_position(t, Some(want), None).await }).await;
                let (ok, txt) = outcome_text(&res);
                g.touch(&r.id, !ok);
                if ok {
                    // the `trail` alert event is off by default: a stop can move often
                    tracing::info!("guard {}: #{t} stop {old} → {want}", r.id);
                    let _ = append(&g.log_path, &format!("{}: #{t} stop {old} → {want}", r.id));
                    crate::alerts::notify(&g.label, "trail", format!("↗️ Guard {}: trailing stop", r.id), format!("#{t} {} stop {old} → {want}", p.symbol));
                } else {
                    g.log(&format!("{}: trailing #{t} to {want} failed: {txt}", r.id), r.failures == 0);
                }
            }
            Kind::EquityFloor { floor, close_positions, cancel_orders } => {
                if eq > *floor {
                    continue;
                }
                g.log(&format!("{}: equity {eq} reached the floor {floor}", r.id), true);
                let mut failed = vec![];
                if *cancel_orders {
                    for o in &ord {
                        let t = o.ticket;
                        let res = g.trade(c, r.live, move |c| async move { c.cancel_order(t).await }).await;
                        let (ok, txt) = outcome_text(&res);
                        if !ok {
                            failed.push(format!("cancel #{t}: {txt}"));
                        }
                    }
                }
                if *close_positions {
                    for p in &pos {
                        let t = p.ticket;
                        let res = g.trade(c, r.live, move |c| async move { c.close_position(t, None).await }).await;
                        let (ok, txt) = outcome_text(&res);
                        if !ok {
                            failed.push(format!("close #{t}: {txt}"));
                        }
                    }
                }
                if failed.is_empty() {
                    g.finish(&r.id, &format!("equity floor hit at {eq}: {} positions closed, {} orders cancelled", if *close_positions { pos.len() } else { 0 }, if *cancel_orders { ord.len() } else { 0 }), true);
                } else {
                    g.touch(&r.id, true);
                    g.log(&format!("{}: equity floor: {}", r.id, failed.join("; ")), true);
                }
            }
        }
    }
    Ok(())
}

fn append(p: &std::path::Path, msg: &str) -> std::io::Result<()> {
    use std::io::Write;
    let t = now();
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p)?;
    f.write_all(format!("{}:{:02} UTC  {msg}\n", crate::human::fmt_time(t), t % 60).as_bytes())
}

/// `mt5 guard …`, run in the session that owns the account.
pub async fn command(cmd: &GuardCmd, ctx: &Ctx, out: &mut Out) -> Result<i32> {
    let g = ctx.guards.as_ref().context("guards run in the background session: drop --no-daemon")?;
    let c = &ctx.client;
    let acct = c.account_recent(Duration::from_secs(60)).await?;
    let needs_live = |live: bool| -> Result<()> {
        if !acct.is_demo && !live {
            bail!("this is a REAL account: a guard that cancels, moves stops or closes needs --live");
        }
        Ok(())
    };
    let (pos, ord) = c.positions_and_orders().await?;
    let rule = match cmd {
        GuardCmd::List => {
            let rules: Vec<Value> = g.file.lock().unwrap().rules.iter().map(|r| json!({ "id": r.id, "rule": describe(&r.kind), "detail": r.kind, "created": crate::agent::iso(r.created), "failures": r.failures })).collect();
            out.emit(&json!({ "account": acct.login, "rules": rules, "log": g.recent_log(15) })).await?;
            return Ok(0);
        }
        GuardCmd::Remove { id } => {
            let removed = {
                let mut f = g.file.lock().unwrap();
                let before = f.rules.len();
                if id == "all" {
                    f.rules.clear();
                } else {
                    f.rules.retain(|r| &r.id != id);
                }
                g.save(&f);
                before - f.rules.len()
            };
            if removed == 0 {
                bail!("no guard {id} (see `mt5 guard list`)");
            }
            g.log(&format!("removed {id}"), false);
            out.emit(&json!({ "removed": removed })).await?;
            return Ok(0);
        }
        GuardCmd::Oco { a, b } => {
            needs_live(ctx.live)?;
            for t in [a, b] {
                if !ord.iter().any(|o| o.ticket == *t) {
                    bail!("no pending order #{t}");
                }
            }
            if a == b {
                bail!("two different orders");
            }
            Kind::Oco { a: *a, b: *b }
        }
        GuardCmd::Breakeven { ticket, at_r, at_price, offset } => {
            needs_live(ctx.live)?;
            let p = pos.iter().find(|p| p.ticket == *ticket).with_context(|| format!("no open position #{ticket}"))?;
            let dir = if p.side == "BUY" { 1.0 } else { -1.0 };
            let trigger = match (at_r, at_price) {
                (_, Some(x)) => *x,
                (Some(r), None) => {
                    if p.sl <= 0.0 || dir * (p.price_open - p.sl) <= 0.0 {
                        bail!("--at-r needs a stop loss below the entry (buy) / above it (sell); use --at-price");
                    }
                    round_to(p.price_open + dir * r * (p.price_open - p.sl).abs(), p.digits)
                }
                (None, None) => bail!("give --at-r 1 or --at-price <price>"),
            };
            if dir * (trigger - p.price_open) <= 0.0 {
                bail!("the trigger {trigger} must be on the profit side of the entry {}", p.price_open);
            }
            let sl_to = round_to(p.price_open + dir * offset, p.digits);
            Kind::Breakeven { ticket: *ticket, trigger, sl_to }
        }
        GuardCmd::Trail { ticket, distance, start_r, start_price, step } => {
            needs_live(ctx.live)?;
            let p = pos.iter().find(|p| p.ticket == *ticket).with_context(|| format!("no open position #{ticket}"))?;
            if *distance <= 0.0 {
                bail!("--distance must be more than 0");
            }
            let dir = if p.side == "BUY" { 1.0 } else { -1.0 };
            let start = match (start_r, start_price) {
                (_, Some(x)) => Some(*x),
                (Some(r), None) => {
                    if p.sl <= 0.0 || dir * (p.price_open - p.sl) <= 0.0 {
                        bail!("--start-r needs a stop loss on the loss side of the entry; use --start-price");
                    }
                    Some(round_to(p.price_open + dir * r * (p.price_open - p.sl).abs(), p.digits))
                }
                (None, None) => None,
            };
            let pt = 10f64.powi(-(p.digits as i32));
            Kind::Trail { ticket: *ticket, distance: *distance, start, step: step.unwrap_or(distance / 10.0).max(pt) }
        }
        GuardCmd::EquityFloor { amount, keep_positions, keep_orders } => {
            needs_live(ctx.live)?;
            let (_, eq, _, _) = crate::agent::equity(c).await?;
            if *amount >= eq {
                bail!("the floor {amount} is not below the equity now ({eq}): it would act at once");
            }
            Kind::EquityFloor { floor: *amount, close_positions: !keep_positions, cancel_orders: !keep_orders }
        }
    };
    let r = g.add(rule, ctx.live);
    out.emit(&json!({ "ok": true, "id": r.id, "rule": describe(&r.kind), "detail": r.kind, "account": acct.login })).await?;
    Ok(0)
}

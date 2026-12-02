//! Expert advisors that run inside the account's background session (`mt5 daemon`), so they keep
//! trading after the terminal closes and resume after a reconnect or a daemon restart.
//!
//! `mt5 ea start threecandle --symbol XAUUSD --lots 0.01`, `mt5 ea list`, `mt5 ea logs`,
//! `mt5 ea stop`, `mt5 ea backtest`.
//!
//! Each EA is a file `~/.config/mt5-rust/ea/<login>@<server>/<id>.json` (settings + state) with a
//! log next to it. The strategy itself lives in the `mt5-ea` crate and is the same code the
//! backtester runs.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use mt5_client::{Client, Event, Quote, Timeframe};
use mt5_ea::threecandle::{trail, OneShot, Params, Series};
use mt5_ea::{Bar, HOUR_MS};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{accounts, human, Ctx, Out};

mod script;

const COMMENT: &str = "ThreeCandle";
const M1: Timeframe = Timeframe(1);
const H1: Timeframe = Timeframe(0x4001);

#[derive(Subcommand, Clone)]
pub enum EaCmd {
    /// Start an EA in the background session: `threecandle`, or an imported script by name
    Start {
        strategy: String,
        #[arg(long, default_value = "XAUUSD")]
        symbol: String,
        /// Lots per trade (fixed)
        #[arg(long, default_value_t = 0.01)]
        lots: f64,
        /// Refuse any order above this size (default: --lots)
        #[arg(long)]
        max_lots: Option<f64>,
        /// Close the EA's trade and stop for the day when equity falls this % below the day's start
        #[arg(long, default_value_t = 5.0)]
        daily_loss: f64,
        /// Skip an entry when ask − bid is wider than this (price units)
        #[arg(long, default_value_t = 0.5)]
        max_spread: f64,
        /// Paper mode: every decision is made and logged, no order is sent
        #[arg(long)]
        dry_run: bool,
        /// A script input: --set fast=12 --set use_filter=off (`mt5 ea scripts` lists them)
        #[arg(long = "set")]
        set: Vec<String>,
    },
    /// Run the safety checklist on an .eas script (nothing is imported)
    Check { file: PathBuf },
    /// Check an .eas script and keep it for `ea start <name>` / `ea backtest <name>`
    Import {
        file: PathBuf,
        /// Swap a different script already imported under the same name
        #[arg(long)]
        replace: bool,
    },
    /// Imported scripts, with their inputs
    Scripts {
        /// Delete an imported script
        #[arg(long)]
        remove: Option<String>,
    },
    /// Stop EAs (all, or one id). The open trade stays open with its SL unless --close.
    Stop {
        id: Option<String>,
        /// Also close the EA's open trade
        #[arg(long)]
        close: bool,
    },
    /// Start a stopped EA again with its saved settings (and its record so far)
    Resume { id: String },
    /// EAs of this account: settings, state, open trade
    List,
    /// An EA's settings that can be changed, with their current values and limits
    Inputs { id: String },
    /// Change an EA's settings: `mt5 ea set threecandle-xauusdc sl_atr=2 lots=0.02`. A running EA
    /// restarts on the new values (its open trade and record stay).
    Set {
        id: String,
        /// key=value pairs (`mt5 ea inputs <id>` lists the keys)
        #[arg(required = true)]
        values: Vec<String>,
    },
    /// Last lines of an EA's log
    Logs {
        id: Option<String>,
        #[arg(short = 'n', long, default_value_t = 40)]
        lines: usize,
    },
    /// Backtest on this broker's own M1 and H1 history
    Backtest {
        #[arg(default_value = "threecandle")]
        strategy: String,
        #[arg(long, default_value = "XAUUSD")]
        symbol: String,
        /// Days of M1 data (the broker keeps only a few months)
        #[arg(long, default_value_t = 120)]
        days: i64,
        /// Round-trip cost in price units (default: the current spread)
        #[arg(long)]
        cost: Option<f64>,
        /// Walk M1 bars as open-high-low-close instead of open-low-high-close
        #[arg(long)]
        ohlc: bool,
        /// Include every trade
        #[arg(long)]
        trades: bool,
    },
}

// ---------------------------------------------------------------- settings people may change

/// One changeable setting: key, label, kind ("float" | "int" | "bool"), limits.
struct Input {
    key: &'static str,
    label: &'static str,
    kind: &'static str,
    min: f64,
    max: f64,
}

/// The first `HOST_INPUTS` of [`INPUTS`] are the host's limits (any EA, scripts included).
const HOST_INPUTS: usize = 5;

/// What `ea set` may change: risk limits (any EA), then the strategy's own parameters.
const INPUTS: &[Input] = &[
    Input { key: "lots", label: "Lots per trade", kind: "float", min: 0.01, max: 100.0 },
    Input { key: "max_lots", label: "Refuse orders above (lots)", kind: "float", min: 0.01, max: 100.0 },
    Input { key: "daily_loss", label: "Daily loss stop (% of equity)", kind: "float", min: 0.1, max: 100.0 },
    Input { key: "max_spread", label: "Skip entries when spread above", kind: "float", min: 0.0, max: 1e9 },
    Input { key: "dry_run", label: "Dry run (no orders)", kind: "bool", min: 0.0, max: 1.0 },
    Input { key: "sl_atr", label: "Minimum stop (× ATR)", kind: "float", min: 0.1, max: 20.0 },
    Input { key: "trail_start_atr", label: "Trailing starts at profit (× ATR)", kind: "float", min: 0.1, max: 50.0 },
    Input { key: "trail_step_atr", label: "Trailing distance (× ATR)", kind: "float", min: 0.1, max: 50.0 },
    Input { key: "atr_period", label: "ATR period (bars)", kind: "int", min: 2.0, max: 500.0 },
    Input { key: "use_ema", label: "EMA trend filter", kind: "bool", min: 0.0, max: 1.0 },
    Input { key: "ema_period", label: "EMA period (bars)", kind: "int", min: 2.0, max: 1000.0 },
    Input { key: "use_structure", label: "Market structure filter", kind: "bool", min: 0.0, max: 1.0 },
    Input { key: "swing_lookback", label: "Swing lookback (bars)", kind: "int", min: 2.0, max: 500.0 },
    Input { key: "range_lookback", label: "Range lookback (bars)", kind: "int", min: 2.0, max: 500.0 },
    Input { key: "min_displace_atr", label: "Minimum breakout (× ATR)", kind: "float", min: 0.0, max: 20.0 },
    Input { key: "htf_days", label: "Daily trend EMA (days, 0 = off)", kind: "int", min: 0.0, max: 365.0 },
];

/// Current values of every input (settings fields and strategy params side by side).
fn input_values(s: &Settings) -> serde_json::Map<String, Value> {
    let mut m = serde_json::to_value(&s.params).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default();
    for (k, v) in [("lots", json!(s.lots)), ("max_lots", json!(s.max_lots)), ("daily_loss", json!(s.daily_loss)), ("max_spread", json!(s.max_spread)), ("dry_run", json!(s.dry_run))] {
        m.insert(k.into(), v);
    }
    m
}

/// Apply `key=value` pairs to a copy of the settings; every value is checked against its input.
fn apply_inputs(s: &Settings, pairs: &[String]) -> Result<Settings> {
    let mut vals = input_values(s);
    for p in pairs {
        let (k, v) = p.split_once('=').with_context(|| format!("{p:?}: expected key=value"))?;
        let (k, v) = (k.trim(), v.trim());
        let inp = INPUTS.iter().find(|i| i.key == k).with_context(|| format!("unknown setting {k:?}; one of: {}", INPUTS.iter().map(|i| i.key).collect::<Vec<_>>().join(", ")))?;
        let val = match inp.kind {
            "bool" => json!(match v.to_lowercase().as_str() {
                "true" | "on" | "yes" | "1" => true,
                "false" | "off" | "no" | "0" => false,
                _ => bail!("{k}: on or off, not {v:?}"),
            }),
            kind => {
                let x: f64 = v.parse().ok().filter(|x: &f64| x.is_finite()).with_context(|| format!("{k}: a number, not {v:?}"))?;
                if x < inp.min || x > inp.max || (kind == "int" && x.fract() != 0.0) {
                    bail!("{k}: {} from {} to {}, not {v}", if kind == "int" { "a whole number" } else { "a number" }, inp.min, inp.max);
                }
                if kind == "int" { json!(x as i64) } else { json!(x) }
            }
        };
        vals.insert(k.into(), val);
    }
    let f = |k: &str| vals.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    let mut out = s.clone();
    out.lots = f("lots");
    out.max_lots = f("max_lots");
    out.daily_loss = f("daily_loss");
    out.max_spread = f("max_spread");
    out.dry_run = vals.get("dry_run").and_then(Value::as_bool).unwrap_or(s.dry_run);
    if out.lots > out.max_lots {
        bail!("lots {} is above max_lots {}", out.lots, out.max_lots);
    }
    out.params = serde_json::from_value(Value::Object(vals)).context("strategy parameters")?;
    Ok(out)
}

// ---------------------------------------------------------------- persisted state

#[derive(Serialize, Deserialize, Clone)]
struct Settings {
    id: String,
    strategy: String,
    symbol: String,
    lots: f64,
    max_lots: f64,
    daily_loss: f64,
    max_spread: f64,
    live: bool,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    params: Params,
    /// set for an EA that runs an imported script (`strategy` = its name)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    script: Option<script::ScriptRef>,
    enabled: bool,
    created: i64,
}

#[derive(Serialize, Deserialize, Clone, Default)]
struct RunState {
    one_shot: OneShot,
    /// position ticket of the EA's open trade
    ticket: Option<i64>,
    /// an order was sent at this time (ms) and its position is not matched yet
    awaiting_fill: Option<i64>,
    last_hour: Option<i64>,
    day: i64,
    day_start_equity: f64,
    locked: bool,
    losses: u32,
    pause_until: i64,
    trades: u32,
    wins: u32,
    profit: f64,
    #[serde(default)]
    last_decision: Option<String>,
    /// a script's own `ctx.state`
    #[serde(default, skip_serializing_if = "Value::is_null")]
    script_state: Value,
}

#[derive(Serialize, Deserialize, Clone)]
struct Saved {
    settings: Settings,
    state: RunState,
}

/// What `ea list` shows about a running EA beyond its file.
#[derive(Serialize, Clone, Default)]
struct Live {
    connected: bool,
    symbol: Option<String>,
    bid: f64,
    ask: f64,
    equity: f64,
    atr: f64,
    last_decision: Option<String>,
    error: Option<String>,
}

// ---------------------------------------------------------------- host (lives in the daemon)

pub type ClientFn = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Result<Arc<Client>>> + Send>> + Send + Sync>;

pub struct Host {
    dir: PathBuf,
    client: ClientFn,
    trade_lock: Arc<tokio::sync::Mutex<()>>,
    tasks: StdMutex<HashMap<String, (tokio::task::JoinHandle<()>, Arc<StdMutex<Live>>)>>,
    /// account name for alert messages
    label: String,
    /// last "paused" alert per EA: a lasting error retries every few seconds, alert once per 30 min
    paused_alert: StdMutex<HashMap<String, Instant>>,
}

impl Host {
    pub fn new(account_key: &str, client: ClientFn, trade_lock: Arc<tokio::sync::Mutex<()>>) -> Arc<Host> {
        let dir = accounts::base().join("ea").join(account_key);
        let _ = std::fs::create_dir_all(&dir);
        let label = account_key.split_once('@').and_then(|(l, s)| Some(crate::alerts::account_label(s, l.parse().ok()?))).unwrap_or_else(|| account_key.to_string());
        Arc::new(Host { dir, client, trade_lock, tasks: Default::default(), label, paused_alert: Default::default() })
    }

    /// Restart every EA that was running when the daemon stopped.
    pub fn resume(self: &Arc<Self>) {
        for sv in self.saved() {
            if sv.settings.enabled {
                self.log(&sv.settings.id, "session started: resuming");
                self.spawn(sv);
            }
        }
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn saved(&self) -> Vec<Saved> {
        let mut out: Vec<Saved> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| {
                let p = e.path();
                match std::fs::read_to_string(&p).map_err(anyhow::Error::from).and_then(|t| Ok(serde_json::from_str::<Saved>(&t)?)) {
                    Ok(sv) => Some(sv),
                    Err(err) => {
                        // never silently forget an EA (it may own an open trade)
                        tracing::error!("cannot read EA state {}: {err:#}", p.display());
                        None
                    }
                }
            })
            .collect();
        out.sort_by(|a, b| a.settings.id.cmp(&b.settings.id));
        out
    }

    /// Write-then-rename with fsync: a crash or flat battery leaves the old or the new state,
    /// never a torn file (the state holds the ticket of an open trade).
    fn save(&self, sv: &Saved) {
        use std::io::Write;
        let tmp = self.dir.join(format!(".{}.tmp", sv.settings.id));
        let wrote = (|| -> std::io::Result<()> {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(serde_json::to_string_pretty(sv).unwrap_or_default().as_bytes())?;
            f.sync_all()
        })();
        match wrote.and_then(|_| std::fs::rename(&tmp, self.file(&sv.settings.id))) {
            Ok(()) => {
                if let Ok(d) = std::fs::File::open(&self.dir) {
                    let _ = d.sync_all();
                }
            }
            Err(e) => tracing::error!("cannot save EA state {}: {e}", sv.settings.id),
        }
    }

    fn log(&self, id: &str, msg: &str) {
        use std::io::Write;
        tracing::info!(ea = id, "{msg}");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        let secs = format!("{}:{:02}", human::fmt_time(now), now % 60);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join(format!("{id}.log"))) {
            let _ = f.write_all(format!("{secs} UTC  {msg}\n").as_bytes()); // one write: lines never interleave
        }
        if msg.starts_with("paused") {
            let mut m = self.paused_alert.lock().unwrap();
            if m.get(id).is_some_and(|t| t.elapsed() < Duration::from_secs(1800)) {
                return;
            }
            m.insert(id.to_string(), Instant::now());
        }
        if let Some(ev) = crate::alerts::ea_event(msg) {
            let title = match ev {
                "ea" => format!("🤖 EA {id}"),
                "trail" => format!("↗️ EA {id}: trailing stop"),
                _ => format!("⚠️ EA {id}"),
            };
            crate::alerts::notify(&self.label, ev, title, msg.to_string());
        }
    }

    fn spawn(self: &Arc<Self>, sv: Saved) {
        let live = Arc::new(StdMutex::new(Live::default()));
        let id = sv.settings.id.clone();
        let h = tokio::spawn(run(self.clone(), sv, live.clone()));
        if let Some((old, _)) = self.tasks.lock().unwrap().insert(id, (h, live)) {
            old.abort();
        }
    }

    /// The session is shutting down: stop every EA task (they resume on the next start), so
    /// none of them logs in again on its own while the process exits.
    pub fn shutdown(&self) {
        for (_, (h, _)) in self.tasks.lock().unwrap().drain() {
            h.abort();
        }
    }

    fn running(&self, id: &str) -> Option<Arc<StdMutex<Live>>> {
        self.tasks.lock().unwrap().get(id).filter(|(h, _)| !h.is_finished()).map(|(_, l)| l.clone())
    }

    /// One trade call under the session's trade lock, with this EA's live permission.
    async fn trade<T, F, Fut>(&self, c: &Arc<Client>, live: bool, f: F) -> Result<T>
    where
        F: FnOnce(Arc<Client>) -> Fut,
        Fut: Future<Output = mt5_client::Result<T>>,
    {
        struct Reset<'a>(&'a Client);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.allow_live_trading(false); // also when `ea stop` aborts us mid-call
            }
        }
        let _g = self.trade_lock.lock().await;
        c.allow_live_trading(live);
        let _reset = Reset(c);
        Ok(f(c.clone()).await?)
    }
}

// ---------------------------------------------------------------- the EA loop

async fn run(host: Arc<Host>, mut sv: Saved, live: Arc<StdMutex<Live>>) {
    let id = sv.settings.id.clone();
    loop {
        let c = match (host.client)().await {
            Ok(c) => c,
            Err(e) => {
                live.lock().unwrap().error = Some(format!("{e:#}"));
                tokio::time::sleep(Duration::from_secs(15)).await;
                continue;
            }
        };
        live.lock().unwrap().connected = true;
        let r = Runner::new(&host, &c, &mut sv, &live).await;
        let r = match r {
            Ok(mut r) => r.go().await,
            Err(e) => Err(e),
        };
        live.lock().unwrap().connected = false;
        if let Err(e) = r {
            let msg = format!("{e:#}");
            live.lock().unwrap().error = Some(msg.clone());
            host.log(&id, &format!("paused: {msg}; retrying"));
        }
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
}

struct Runner<'a> {
    host: &'a Arc<Host>,
    c: &'a Arc<Client>,
    sv: &'a mut Saved,
    live: &'a Arc<StdMutex<Live>>,
    symbol: String,
    digits: u32,
    series: Series,
    balance: f64,
    last_balance: Instant,
    last_trade_try: Option<Instant>,
    /// position seen gone at this time; settled once history shows its deals
    gone_since: Option<Instant>,
    last_settle_try: Option<Instant>,
    /// the bar's evaluation was put off (spread, rejection, data not ready): try again after this
    retry_at: Option<Instant>,
    /// order comment, also how a sent order's position is recognised
    comment: String,
    script: Option<ScriptRt>,
}

/// A running script: its sandboxed instance and the closed bars it sees.
struct ScriptRt {
    inst: mt5_script::Instance,
    name: String,
    tf: Timeframe,
    tf_ms: i64,
    history: usize,
    bars: mt5_script::Bars,
    /// last script error logged (the same one is not logged every tick)
    last_err: Option<String>,
    /// an entry the server refused this bar: (bar, side, sl, tp), tried again within the window
    pending: Option<(i64, i8, f64, Option<f64>)>,
}

/// Entries only this long into the H1 bar (the strategy and the backtest enter at its open).
const ENTRY_WINDOW_MS: i64 = 5 * 60_000;

impl<'a> Runner<'a> {
    async fn new(host: &'a Arc<Host>, c: &'a Arc<Client>, sv: &'a mut Saved, live: &'a Arc<StdMutex<Live>>) -> Result<Runner<'a>> {
        let sym = c.symbol(&sv.settings.symbol).await?;
        c.subscribe_ticks(&[&sym.name]).await?;
        let (series, rt) = match sv.settings.script.clone() {
            None => (load_series(c, &sym.name, &sv.settings.params, None).await?.0, None),
            Some(r) => {
                let s = script::load(&r.name, Some(&r.sha256))?;
                let point = 10f64.powi(-(sym.digits as i32));
                let mut inst = s.instantiate(&r.inputs, mt5_script::Symbol { name: sym.name.clone(), digits: sym.digits, point }).map_err(|e| anyhow::anyhow!("{e}"))?;
                if !sv.state.script_state.is_null() {
                    if let Err(e) = inst.set_state(&sv.state.script_state) {
                        host.log(&sv.settings.id, &format!("saved script state not usable ({e}); starting with an empty one"));
                    }
                }
                let tf = script::mt5_tf(s.meta.timeframe);
                let (candles, _) = script_bars(c, &sym.name, tf, s.meta.history, None).await?;
                let rt = ScriptRt { inst, name: r.name, tf, tf_ms: s.meta.timeframe.ms(), history: s.meta.history, bars: mt5_script::Bars::new(&candles), last_err: None, pending: None };
                (Series::new(vec![], &sv.settings.params), Some(rt))
            }
        };
        let comment: String = match &rt {
            Some(r) => format!("EAS {}", r.name).chars().take(31).collect(),
            None => COMMENT.into(),
        };
        let a = c.account().await?;
        live.lock().unwrap().symbol = Some(sym.name.clone());
        live.lock().unwrap().error = None;
        Ok(Runner {
            host,
            c,
            sv,
            live,
            symbol: sym.name,
            digits: sym.digits,
            series,
            balance: a.balance + a.credit,
            last_balance: Instant::now(),
            last_trade_try: None,
            gone_since: None,
            last_settle_try: None,
            retry_at: None,
            comment,
            script: rt,
        })
    }

    fn log(&self, msg: &str) {
        self.host.log(&self.sv.settings.id, msg);
    }

    fn save(&self) {
        self.host.save(self.sv);
    }

    async fn go(&mut self) -> Result<()> {
        let mut ev = self.c.events();
        let mut timer = tokio::time::interval(Duration::from_secs(30));
        let mut last: Option<Quote> = None;
        loop {
            tokio::select! {
                e = ev.recv() => match e {
                    Some(Event::Tick(q)) if q.symbol == self.symbol => {
                        self.on_tick(&q).await?;
                        last = Some(q);
                    }
                    Some(Event::Disconnected) | None => bail!("connection lost"),
                    _ => {}
                },
                _ = timer.tick() => {
                    if let Some(q) = last.clone() {
                        // no ticks for a while (quiet market): still settle closed trades
                        self.check_position(&q).await?;
                    }
                }
            }
        }
    }

    async fn refresh_balance(&mut self, force: bool) -> Result<()> {
        if force || self.last_balance.elapsed() > Duration::from_secs(60) {
            let a = self.c.account().await?;
            self.balance = a.balance + a.credit;
            self.last_balance = Instant::now();
        }
        Ok(())
    }

    /// Match the EA's position; settle it when it is gone. Returns (my position, equity).
    async fn check_position(&mut self, q: &Quote) -> Result<(Option<mt5_client::Position>, f64)> {
        let (positions, _) = self.c.positions_and_orders().await?;
        let st = &mut self.sv.state;
        // an order we sent: find its position (ticket = opening order, else newest with our comment)
        if let Some(sent) = st.awaiting_fill {
            let hit = positions
                .iter()
                .filter(|p| p.symbol == self.symbol && (Some(p.ticket) == st.ticket || p.comment.starts_with(&self.comment)))
                .max_by_key(|p| p.time_open);
            if let Some(p) = hit {
                st.ticket = Some(p.ticket);
                st.awaiting_fill = None;
                self.save();
            } else if q.time_ms - sent > 60_000 {
                st.awaiting_fill = None;
                if let Some(t) = st.ticket {
                    // the broker confirmed it: keep the ticket; if it is really gone, history settles it
                    self.save();
                    self.log(&format!("order #{t} was confirmed but its position is not listed yet; following it by ticket"));
                } else {
                    self.save();
                    self.log("order outcome unknown and no position appeared within 60 s; check `mt5 positions`");
                }
            }
        }
        let st = &self.sv.state;
        let mine = st.ticket.and_then(|t| positions.iter().find(|p| p.ticket == t).cloned());
        if let (Some(t), None, None) = (st.ticket, &mine, st.awaiting_fill) {
            let since = *self.gone_since.get_or_insert_with(Instant::now);
            // history is a 30-day request: once every 5 s, not per tick
            if self.last_settle_try.is_none_or(|t| t.elapsed() > Duration::from_secs(5)) {
                self.last_settle_try = Some(Instant::now());
                self.settle(t, since.elapsed() > Duration::from_secs(300)).await?;
            }
        } else {
            self.gone_since = None;
        }
        self.refresh_balance(false).await?;
        let floating: f64 = positions.iter().map(|p| p.profit).sum();
        Ok((mine, self.balance + floating))
    }

    /// The EA's position closed (SL, trailing stop, or by hand): record the result.
    async fn settle(&mut self, ticket: i64, give_up: bool) -> Result<()> {
        let now = crate::now();
        let (deals, _) = self.c.history(now - 30 * 86400, now + 86400).await?;
        let out: Vec<_> = deals.iter().filter(|d| d.position_id == ticket && d.entry != 0).collect();
        if out.is_empty() && !give_up {
            return Ok(()); // history not updated yet
        }
        if out.is_empty() {
            // gone from the position list for 5 min and nothing in history: stop following it,
            // but do not book a result we do not know (it would count as a win)
            self.sv.state.ticket = None;
            self.gone_since = None;
            self.save();
            self.log(&format!("#{ticket} is no longer listed and has no closing deal in history; result not recorded — check `mt5 history`"));
            return Ok(());
        }
        let profit: f64 = out.iter().map(|d| d.profit).sum();
        let st = &mut self.sv.state;
        st.ticket = None;
        st.trades += 1;
        st.profit += profit;
        if profit < 0.0 {
            st.losses += 1;
            if st.losses >= 3 {
                st.losses = 0;
                st.pause_until = out.iter().map(|d| d.time as i64 * 1000).max().unwrap_or(0) + HOUR_MS;
            }
        } else {
            st.wins += 1;
            st.losses = 0;
        }
        let paused = st.pause_until > 0 && st.losses == 0 && profit < 0.0;
        self.gone_since = None;
        self.save();
        self.refresh_balance(true).await?;
        let px = out.last().map(|d| d.price).unwrap_or(0.0);
        self.log(&format!("closed #{ticket} at {px} — profit {profit:+.2}{}", if paused { " — 3 losses in a row: no new entries for 60 min" } else { "" }));
        Ok(())
    }

    async fn on_tick(&mut self, q: &Quote) -> Result<()> {
        {
            let mut l = self.live.lock().unwrap();
            l.bid = q.bid;
            l.ask = q.ask;
        }
        let (mine, equity) = self.check_position(q).await?;
        self.live.lock().unwrap().equity = equity;
        let set = self.sv.settings.clone();
        let p = &set.params;
        let now = q.time_ms;

        // new server day: new daily baseline
        let day = now.div_euclid(86_400_000);
        if day != self.sv.state.day {
            if self.sv.state.locked {
                self.log("new day: daily loss lock lifted");
            }
            let st = &mut self.sv.state;
            st.day = day;
            st.day_start_equity = equity;
            st.locked = false;
            self.save();
        }
        if self.script.is_some() {
            self.daily_loss(mine.as_ref(), equity).await;
            return self.script_tick(q, mine.as_ref(), equity).await;
        }

        // trailing stop on the EA's trade
        let k = self.series.bars.len() - 1;
        let atr = self.series.atr[k];
        self.live.lock().unwrap().atr = atr;
        if let Some(pos) = &mine {
            let side = if pos.side == "BUY" { 1 } else { -1 };
            let px = if side > 0 { q.bid } else { q.ask };
            if let Some(nsl) = trail(side, pos.price_open, pos.sl, px, atr, p) {
                let nsl = round(nsl, self.digits);
                let point = 10f64.powi(-(self.digits as i32));
                // steps of at least 0.05 ATR: a modify per new tick high would flood the server
                let step = point.max(0.05 * atr);
                if (pos.sl == 0.0 || (nsl - pos.sl) * side as f64 >= step) && !set.dry_run && self.may_try() {
                    let t = pos.ticket;
                    match self.host.trade(self.c, set.live, move |c| async move { c.modify_position(t, Some(nsl), None).await }).await {
                        Ok(r) if r.ok => self.log(&format!("trailing #{t}: SL {} → {nsl}", pos.sl)),
                        Ok(r) => self.log(&format!("trailing #{t} to {nsl} rejected: {} {}", r.retcode_name, r.comment)),
                        // e.g. the stop was hit a moment ago: keep running, the next tick settles it
                        Err(e) => self.log(&format!("trailing #{t} to {nsl} failed: {e:#}")),
                    }
                }
            }
        }

        self.daily_loss(mine.as_ref(), equity).await;

        // once per H1 bar
        // `now` is the tick's time on the broker's clock, like the bar times (not this computer's)
        let hour = now.div_euclid(HOUR_MS);
        if self.sv.state.last_hour == Some(hour) || self.retry_at.is_some_and(|t| Instant::now() < t) {
            return Ok(());
        }
        let late = now - hour * HOUR_MS;
        if self.sv.state.last_hour.is_none() && !set.dry_run {
            self.sv.state.last_hour = Some(hour);
            self.save();
            self.log("waiting for the next H1 bar");
            return Ok(());
        }
        // put this bar off for a few seconds, or give it up once the entry window has passed
        let retry = |me: &mut Self, why: &str| {
            if late < ENTRY_WINDOW_MS {
                me.retry_at = Some(Instant::now() + Duration::from_secs(10));
                me.live.lock().unwrap().last_decision = Some(format!("waiting: {why}"));
            } else {
                me.retry_at = None;
                me.sv.state.last_hour = Some(hour);
                me.decision(&format!("bar {}: skipped ({why})", human::fmt_time((hour - 1) * 3600)));
            }
        };
        let (series, newest) = match load_series(self.c, &self.symbol, p, Some(hour * HOUR_MS)).await {
            Ok(x) => x,
            Err(e) => {
                retry(self, &format!("H1 bars: {e:#}"));
                return Ok(());
            }
        };
        // the server has no bar for this hour yet: the previous one may not be final
        if newest < hour * HOUR_MS && late < 2 * 60_000 {
            retry(self, "H1 bar not final yet");
            return Ok(());
        }
        self.series = series;
        let k = self.series.bars.len() - 1;
        let bar = self.series.bars[k];
        let st = &self.sv.state;
        if late >= ENTRY_WINDOW_MS && st.last_hour != Some(hour) && !set.dry_run {
            // e.g. the session was down at the bar's open: entering now would not be the strategy
            self.sv.state.last_hour = Some(hour);
            self.decision(&format!("bar {}: skipped ({} min into the bar)", human::fmt_time(bar.t / 1000), late / 60_000));
            return Ok(());
        }
        let st = &self.sv.state;
        let blocked = if st.locked {
            Some("daily loss lock".to_string())
        } else if now < st.pause_until {
            Some("loss cooldown".to_string())
        } else if mine.is_some() || st.awaiting_fill.is_some() || st.ticket.is_some() {
            Some("trade open".to_string())
        } else {
            None
        };
        if let Some(w) = blocked {
            self.retry_at = None;
            self.sv.state.last_hour = Some(hour);
            self.decision(&format!("bar {}: skipped ({w})", human::fmt_time(bar.t / 1000)));
            return Ok(());
        }
        if set.max_spread > 0.0 && q.ask - q.bid > set.max_spread {
            retry(self, &format!("spread {:.3} > {}", q.ask - q.bid, set.max_spread));
            return Ok(());
        }
        self.retry_at = None;
        self.sv.state.last_hour = Some(hour);
        let sig = self.series.signal(k, p);
        let before = self.sv.state.one_shot;
        let fire = self.sv.state.one_shot.update(sig);
        self.save();
        let pattern = self.series.pattern(k);
        let text = match (sig, fire, pattern) {
            (_, Some(_), _) => "signal".to_string(),
            (0, _, 0) => "no pattern".to_string(),
            (0, _, s) => format!("{} pattern filtered out", if s > 0 { "3 green" } else { "3 red" }),
            _ => "same-direction signal already taken".to_string(),
        };
        self.decision(&format!("bar {} closed {} (ATR {:.3}): {text}", human::fmt_time(bar.t / 1000), bar.c, self.series.atr[k]));
        if let Some(side) = fire {
            if !self.place(side, k, q).await? && late < ENTRY_WINDOW_MS {
                // rejected (requote, off quotes, …): the signal stands, try again shortly
                self.sv.state.one_shot = before;
                self.sv.state.last_hour = Some(hour - 1);
                self.retry_at = Some(Instant::now() + Duration::from_secs(10));
                self.save();
            }
        }
        Ok(())
    }

    /// Daily loss limit: lock new entries for the day and close the EA's trade.
    async fn daily_loss(&mut self, mine: Option<&mt5_client::Position>, equity: f64) {
        let set = self.sv.settings.clone();
        let st = &self.sv.state;
        // while a closed trade is unsettled its profit is in neither balance nor floating P/L
        let settled = self.gone_since.is_none();
        if settled && set.daily_loss > 0.0 && st.day_start_equity > 0.0 && equity <= st.day_start_equity * (1.0 - set.daily_loss / 100.0) {
            if !st.locked {
                self.sv.state.locked = true;
                self.save();
                self.log(&format!("daily loss limit: equity {equity:.2} is {:.1}% below the day's start {:.2}; no new trades today", set.daily_loss, self.sv.state.day_start_equity));
            }
            if let Some(pos) = mine.filter(|_| !set.dry_run) {
                if self.may_try() {
                    let t = pos.ticket;
                    let r = self.host.trade(self.c, set.live, move |c| async move { c.close_position(t, None).await }).await;
                    self.log(&format!(
                        "daily loss limit: closing #{t}: {}",
                        match r {
                            Ok(r) if r.ok => "done".to_string(),
                            Ok(r) => format!("{} {}", r.retcode_name, r.comment),
                            Err(e) => format!("{e:#}"),
                        }
                    ));
                }
            }
        }
    }

    /// The script's log lines and an error (each distinct error once) into the EA log.
    fn script_logs(&mut self, err: Option<String>) {
        let Some(rt) = self.script.as_mut() else { return };
        let lines = rt.inst.take_logs();
        let new_err = err.filter(|e| rt.last_err.as_ref() != Some(e));
        if let Some(e) = &new_err {
            rt.last_err = Some(e.clone());
        }
        for l in lines {
            self.log(&format!("script: {l}"));
        }
        if let Some(e) = new_err {
            self.log(&format!("script error (no order sent): {e}"));
        }
    }

    /// One tick for a script EA: `manage` while in a trade, `on_bar` once per closed bar.
    async fn script_tick(&mut self, q: &Quote, mine: Option<&mt5_client::Position>, equity: f64) -> Result<()> {
        use mt5_script::{Decision, Snapshot};
        let set = self.sv.settings.clone();
        let now = q.time_ms;
        let pos = mine.map(|p| mt5_script::Position {
            side: if p.side == "BUY" { mt5_script::Side::Buy } else { mt5_script::Side::Sell },
            entry: p.price_open,
            sl: (p.sl > 0.0).then_some(p.sl),
            tp: (p.tp > 0.0).then_some(p.tp),
            opened_ms: p.time_open as i64 * 1000,
        });

        // manage the open trade on every tick
        if let (Some(p), Some(rt)) = (mine, self.script.as_mut()) {
            if rt.inst.has_manage() && !self.sv.state.locked {
                let snap = Snapshot { bars: &rt.bars, closed: rt.bars.len(), now_ms: now, bid: q.bid, ask: q.ask, position: pos.clone(), equity, can_open: false };
                match rt.inst.manage(&snap) {
                    Ok(d) => {
                        self.script_logs(None);
                        self.script_act(d, p).await;
                    }
                    Err(e) => self.script_logs(Some(e.to_string())),
                }
                self.sv.state.script_state = self.script.as_ref().map(|r| r.inst.state()).unwrap_or_default();
            }
        }

        // once per closed bar of the script's timeframe
        let Some(rt) = self.script.as_ref() else { return Ok(()) };
        let (tf, tf_ms, history, tf_name) = (rt.tf, rt.tf_ms, rt.history, rt.inst.timeframe().name());
        let bar = now.div_euclid(tf_ms);
        if self.sv.state.last_hour == Some(bar) || self.retry_at.is_some_and(|t| Instant::now() < t) {
            return Ok(());
        }
        let late = now - bar * tf_ms;
        let window = ENTRY_WINDOW_MS.min(tf_ms / 2);
        if self.sv.state.last_hour.is_none() && !set.dry_run {
            self.sv.state.last_hour = Some(bar);
            self.save();
            self.log(&format!("waiting for the next {tf_name} bar"));
            return Ok(());
        }
        let retry = |me: &mut Self, why: &str| {
            if late < window {
                me.retry_at = Some(Instant::now() + Duration::from_secs(10));
                me.live.lock().unwrap().last_decision = Some(format!("waiting: {why}"));
            } else {
                me.retry_at = None;
                me.sv.state.last_hour = Some(bar);
                me.decision(&format!("bar {}: skipped ({why})", human::fmt_time((bar - 1) * tf_ms / 1000)));
            }
        };
        // an entry the server refused a moment ago: send it again, do not ask the script twice
        if let Some((b, side, sl, tp)) = self.script.as_mut().and_then(|r| r.pending.take()) {
            if b == bar && late < window && mine.is_none() && !self.sv.state.locked {
                if !self.place_order(side, sl, tp, q, None).await? {
                    if let Some(r) = self.script.as_mut() {
                        r.pending = Some((b, side, sl, tp));
                    }
                    self.retry_at = Some(Instant::now() + Duration::from_secs(10));
                } else {
                    self.retry_at = None;
                }
                return Ok(());
            }
        }
        let (candles, newest) = match script_bars(self.c, &self.symbol, tf, history, Some(bar * tf_ms)).await {
            Ok(x) => x,
            Err(e) => {
                retry(self, &format!("{tf_name} bars: {e:#}"));
                return Ok(());
            }
        };
        if newest < bar * tf_ms && late < 2 * 60_000.min(tf_ms / 2) {
            retry(self, &format!("{tf_name} bar not final yet"));
            return Ok(());
        }
        let last = *candles.last().context("no closed bars")?;
        if late >= window && !set.dry_run {
            self.sv.state.last_hour = Some(bar);
            self.decision(&format!("bar {}: skipped ({} min into the bar)", human::fmt_time(last.t / 1000), late / 60_000));
            return Ok(());
        }
        let st = &self.sv.state;
        let blocked = if st.locked {
            Some("daily loss lock")
        } else if now < st.pause_until {
            Some("loss cooldown")
        } else if mine.is_some() || st.awaiting_fill.is_some() || st.ticket.is_some() {
            Some("trade open")
        } else {
            None
        };
        if blocked.is_none() && set.max_spread > 0.0 && q.ask - q.bid > set.max_spread {
            retry(self, &format!("spread {:.3} > {}", q.ask - q.bid, set.max_spread));
            return Ok(());
        }
        self.retry_at = None;
        self.sv.state.last_hour = Some(bar);
        let rt = self.script.as_mut().expect("script runner");
        rt.bars = mt5_script::Bars::new(&candles);
        let snap = Snapshot { bars: &rt.bars, closed: rt.bars.len(), now_ms: now, bid: q.bid, ask: q.ask, position: pos, equity, can_open: blocked.is_none() };
        let d = rt.inst.on_bar(&snap);
        self.sv.state.script_state = rt.inst.state();
        let head = format!("bar {} closed {}", human::fmt_time(last.t / 1000), last.c);
        let d = match d {
            Ok(d) => {
                self.script_logs(None);
                d
            }
            Err(e) => {
                self.script_logs(Some(e.to_string()));
                self.decision(&format!("{head}: script error"));
                return Ok(());
            }
        };
        let text = match &d {
            Decision::None => blocked.map(|b| format!("nothing ({b})")).unwrap_or_else(|| "nothing".into()),
            Decision::Open { side, sl, tp } => format!("{side:?} signal, SL {sl}{}", tp.map(|t| format!(" TP {t}")).unwrap_or_default()),
            Decision::Close => "close".into(),
            Decision::Modify { sl, tp } => format!("modify SL {sl:?} TP {tp:?}"),
        };
        self.decision(&format!("{head}: {text}"));
        match (d, mine) {
            (Decision::Open { side, sl, tp }, None) if blocked.is_none() => {
                let dir = side.dir();
                if !self.place_order(dir, sl, tp, q, None).await? && late < window {
                    if let Some(r) = self.script.as_mut() {
                        r.pending = Some((bar, dir, sl, tp));
                    }
                    self.sv.state.last_hour = Some(bar - 1);
                    self.retry_at = Some(Instant::now() + Duration::from_secs(10));
                }
            }
            (d @ (Decision::Close | Decision::Modify { .. }), Some(p)) => self.script_act(d, p).await,
            _ => {}
        }
        self.save();
        Ok(())
    }

    /// Carry out a script's close / modify on the EA's trade (nothing in dry run).
    async fn script_act(&mut self, d: mt5_script::Decision, p: &mt5_client::Position) {
        use mt5_script::Decision;
        let set = self.sv.settings.clone();
        let t = p.ticket;
        let point = 10f64.powi(-(self.digits as i32));
        match d {
            Decision::Close => {
                if set.dry_run || !self.may_try() {
                    return;
                }
                let r = self.host.trade(self.c, set.live, move |c| async move { c.close_position(t, None).await }).await;
                self.log(&format!("script closes #{t}: {}", trade_text(r)));
            }
            Decision::Modify { sl, tp } => {
                let sl = sl.map(|x| round(x, self.digits)).filter(|x| (x - p.sl).abs() >= point / 2.0);
                let tp = tp.map(|x| round(x, self.digits)).filter(|x| (x - p.tp).abs() >= point / 2.0);
                if (sl.is_none() && tp.is_none()) || set.dry_run || !self.may_try() {
                    return;
                }
                let r = self.host.trade(self.c, set.live, move |c| async move { c.modify_position(t, sl, tp).await }).await;
                self.log(&format!("script moves #{t}{}{}: {}", sl.map(|x| format!(" SL {} → {x}", p.sl)).unwrap_or_default(), tp.map(|x| format!(" TP {} → {x}", p.tp)).unwrap_or_default(), trade_text(r)));
            }
            _ => {}
        }
    }

    fn decision(&mut self, msg: &str) {
        self.live.lock().unwrap().last_decision = Some(msg.to_string());
        self.sv.state.last_decision = Some(msg.to_string());
        self.save();
        self.log(msg);
    }

    /// At most one trade request every 3 s, so a rejected modify/close is not hammered per tick.
    fn may_try(&mut self) -> bool {
        if self.last_trade_try.is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
            return false;
        }
        self.last_trade_try = Some(Instant::now());
        true
    }

    /// Send the entry. `Ok(false)` = the server refused it (nothing opened, may retry).
    async fn place(&mut self, side: i8, k: usize, q: &Quote) -> Result<bool> {
        let entry = if side > 0 { q.ask } else { q.bid };
        let sl = self.series.initial_sl(k, side, entry, &self.sv.settings.params);
        self.place_order(side, sl, None, q, Some(self.series.atr[k])).await
    }

    /// Send a market entry with its stop (and target); the volume is always the EA's fixed lots.
    /// `Ok(false)` = the server refused it (nothing opened, may retry).
    async fn place_order(&mut self, side: i8, sl: f64, tp: Option<f64>, q: &Quote, atr: Option<f64>) -> Result<bool> {
        let set = self.sv.settings.clone();
        if set.lots > set.max_lots {
            self.log(&format!("refused: {} lots is above the {} cap", set.lots, set.max_lots));
            return Ok(true);
        }
        let entry = if side > 0 { q.ask } else { q.bid };
        let mut sl = sl;
        let tp = tp.map(|x| round(x, self.digits)).filter(|&x| (x - entry) * side as f64 > 0.0).unwrap_or(0.0);
        let risk = |r: f64| match atr {
            Some(a) if a > 0.0 => format!("risk {r:.3} = {:.2} ATR", r / a),
            _ => format!("risk {r:.3}"),
        };
        let tp_text = if tp > 0.0 { format!(" TP {tp}") } else { String::new() };
        let point = 10f64.powi(-(self.digits as i32));
        // keep the stop beyond the closing quote, rounded away from the price
        sl = if side > 0 { floor(sl.min(q.bid - point), self.digits) } else { ceil(sl.max(q.ask + point), self.digits) };
        let dir = if side > 0 { "buy" } else { "sell" };
        let (sym, lots) = (self.symbol.clone(), set.lots);
        if set.dry_run {
            self.log(&format!("DRY RUN: would {} {lots} {} at {entry} SL {sl}{tp_text} ({}); no order sent", dir.to_uppercase(), self.symbol, risk((entry - sl).abs())));
            return Ok(true);
        }
        self.sv.state.awaiting_fill = Some(q.time_ms);
        self.save();
        let comment = self.comment.clone();
        let r = self.host.trade(self.c, set.live, move |c| async move { c.market_order(&sym, dir, lots, sl, tp, &comment, 30).await }).await;
        match r {
            Ok(o) if o.ok => {
                self.sv.state.ticket = Some(o.order);
                self.save();
                self.log(&format!("{} {lots} {} at {} SL {sl}{tp_text} ({}) — order #{}", dir.to_uppercase(), self.symbol, o.price, risk((o.price - sl).abs()), o.order));
            }
            Ok(o) => {
                self.sv.state.awaiting_fill = None;
                self.save();
                self.log(&format!("{} rejected: {} {}", dir.to_uppercase(), o.retcode_name, o.comment));
                return Ok(false);
            }
            Err(e) => {
                // unknown outcome: keep awaiting_fill so a position that did open is still found
                self.log(&format!("{} failed: {e:#} — checking positions", dir.to_uppercase()));
            }
        }
        Ok(true)
    }
}

fn round(x: f64, digits: u32) -> f64 {
    let k = 10f64.powi(digits as i32);
    (x * k).round() / k
}
fn floor(x: f64, digits: u32) -> f64 {
    let k = 10f64.powi(digits as i32);
    (x * k + 1e-6).floor() / k
}
fn ceil(x: f64, digits: u32) -> f64 {
    let k = 10f64.powi(digits as i32);
    (x * k - 1e-6).ceil() / k
}

fn trade_text(r: Result<mt5_client::TradeOutcome>) -> String {
    match r {
        Ok(r) if r.ok => "done".into(),
        Ok(r) => format!("{} {}", r.retcode_name, r.comment),
        Err(e) => format!("{e:#}"),
    }
}

/// The newest `history` closed bars of `tf` before `before_ms` (None: all but the newest bar the
/// server has), and the open time of that newest bar.
async fn script_bars(c: &Client, symbol: &str, tf: Timeframe, history: usize, before_ms: Option<i64>) -> Result<(Vec<mt5_script::Candle>, i64)> {
    let now = crate::now();
    let secs = tf.seconds() as i64;
    // weekends and holidays: ask for about 1.6× the span, plus a week
    let from = now - (history as i64 * secs * 8 / 5) - 7 * 86400;
    let all: Vec<mt5_script::Candle> = c.candles(symbol, tf, from, now + 86400).await?.iter().map(script::candle).collect();
    let newest = all.last().map_or(0, |b| b.t);
    let cutoff = before_ms.unwrap_or(newest);
    let mut bars: Vec<mt5_script::Candle> = all.into_iter().filter(|b| b.t < cutoff).collect();
    if bars.len() > history {
        bars.drain(..bars.len() - history);
    }
    if bars.len() < 2 {
        bail!("only {} bars of history for {symbol}", bars.len());
    }
    Ok((bars, newest))
}

fn to_bars(c: &[mt5_client::Candle]) -> Vec<Bar> {
    c.iter().map(|c| Bar { t: c.time * 1000, o: c.open, h: c.high, l: c.low, c: c.close }).collect()
}

/// Closed H1 bars before `before_ms` (broker clock) — about 400 days, so the 30-day EMA has
/// converged — and the open time of the newest bar the server has. `before_ms = None`: all but
/// the newest bar (which may still be forming).
async fn load_series(c: &Client, symbol: &str, p: &Params, before_ms: Option<i64>) -> Result<(Series, i64)> {
    // bar times are on the broker's clock (UTC+2/+3 at some brokers): ask well past our "now"
    let now = crate::now();
    let candles = c.candles(symbol, H1, now - 400 * 86400, now + 86400).await?;
    let all = to_bars(&candles);
    let newest = all.last().map_or(0, |b| b.t);
    let cutoff = before_ms.unwrap_or(newest);
    let bars: Vec<Bar> = all.into_iter().filter(|b| b.t < cutoff).collect();
    if bars.len() < p.warmup() + 1 {
        bail!("only {} H1 bars of history for {symbol}; the strategy needs {}", bars.len(), p.warmup() + 1);
    }
    Ok((Series::new(bars, p), newest))
}

// ---------------------------------------------------------------- commands

/// Commands about script files: run where they are typed (the files are local), no session.
pub fn is_local(cmd: &EaCmd) -> bool {
    matches!(cmd, EaCmd::Check { .. } | EaCmd::Import { .. } | EaCmd::Scripts { .. })
}

pub async fn local(cmd: &EaCmd, out: &mut Out) -> Result<i32> {
    match cmd {
        EaCmd::Check { file } => {
            let (ok, v) = script::check(file)?;
            out.emit(&v).await?;
            Ok(if ok { 0 } else { 1 })
        }
        EaCmd::Import { file, replace } => {
            out.emit(&script::import(file, *replace)?).await?;
            Ok(0)
        }
        EaCmd::Scripts { remove: Some(name) } => {
            script::remove(name)?;
            out.emit(&json!({ "removed": name })).await?;
            Ok(0)
        }
        EaCmd::Scripts { remove: None } => {
            out.emit(&json!(script::list())).await?;
            Ok(0)
        }
        _ => unreachable!(),
    }
}

pub async fn command(cmd: &EaCmd, ctx: &Ctx, out: &mut Out) -> Result<i32> {
    if is_local(cmd) {
        return local(cmd, out).await;
    }
    match cmd {
        EaCmd::Backtest { strategy, symbol, days, cost, ohlc, trades } if strategy.eq_ignore_ascii_case("threecandle") => {
            return backtest(ctx, strategy, symbol, *days, *cost, *ohlc, *trades, out).await;
        }
        EaCmd::Backtest { strategy, symbol, days, cost, ohlc, trades } => {
            return script_backtest(ctx, strategy, symbol, *days, *cost, *ohlc, *trades, out).await;
        }
        _ => {}
    }
    let host = ctx.ea.clone().context("EAs run in the background session; drop --no-daemon")?;
    let c = &ctx.client;
    match cmd {
        EaCmd::Start { strategy, symbol, lots, max_lots, daily_loss, max_spread, dry_run, set } => {
            let is_three = strategy.eq_ignore_ascii_case("threecandle");
            if !is_three && !script::exists(strategy) {
                bail!("unknown strategy {strategy:?}: threecandle, or an imported script (mt5 ea scripts; mt5 ea import <file.eas>)");
            }
            if is_three && !set.is_empty() {
                bail!("--set is for script inputs; change threecandle with `mt5 ea set <id> key=value`");
            }
            let max_lots = max_lots.unwrap_or(*lots);
            if *lots <= 0.0 || *lots > max_lots {
                bail!("--lots {lots} must be > 0 and ≤ --max-lots {max_lots}");
            }
            let (sym, spec) = c.symbol_spec(symbol).await?;
            if *lots < spec.volume_min - 1e-9 || ((lots / spec.volume_step).round() * spec.volume_step - lots).abs() > 1e-9 {
                bail!("{}: lots must be ≥ {} in steps of {}", sym.name, spec.volume_min, spec.volume_step);
            }
            let acct = c.account().await?;
            if !acct.is_demo && !ctx.live && !dry_run {
                bail!("this is a REAL account: the EA will send real orders. Start it with --live");
            }
            let mut sref = None;
            if !is_three {
                let s = script::load(strategy, None)?;
                if !s.meta.symbols.is_empty() && !s.meta.symbols.iter().any(|x| sym.name.to_uppercase().starts_with(&x.to_uppercase())) {
                    bail!("{} is made for {}; not {}", s.meta.name, s.meta.symbols.join(", "), sym.name);
                }
                let mut inputs = serde_json::Map::new();
                for kv in set {
                    let (k, v) = kv.split_once('=').with_context(|| format!("--set {kv:?}: expected key=value"))?;
                    let val = script::parse_input(&s, k.trim(), v.trim())?.with_context(|| format!("{} has no input {k:?}; inputs: {}", s.meta.name, s.inputs.iter().map(|i| i.name.as_str()).collect::<Vec<_>>().join(", ")))?;
                    inputs.insert(k.trim().into(), val);
                }
                script::validate(&s, &inputs, &sym.name)?;
                // fail now, not in the background, if the history is too short
                script_bars(c, &sym.name, script::mt5_tf(s.meta.timeframe), s.meta.history, None).await?;
                sref = Some(script::ScriptRef { name: strategy.to_lowercase(), sha256: s.sha256.clone(), inputs });
            }
            let prefix = if is_three { "threecandle".to_string() } else { strategy.to_lowercase() };
            let id = format!("{prefix}-{}", sym.name.to_lowercase());
            if host.running(&id).is_some() {
                bail!("{id} is already running (mt5 ea list)");
            }
            let params = Params::default();
            if is_three {
                // fail now, not in the background, if the history is too short
                load_series(c, &sym.name, &params, None).await?;
            }
            let sv = Saved {
                settings: Settings { id: id.clone(), strategy: prefix.clone(), symbol: sym.name.clone(), lots: *lots, max_lots, daily_loss: *daily_loss, max_spread: *max_spread, live: !acct.is_demo, dry_run: *dry_run, params, script: sref, enabled: true, created: crate::now() },
                state: std::fs::read_to_string(host.file(&id)).ok().and_then(|s| serde_json::from_str::<Saved>(&s).ok()).map(|o| RunState { last_hour: None, ..o.state }).unwrap_or_default(),
            };
            host.save(&sv);
            host.log(&id, &format!("started: {} {} lots (cap {max_lots}), daily loss {daily_loss}%, max spread {max_spread}{}", sym.name, lots, if *dry_run { ", DRY RUN (no orders)" } else if acct.is_demo { "" } else { ", REAL account" }));
            host.spawn(sv);
            out.emit(&json!({ "started": id, "symbol": sym.name, "lots": lots, "max_lots": max_lots, "daily_loss_pct": daily_loss, "max_spread": max_spread, "real_account": !acct.is_demo, "dry_run": dry_run, "currency": acct.currency, "note": if *dry_run { "dry run: evaluates the last closed bar now, then every new bar; no orders" } else { "first decision when the next bar opens" } })).await?;
        }
        EaCmd::Resume { id } => {
            let Some(mut sv) = host.saved().into_iter().find(|s| s.settings.id == *id) else { bail!("no EA {id} (mt5 ea list)") };
            if host.running(id).is_some() {
                bail!("{id} is already running");
            }
            let acct = c.account().await?;
            if !acct.is_demo && !ctx.live && !sv.settings.dry_run {
                bail!("this is a REAL account: the EA will send real orders. Resume it with --live");
            }
            sv.settings.enabled = true;
            sv.settings.live = !acct.is_demo;
            sv.state.last_hour = None; // decide on the next bar, not on one missed while stopped
            host.save(&sv);
            let s = &sv.settings;
            host.log(id, &format!("resumed: {} {} lots{}", s.symbol, s.lots, if s.dry_run { ", DRY RUN (no orders)" } else if acct.is_demo { "" } else { ", REAL account" }));
            let out_v = json!({ "resumed": id, "symbol": s.symbol, "lots": s.lots, "dry_run": s.dry_run, "real_account": !acct.is_demo });
            host.spawn(sv);
            out.emit(&out_v).await?;
        }
        EaCmd::Stop { id, close } => {
            let mut stopped = vec![];
            for mut sv in host.saved() {
                if id.as_ref().is_some_and(|i| *i != sv.settings.id) || (!sv.settings.enabled && host.running(&sv.settings.id).is_none()) {
                    continue;
                }
                if let Some((h, _)) = host.tasks.lock().unwrap().remove(&sv.settings.id) {
                    h.abort();
                }
                // re-read: the task may have saved after we listed
                if let Some(s) = std::fs::read_to_string(host.file(&sv.settings.id)).ok().and_then(|s| serde_json::from_str::<Saved>(&s).ok()) {
                    sv = s;
                }
                sv.settings.enabled = false;
                let mut closed = Value::Null;
                if *close {
                    if let Some(t) = sv.state.ticket {
                        let live = sv.settings.live;
                        let r = host.trade(c, live, move |c| async move { c.close_position(t, None).await }).await?;
                        closed = json!({ "ticket": t, "ok": r.ok, "retcode": r.retcode_name });
                    }
                }
                host.save(&sv);
                host.log(&sv.settings.id, &format!("stopped{}", if *close { " (close requested)" } else { "" }));
                stopped.push(json!({ "id": sv.settings.id, "open_ticket": sv.state.ticket, "closed": closed }));
            }
            if stopped.is_empty() {
                bail!("no running EA{}", id.as_ref().map(|i| format!(" {i}")).unwrap_or_default());
            }
            out.emit(&json!({ "stopped": stopped })).await?;
        }
        EaCmd::Inputs { id } => {
            let Some(sv) = host.saved().into_iter().find(|s| s.settings.id == *id) else { bail!("no EA {id} (mt5 ea list)") };
            let vals = input_values(&sv.settings);
            let own = if sv.settings.script.is_some() { &INPUTS[..HOST_INPUTS] } else { INPUTS };
            let mut list: Vec<Value> = own.iter().map(|i| json!({ "key": i.key, "label": i.label, "type": i.kind, "min": i.min, "max": i.max, "value": vals.get(i.key) })).collect();
            if let Some(r) = &sv.settings.script {
                list.extend(script::input_rows(&script::load(&r.name, None)?, &r.inputs));
            }
            out.emit(&json!({ "id": id, "running": host.running(id).is_some(), "inputs": list })).await?;
        }
        EaCmd::Set { id, values } => {
            let Some(mut sv) = host.saved().into_iter().find(|s| s.settings.id == *id) else { bail!("no EA {id} (mt5 ea list)") };
            // a script EA: its own inputs go to the script, the rest are the host's limits
            let mut values = values.clone();
            let mut new_ref = sv.settings.script.clone();
            let mut script_changes = vec![];
            if let Some(r) = new_ref.as_mut() {
                let s = script::load(&r.name, None)?;
                let mut rest = vec![];
                for kv in &values {
                    let (k, v) = kv.split_once('=').with_context(|| format!("{kv:?}: expected key=value"))?;
                    match script::parse_input(&s, k.trim(), v.trim())? {
                        Some(val) => {
                            let old = r.inputs.get(k.trim()).cloned().or_else(|| s.default_inputs().get(k.trim()).cloned());
                            if old.as_ref() != Some(&val) {
                                script_changes.push(format!("{} {} → {val}", k.trim(), old.map(|v| v.to_string()).unwrap_or_default()));
                            }
                            r.inputs.insert(k.trim().into(), val);
                        }
                        None if INPUTS[..HOST_INPUTS].iter().any(|i| i.key == k.trim()) => rest.push(kv.clone()),
                        None => bail!("{id} has no setting {k:?} (mt5 ea inputs {id})"),
                    }
                }
                script::validate(&s, &r.inputs, &sv.settings.symbol)?;
                // the file may have been replaced (--replace): changing settings accepts the new one
                r.sha256 = s.sha256;
                values = rest;
            }
            let new = apply_inputs(&sv.settings, &values)?;
            let (sym, spec) = c.symbol_spec(&new.symbol).await?;
            if new.lots < spec.volume_min - 1e-9 || ((new.lots / spec.volume_step).round() * spec.volume_step - new.lots).abs() > 1e-9 {
                bail!("{}: lots must be ≥ {} in steps of {}", sym.name, spec.volume_min, spec.volume_step);
            }
            let acct = c.account().await?;
            // turning dry run off on a real account is starting to trade: same rule as `ea start`
            if !acct.is_demo && !ctx.live && sv.settings.dry_run && !new.dry_run && new.enabled {
                bail!("this is a REAL account: with dry_run off the EA sends real orders. Run it with --live");
            }
            let was_running = host.tasks.lock().unwrap().remove(id).map(|(h, _)| h.abort()).is_some();
            // re-read: the task may have saved after we listed
            if let Some(s) = std::fs::read_to_string(host.file(id)).ok().and_then(|s| serde_json::from_str::<Saved>(&s).ok()) {
                sv = s;
            }
            let mut changed: Vec<String> = {
                let (a, b) = (input_values(&sv.settings), input_values(&new));
                INPUTS.iter().filter(|i| a.get(i.key) != b.get(i.key)).map(|i| format!("{} {} → {}", i.key, a.get(i.key).map(|v| v.to_string()).unwrap_or_default(), b.get(i.key).map(|v| v.to_string()).unwrap_or_default())).collect()
            };
            changed.extend(script_changes);
            sv.settings = Settings { enabled: sv.settings.enabled, live: sv.settings.live, script: new_ref, ..new };
            sv.state.last_hour = None;
            host.save(&sv);
            host.log(id, &format!("settings changed: {}", if changed.is_empty() { "nothing".into() } else { changed.join(", ") }));
            if was_running {
                host.spawn(sv.clone());
            }
            out.emit(&json!({ "id": id, "changed": changed, "restarted": was_running })).await?;
        }
        EaCmd::List => {
            let list: Vec<Value> = host
                .saved()
                .into_iter()
                .map(|sv| {
                    let live = host.running(&sv.settings.id).map(|l| l.lock().unwrap().clone());
                    let last_log = std::fs::read_to_string(host.dir.join(format!("{}.log", sv.settings.id))).ok().and_then(|t| t.lines().last().map(String::from));
                    json!({ "id": sv.settings.id, "running": live.is_some(), "settings": sv.settings, "state": sv.state, "live": live, "last_log": last_log })
                })
                .collect();
            out.emit(&json!(list)).await?;
        }
        EaCmd::Logs { id, lines } => {
            let id = match id {
                Some(i) => i.clone(),
                None => host.saved().into_iter().map(|s| s.settings.id).next().context("no EA yet (mt5 ea start threecandle)")?,
            };
            let text = std::fs::read_to_string(host.dir.join(format!("{id}.log"))).with_context(|| format!("no log for {id}"))?;
            let all: Vec<&str> = text.lines().collect();
            let tail = all[all.len().saturating_sub(*lines)..].join("\n");
            out.emit(&json!({ "id": id, "log": tail })).await?;
        }
        EaCmd::Backtest { .. } | EaCmd::Check { .. } | EaCmd::Import { .. } | EaCmd::Scripts { .. } => unreachable!(),
    }
    Ok(0)
}

/// `mt5 ea backtest <script>`: an imported script (or an .eas file) on this broker's M1 data.
#[allow(clippy::too_many_arguments)]
async fn script_backtest(ctx: &Ctx, what: &str, symbol: &str, days: i64, cost: Option<f64>, ohlc: bool, with_trades: bool, out: &mut Out) -> Result<i32> {
    use mt5_script::backtest::{run, summary, Config, Data, LossPause, Path};
    let s = script::resolve(what)?;
    let c = &ctx.client;
    let (sym, spec) = c.symbol_spec(symbol).await?;
    let tf = s.meta.timeframe;
    let now = crate::now();
    let from = now - days * 86400;
    let mut m1 = vec![];
    let mut t = from;
    while t < now {
        let end = (t + 20 * 86400).min(now + 60);
        m1.extend(c.candles(&sym.name, M1, t, end).await?.iter().map(script::candle));
        t = end;
    }
    m1.sort_by_key(|b| b.t);
    m1.dedup_by_key(|b| b.t);
    let open_bar = (now * 1000).div_euclid(tf.ms()) * tf.ms();
    m1.retain(|b| b.t < open_bar); // only finished bars
    let first = m1.first().context("the broker returned no M1 data for this range")?.t;
    let secs = tf.ms() / 1000;
    let hist: Vec<mt5_script::Candle> = c.candles(&sym.name, script::mt5_tf(tf), first / 1000 - (s.meta.history as i64 * secs * 8 / 5) - 7 * 86400, first / 1000).await?.iter().map(script::candle).collect();
    let cost = match cost {
        Some(x) => x,
        None => {
            let q = c.quote(&sym.name, Duration::from_secs(10)).await?;
            q.ask - q.bid
        }
    };
    let d = Data::new(hist, m1, tf).map_err(anyhow::Error::msg)?;
    let point = 10f64.powi(-(sym.digits as i32));
    let cfg = Config { path: if ohlc { Path::Ohlc } else { Path::Olhc }, cost, start_equity: 10_000.0, loss_pause: Some(LossPause { losses: 3, minutes: 60 }), symbol: mt5_script::Symbol { name: sym.name.clone(), digits: sym.digits, point } };
    let o = run(&s, &s.default_inputs(), &d, &cfg).map_err(|e| anyhow::anyhow!("{e}"))?;
    let sm = summary(&d, &o.trades);
    let currency = c.account().await.map(|a| a.currency).unwrap_or_default();
    let lot = spec.contract_size * 0.01 * if currency == "USC" { 100.0 } else { 1.0 };
    let px = |x: f64| round(x, sym.digits);
    let mut v = json!({
        "strategy": s.meta.name,
        "version": s.meta.version,
        "sha256": s.sha256,
        "symbol": sym.name,
        "timeframe": tf.name(),
        "from": human::fmt_time(sm.from / 1000),
        "to": human::fmt_time(sm.to / 1000),
        "m1_bars": d.m1.len(),
        "cost": px(cost),
        "path": if ohlc { "O-H-L-C" } else { "O-L-H-C" },
        "trades": sm.trades,
        "win_rate": (sm.win_rate * 1000.0).round() / 10.0,
        "r_total": (o.trades.iter().map(|t| t.r).sum::<f64>() * 100.0).round() / 100.0,
        "r_per_month": (sm.r_per_month * 100.0).round() / 100.0,
        "max_dd_r": (sm.max_dd_r * 100.0).round() / 100.0,
        "profit_per_0_01_lot": crate::cents(o.trades.iter().map(|t| t.per).sum::<f64>() * lot),
        "currency": currency,
        "script_errors": o.errors,
        "first_errors": o.first_errors,
    });
    if with_trades {
        v["list"] = json!(o
            .trades
            .iter()
            .map(|t| json!({ "open": human::fmt_time(t.t / 1000), "close": human::fmt_time(t.t1 / 1000), "side": if t.side > 0 { "BUY" } else { "SELL" }, "entry": px(t.entry), "sl": px(t.sl0), "exit": px(t.exit), "r": (t.r * 100.0).round() / 100.0, "profit_per_0_01_lot": crate::cents(t.per * lot), "why": t.why }))
            .collect::<Vec<_>>());
        v["log"] = json!(o.logs);
    }
    out.emit(&v).await?;
    Ok(0)
}

#[allow(clippy::too_many_arguments)]
async fn backtest(ctx: &Ctx, strategy: &str, symbol: &str, days: i64, cost: Option<f64>, ohlc: bool, with_trades: bool, out: &mut Out) -> Result<i32> {
    use mt5_ea::backtest::{run, summary, Config, Data, Path};
    if strategy.to_lowercase() != "threecandle" {
        bail!("unknown strategy {strategy:?}; available: threecandle");
    }
    let c = &ctx.client;
    let (sym, spec) = c.symbol_spec(symbol).await?;
    let now = crate::now();
    let from = now - days * 86400;
    let mut m1 = vec![];
    let mut t = from;
    while t < now {
        let end = (t + 20 * 86400).min(now + 60);
        m1.extend(to_bars(&c.candles(&sym.name, M1, t, end).await?));
        t = end;
    }
    m1.sort_by_key(|b| b.t);
    m1.dedup_by_key(|b| b.t);
    let open_hour = now.div_euclid(3600) * 3600 * 1000;
    m1.retain(|b| b.t < open_hour); // only finished hours
    let first = m1.first().context("the broker returned no M1 data for this range")?.t;
    let hist = to_bars(&c.candles(&sym.name, H1, first / 1000 - 400 * 86400, first / 1000).await?);
    let cost = match cost {
        Some(x) => x,
        None => {
            let q = c.quote(&sym.name, Duration::from_secs(10)).await?;
            q.ask - q.bid
        }
    };
    let d = Data::with_history(hist, m1, false).map_err(anyhow::Error::msg)?;
    let p = Params::default();
    let trades = run(&d, &p, &Config { path: if ohlc { Path::Ohlc } else { Path::Olhc }, cost, session: false });
    let s = summary(&d, &trades);
    // gold is quoted in USD; a cent account (USC) counts in cents
    let currency = c.account().await.map(|a| a.currency).unwrap_or_default();
    let lot = spec.contract_size * 0.01 * if currency == "USC" { 100.0 } else { 1.0 };
    let px = |x: f64| round(x, sym.digits);
    let mut v = json!({
        "strategy": "threecandle",
        "symbol": sym.name,
        "from": human::fmt_time(s.from / 1000),
        "to": human::fmt_time(s.to / 1000),
        "m1_bars": d.m1.len(),
        "cost": px(cost),
        "path": if ohlc { "O-H-L-C" } else { "O-L-H-C" },
        "trades": s.trades,
        "win_rate": (s.win_rate * 1000.0).round() / 10.0,
        "r_total": (trades.iter().map(|t| t.r).sum::<f64>() * 100.0).round() / 100.0,
        "r_per_month": (s.r_per_month * 100.0).round() / 100.0,
        "max_dd_r": (s.max_dd_r * 100.0).round() / 100.0,
        "profit_per_0_01_lot": crate::cents(trades.iter().map(|t| t.per).sum::<f64>() * lot),
        "currency": currency,
    });
    if with_trades {
        v["list"] = json!(trades
            .iter()
            .map(|t| json!({ "open": human::fmt_time(t.t / 1000), "close": human::fmt_time(t.t1 / 1000), "side": if t.side > 0 { "BUY" } else { "SELL" }, "entry": px(t.entry), "sl": px(t.sl0), "exit": px(t.exit), "r": (t.r * 100.0).round() / 100.0, "profit_per_0_01_lot": crate::cents(t.per * lot), "why": t.why }))
            .collect::<Vec<_>>());
    }
    out.emit(&v).await?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings { id: "t".into(), strategy: "threecandle".into(), symbol: "XAUUSD".into(), lots: 0.01, max_lots: 0.01, daily_loss: 5.0, max_spread: 0.5, live: false, dry_run: true, params: Params::default(), script: None, enabled: true, created: 0 }
    }

    #[test]
    fn inputs() {
        let s = apply_inputs(&settings(), &["sl_atr=2".into(), "max_lots=0.05".into(), "lots=0.02".into(), "use_ema=off".into(), "atr_period=20".into()]).unwrap();
        assert_eq!((s.params.sl_atr, s.lots, s.max_lots, s.params.use_ema, s.params.atr_period), (2.0, 0.02, 0.05, false, 20));
        // every value is checked: unknown keys, out of range, wrong type, lots above the cap
        for bad in ["nope=1", "sl_atr=0", "sl_atr=abc", "atr_period=2.5", "use_ema=maybe", "lots=0.5", "daily_loss=NaN", "sl_atr"] {
            assert!(apply_inputs(&settings(), &[bad.into()]).is_err(), "{bad} accepted");
        }
        // every input names a real setting
        let vals = input_values(&settings());
        assert!(INPUTS.iter().all(|i| vals.contains_key(i.key)), "an INPUTS key is not a setting");
    }
}

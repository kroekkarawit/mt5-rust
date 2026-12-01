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

const COMMENT: &str = "ThreeCandle";
const M1: Timeframe = Timeframe(1);
const H1: Timeframe = Timeframe(0x4001);

#[derive(Subcommand, Clone)]
pub enum EaCmd {
    /// Start an EA in the background session (only `threecandle` for now)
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
}

/// Entries only this long into the H1 bar (the strategy and the backtest enter at its open).
const ENTRY_WINDOW_MS: i64 = 5 * 60_000;

impl<'a> Runner<'a> {
    async fn new(host: &'a Arc<Host>, c: &'a Arc<Client>, sv: &'a mut Saved, live: &'a Arc<StdMutex<Live>>) -> Result<Runner<'a>> {
        let sym = c.symbol(&sv.settings.symbol).await?;
        c.subscribe_ticks(&[&sym.name]).await?;
        let (series, _) = load_series(c, &sym.name, &sv.settings.params, None).await?;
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
                .filter(|p| p.symbol == self.symbol && (Some(p.ticket) == st.ticket || p.comment.starts_with(COMMENT)))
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

        // daily loss limit
        let st = &self.sv.state;
        // while a closed trade is unsettled its profit is in neither balance nor floating P/L
        let settled = self.gone_since.is_none();
        if settled && set.daily_loss > 0.0 && st.day_start_equity > 0.0 && equity <= st.day_start_equity * (1.0 - set.daily_loss / 100.0) {
            if !st.locked {
                self.sv.state.locked = true;
                self.save();
                self.log(&format!("daily loss limit: equity {equity:.2} is {:.1}% below the day's start {:.2}; no new trades today", set.daily_loss, self.sv.state.day_start_equity));
            }
            if let Some(pos) = mine.as_ref().filter(|_| !set.dry_run) {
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
        let set = self.sv.settings.clone();
        if set.lots > set.max_lots {
            self.log(&format!("refused: {} lots is above the {} cap", set.lots, set.max_lots));
            return Ok(true);
        }
        let entry = if side > 0 { q.ask } else { q.bid };
        let mut sl = self.series.initial_sl(k, side, entry, &set.params);
        let point = 10f64.powi(-(self.digits as i32));
        // keep the stop beyond the closing quote, rounded away from the price
        sl = if side > 0 { floor(sl.min(q.bid - point), self.digits) } else { ceil(sl.max(q.ask + point), self.digits) };
        let dir = if side > 0 { "buy" } else { "sell" };
        let (sym, lots) = (self.symbol.clone(), set.lots);
        if set.dry_run {
            self.log(&format!("DRY RUN: would {} {lots} {} at {entry} SL {sl} (risk {:.3} = {:.2} ATR); no order sent", dir.to_uppercase(), self.symbol, (entry - sl).abs(), (entry - sl).abs() / self.series.atr[k]));
            return Ok(true);
        }
        self.sv.state.awaiting_fill = Some(q.time_ms);
        self.save();
        let r = self.host.trade(self.c, set.live, move |c| async move { c.market_order(&sym, dir, lots, sl, 0.0, COMMENT, 30).await }).await;
        match r {
            Ok(o) if o.ok => {
                self.sv.state.ticket = Some(o.order);
                self.save();
                self.log(&format!("{} {lots} {} at {} SL {sl} (risk {:.3} = {:.2} ATR) — order #{}", dir.to_uppercase(), self.symbol, o.price, (o.price - sl).abs(), (o.price - sl).abs() / self.series.atr[k], o.order));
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

pub async fn command(cmd: &EaCmd, ctx: &Ctx, out: &mut Out) -> Result<i32> {
    if let EaCmd::Backtest { strategy, symbol, days, cost, ohlc, trades } = cmd {
        return backtest(ctx, strategy, symbol, *days, *cost, *ohlc, *trades, out).await;
    }
    let host = ctx.ea.clone().context("EAs run in the background session; drop --no-daemon")?;
    let c = &ctx.client;
    match cmd {
        EaCmd::Start { strategy, symbol, lots, max_lots, daily_loss, max_spread, dry_run } => {
            if strategy.to_lowercase() != "threecandle" {
                bail!("unknown strategy {strategy:?}; available: threecandle");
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
            let id = format!("threecandle-{}", sym.name.to_lowercase());
            if host.running(&id).is_some() {
                bail!("{id} is already running (mt5 ea list)");
            }
            let params = Params::default();
            // fail now, not in the background, if the history is too short
            load_series(c, &sym.name, &params, None).await?;
            let sv = Saved {
                settings: Settings { id: id.clone(), strategy: "threecandle".into(), symbol: sym.name.clone(), lots: *lots, max_lots, daily_loss: *daily_loss, max_spread: *max_spread, live: !acct.is_demo, dry_run: *dry_run, params, enabled: true, created: crate::now() },
                state: std::fs::read_to_string(host.file(&id)).ok().and_then(|s| serde_json::from_str::<Saved>(&s).ok()).map(|o| RunState { last_hour: None, ..o.state }).unwrap_or_default(),
            };
            host.save(&sv);
            host.log(&id, &format!("started: {} {} lots (cap {max_lots}), daily loss {daily_loss}%, max spread {max_spread}{}", sym.name, lots, if *dry_run { ", DRY RUN (no orders)" } else if acct.is_demo { "" } else { ", REAL account" }));
            host.spawn(sv);
            out.emit(&json!({ "started": id, "symbol": sym.name, "lots": lots, "max_lots": max_lots, "daily_loss_pct": daily_loss, "max_spread": max_spread, "real_account": !acct.is_demo, "dry_run": dry_run, "currency": acct.currency, "note": if *dry_run { "dry run: evaluates the last closed bar now, then every new H1 bar; no orders" } else { "first decision when the next H1 bar opens" } })).await?;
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
        EaCmd::Backtest { .. } => unreachable!(),
    }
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

use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use mt5_proto::records::{self, Account, Candle, Deal, Order, Position, Symbol, SymbolSpec, Transaction};
use mt5_proto::request::{self, action, filling, order_type, TradeRequest};
use mt5_proto::{cmd, timeframe::Timeframe, Frame};
use serde::Serialize;
use tokio::sync::broadcast;

use crate::session::Session;
use crate::{Error, Result};

const T_SHORT: Duration = Duration::from_secs(15);
const T_LONG: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize)]
pub struct Quote {
    pub symbol: String,
    pub bid: f64,
    pub ask: f64,
    pub spread: f64,
    /// Tick time in unix milliseconds on the broker's server clock, like everything in MT5
    /// (Exness = UTC, XM = UTC+2/+3). Bar times use the same clock.
    pub time_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Tick(Quote),
    Transaction(Transaction),
    TradeResult(records::TradeResult),
    Disconnected,
}

#[derive(Debug, Clone, Serialize)]
pub struct TradeOutcome {
    pub ok: bool,
    pub retcode: u32,
    pub retcode_name: &'static str,
    pub deal: i64,
    pub order: i64,
    pub volume: f64,
    pub price: f64,
    pub bid: f64,
    pub ask: f64,
    pub comment: String,
}

impl TradeOutcome {
    fn from_code(code: u32) -> Self {
        TradeOutcome { ok: false, retcode: code, retcode_name: records::retcode_name(code), deal: 0, order: 0, volume: 0.0, price: 0.0, bid: 0.0, ask: 0.0, comment: String::new() }
    }
    fn from_result(r: records::TradeResult) -> Self {
        TradeOutcome {
            ok: matches!(r.retcode, 10008 | 10009 | 10010),
            retcode: r.retcode,
            retcode_name: records::retcode_name(r.retcode),
            deal: r.deal,
            order: r.order,
            volume: r.volume,
            price: r.price,
            bid: r.bid,
            ask: r.ask,
            comment: r.comment,
        }
    }
}

/// Open positions and pending orders as the MT5 terminal tracks them: a snapshot at login
/// (INIT_TRADING answers with that same snapshot for the rest of the session), then every
/// TRADE_TRANSACTION push applied on top.
#[derive(Default)]
struct TradeState {
    synced: bool,
    positions: std::collections::BTreeMap<i64, Position>,
    orders: std::collections::BTreeMap<i64, Order>,
}

impl TradeState {
    fn apply(&mut self, t: &Transaction) {
        match t {
            Transaction::Deal { position, .. } => {
                if position.ticket == 0 {
                    return;
                }
                if position.volume <= 0.0 {
                    self.positions.remove(&position.ticket);
                } else {
                    self.positions.insert(position.ticket, position.clone());
                }
            }
            Transaction::Order { order, .. } => {
                // market orders (BUY/SELL) only pass through on their way to a deal
                let pending = order.type_id >= 2 && order.type_id != 8;
                let finished = matches!(order.state, 2 | 4 | 5 | 6); // canceled, filled, rejected, expired
                if pending && !finished && order.volume_current > 0.0 {
                    self.orders.insert(order.ticket, order.clone());
                } else {
                    self.orders.remove(&order.ticket);
                }
            }
            Transaction::OrderHistory { order, .. } => {
                self.orders.remove(&order.ticket);
            }
        }
    }
}

/// Quote currency of an FX/metal/crypto name like `XAUUSDm`, `EURUSD.r`, `USDJPY#`.
fn quote_currency(name: &str) -> Option<String> {
    let base: String = name.chars().take_while(|c| c.is_ascii_uppercase()).collect();
    (base.len() == 6).then(|| base[3..].to_string())
}

#[derive(Default)]
struct SymbolCache {
    by_name: HashMap<String, Symbol>,
    by_id: HashMap<u32, Symbol>,
}

/// A logged-in (or about to log in) connection to one trade server.
pub struct Client {
    session: Session,
    device_id: [u8; 16],
    symbols: Arc<RwLock<SymbolCache>>,
    account: RwLock<Option<Account>>,
    /// when `account` was fetched; cleared by any trade transaction (balance may have moved)
    account_at: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    allow_live: std::sync::atomic::AtomicBool,
    /// Every symbol id ticks were asked for. The server replaces its list on each SUBSCRIBE, so the
    /// whole set is sent every time (several streams can share one connection).
    subscribed: std::sync::Mutex<std::collections::BTreeSet<u32>>,
    /// Last bid/ask per symbol id: tick pushes carry only the fields that changed.
    last: Arc<std::sync::Mutex<HashMap<u32, (f64, f64)>>>,
    trade: Arc<std::sync::Mutex<TradeState>>,
    /// latest full quote of every subscribed symbol (kept by the background tracker)
    quotes: Arc<std::sync::Mutex<HashMap<u32, Quote>>>,
    /// one trade in flight at a time: results carry no request id, so they are matched by order
    trading: tokio::sync::Mutex<()>,
    /// account number given to [`Client::login`]
    login_no: std::sync::atomic::AtomicU64,
}

impl Client {
    /// Open `wss://{host}/terminal` and complete the hello handshake.
    pub async fn connect(host: &str) -> Result<Self> {
        let session = Session::open(host, None).await?;
        Ok(Client { session, device_id: rand::random(), symbols: Default::default(), account: RwLock::new(None), account_at: Default::default(), allow_live: false.into(), subscribed: Default::default(), last: Default::default(), trade: Default::default(), quotes: Default::default(), trading: Default::default(), login_no: Default::default() })
    }

    /// Resolve a trade server name (or web-terminal URL) and connect.
    pub async fn connect_server(server: &str) -> Result<Self> {
        let ep = crate::discovery::resolve_server(server).await?;
        Self::connect(&ep.host).await
    }

    pub fn host(&self) -> &str {
        &self.session.host
    }

    /// True once the websocket is gone; a new [`Client`] must be connected and logged in.
    pub fn is_closed(&self) -> bool {
        self.session.is_closed()
    }

    /// Account as of the last [`Client::account`] call (no network).
    pub fn cached_account(&self) -> Option<Account> {
        self.account.read().unwrap().clone()
    }

    /// Trading on a non-demo account is refused unless this is set.
    pub fn allow_live_trading(&self, yes: bool) {
        self.allow_live.store(yes, std::sync::atomic::Ordering::SeqCst);
    }

    pub async fn login(&self, login: u64, password: &str) -> Result<Account> {
        let p = request::login(login, password, &[], 0, &self.device_id, crate::discovery::bare_host(&self.session.host));
        let f = self.session.request(cmd::LOGIN, &p, T_SHORT).await?;
        if f.status != 0 {
            return Err(Error::LoginFailed(f.status));
        }
        self.login_no.store(login, std::sync::atomic::Ordering::SeqCst);
        let acct = self.account().await?;
        self.start_trade_tracking().await?;
        Ok(acct)
    }

    /// Follow TRADE_TRANSACTION pushes from now on, then take the login snapshot.
    async fn start_trade_tracking(&self) -> Result<()> {
        let mut rx = self.session.subscribe(); // before the snapshot, so nothing is missed
        let st = self.trade.clone();
        let (symbols, last, quotes, account_at) = (self.symbols.clone(), self.last.clone(), self.quotes.clone(), self.account_at.clone());
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    // keep the last bid/ask of every subscribed symbol current, with or without readers
                    Ok(f) if f.cmd == cmd::TICK => {
                        let c = symbols.read().unwrap();
                        let mut l = last.lock().unwrap();
                        for t in records::ticks(&f.payload) {
                            let Some(s) = c.by_id.get(&t.symbol_id) else { continue };
                            let (b, a) = t.scaled(s.digits);
                            let prev = l.get(&t.symbol_id).copied().unwrap_or((0.0, 0.0));
                            let (b, a) = (if b > 0.0 { b } else { prev.0 }, if a > 0.0 { a } else { prev.1 });
                            l.insert(t.symbol_id, (b, a));
                            if b > 0.0 && a > 0.0 {
                                let k = 10f64.powi(s.digits as i32);
                                quotes.lock().unwrap().insert(t.symbol_id, Quote { symbol: s.name.clone(), bid: b, ask: a, spread: ((a - b) * k).round() / k, time_ms: t.time_ms });
                            }
                        }
                    }
                    Ok(f) if f.cmd == cmd::TRADE_TRANSACTION => match records::transactions(&f.payload) {
                        Ok(list) => {
                            let mut s = st.lock().unwrap();
                            for t in &list {
                                s.apply(t);
                            }
                            *account_at.lock().unwrap() = None; // a deal may have changed the balance
                        }
                        Err(e) => tracing::warn!("undecoded trade transaction: {e}"),
                    },
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(n)) => tracing::warn!("trade tracking lagged by {n} frames; state may be stale until reconnect"),
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
        let f = ok(self.session.request(cmd::INIT_TRADING, &[], T_SHORT).await?)?;
        let (pos, orders) = records::init_trading(&f.payload)?;
        let mut s = self.trade.lock().unwrap();
        for p in pos {
            s.positions.entry(p.ticket).or_insert(p);
        }
        for o in orders {
            s.orders.entry(o.ticket).or_insert(o);
        }
        s.synced = true;
        Ok(())
    }

    pub async fn account(&self) -> Result<Account> {
        let f = ok(self.session.request(cmd::ACCOUNT, &[], T_SHORT).await?)?;
        let mut a = records::account(&f.payload)?;
        a.login = self.login_no.load(std::sync::atomic::Ordering::SeqCst);
        *self.account.write().unwrap() = Some(a.clone());
        *self.account_at.lock().unwrap() = Some(std::time::Instant::now());
        Ok(a)
    }

    /// The account from the cache while it is younger than `max_age` and no trade happened
    /// since; otherwise from the server. For polling (a request per second costs radio and battery).
    pub async fn account_recent(&self, max_age: Duration) -> Result<Account> {
        let fresh = self.account_at.lock().unwrap().is_some_and(|t| t.elapsed() < max_age);
        if fresh {
            if let Some(a) = self.cached_account() {
                return Ok(a);
            }
        }
        self.account().await
    }

    pub async fn ping(&self) -> Result<()> {
        self.session.request(cmd::PING, &[], Duration::from_secs(10)).await.map(|_| ())
    }

    /// Keep the session alive (servers drop idle sockets). Returns the task handle.
    pub fn spawn_keepalive(self: &Arc<Self>, every: Duration) -> tokio::task::JoinHandle<()> {
        let me = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut failed = 0;
            loop {
                tokio::time::sleep(every).await;
                let Some(c) = me.upgrade() else { break };
                if c.session.is_closed() {
                    break;
                }
                match c.ping().await {
                    Ok(()) => failed = 0,
                    Err(e) => {
                        failed += 1;
                        tracing::warn!("keepalive ping failed ({failed}): {e}");
                        // a dead socket (e.g. after the machine slept) never reports closing by
                        // itself: give up on it so the owner reconnects
                        if failed >= 2 {
                            c.session.close().await;
                            break;
                        }
                    }
                }
            }
        })
    }

    pub async fn logout(&self) {
        let _ = self.session.request(cmd::LOGOUT, &[], Duration::from_secs(3)).await;
        self.session.close().await;
    }

    // ------------------------------------------------------------ symbols

    /// Every symbol, sorted by name (fetched once per session, then from the cache).
    pub async fn symbols(&self) -> Result<Vec<Symbol>> {
        self.load_symbols().await?;
        let c = self.symbols.read().unwrap();
        let mut v: Vec<_> = c.by_name.values().cloned().collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(v)
    }

    /// Fill the symbol cache if it is empty (no copy: hot paths look up by reference).
    async fn load_symbols(&self) -> Result<()> {
        if !self.symbols.read().unwrap().by_name.is_empty() {
            return Ok(());
        }
        let f = ok(self.session.request(cmd::SYMBOLS, &[], T_LONG).await?)?;
        let list = records::symbols(&f.payload)?;
        let mut c = self.symbols.write().unwrap();
        for s in list {
            c.by_id.insert(s.id, s.clone());
            c.by_name.insert(s.name.clone(), s);
        }
        Ok(())
    }

    /// Exact name first, then case-insensitive, then the shortest name that starts with it
    /// (so `XAUUSD` finds `XAUUSDm` on Exness; ties go to the alphabetically first).
    pub async fn symbol(&self, name: &str) -> Result<Symbol> {
        self.load_symbols().await?;
        let c = self.symbols.read().unwrap();
        if let Some(s) = c.by_name.get(name) {
            return Ok(s.clone());
        }
        let found = c.by_name.values().find(|s| s.name.eq_ignore_ascii_case(name)).or_else(|| {
            c.by_name
                .values()
                .filter(|s| s.name.len() >= name.len() && s.name.as_bytes()[..name.len()].eq_ignore_ascii_case(name.as_bytes()))
                .min_by(|a, b| a.name.len().cmp(&b.name.len()).then_with(|| a.name.cmp(&b.name)))
        });
        found.cloned().ok_or_else(|| Error::UnknownSymbol(name.into()))
    }

    pub async fn symbol_spec(&self, name: &str) -> Result<(Symbol, SymbolSpec)> {
        let s = self.symbol(name).await?;
        let f = ok(self.session.request(cmd::RESOLVE, &request::symbol_ids(&[s.id]), T_SHORT).await?)?;
        let spec = records::resolve(&f.payload)?.into_iter().next().ok_or_else(|| Error::Other(format!("no spec for {}", s.name)))?;
        Ok((s, spec))
    }

    // ------------------------------------------------------------ market data

    pub async fn candles(&self, symbol: &str, tf: Timeframe, from: i64, to: i64) -> Result<Vec<Candle>> {
        let s = self.symbol(symbol).await?;
        let f = ok(self.session.request(cmd::CANDLES, &request::candles(&s.name, tf, from.max(0) as u32, to.max(0) as u32), T_LONG).await?)?;
        Ok(records::candles(&f.payload))
    }

    /// Last `count` closed-or-forming bars ending now.
    pub async fn last_candles(&self, symbol: &str, tf: Timeframe, count: usize) -> Result<Vec<Candle>> {
        let now = now_secs();
        let span = (tf.seconds().max(60) as i64) * count as i64 * 3 + 7 * 86400; // weekends / gaps
        // bar times are the broker's clock (UTC+2 on many): ask past "now" so none are cut off
        let mut c = self.candles(symbol, tf, now - span, now + 2 * 86400).await?;
        if c.len() > count {
            c.drain(..c.len() - count);
        }
        Ok(c)
    }

    /// Start tick pushes for these symbols. Read them from [`Client::events`].
    pub async fn subscribe_ticks(&self, symbols: &[&str]) -> Result<Vec<Symbol>> {
        let mut list = vec![];
        for s in symbols {
            list.push(self.symbol(s).await?);
        }
        let ids: Vec<u32> = {
            let mut set = self.subscribed.lock().unwrap();
            set.extend(list.iter().map(|s| s.id));
            set.iter().copied().collect()
        };
        self.session.send(cmd::SUBSCRIBE, &request::symbol_ids(&ids)).await?;
        Ok(list)
    }

    /// Current bid/ask: subscribe and wait for the first tick (markets closed → timeout).
    pub async fn quote(&self, symbol: &str, timeout: Duration) -> Result<Quote> {
        // already streaming in this session: the latest tick is the answer
        if let Ok(s) = self.symbol(symbol).await {
            if self.subscribed.lock().unwrap().contains(&s.id) {
                if let Some(q) = self.quotes.lock().unwrap().get(&s.id).cloned() {
                    return Ok(q);
                }
            }
        }
        let mut ev = self.events();
        let s = self.subscribe_ticks(&[symbol]).await?.remove(0);
        tokio::time::timeout(timeout, async {
            loop {
                match ev.recv().await {
                    Some(Event::Tick(q)) if q.symbol == s.name => return Ok(q),
                    Some(Event::Disconnected) | None => return Err(Error::Closed),
                    _ => {}
                }
            }
        })
        .await
        .map_err(|_| Error::Timeout("first tick (market closed?)"))?
    }

    /// Undecoded push frames (debugging / unsupported commands).
    pub fn raw_pushes(&self) -> broadcast::Receiver<Frame> {
        self.session.subscribe()
    }

    /// Decoded push events (ticks, trade transactions, trade results).
    pub fn events(&self) -> Events {
        // seeded from the tracker's prices, then private: a slow reader replaying old frames must
        // not rewind the shared last-price map that positions are valued with
        let last = self.last.lock().unwrap().clone();
        Events { rx: self.session.subscribe(), symbols: self.symbols.clone(), last, pending: Default::default(), closed: self.session.closed_signal(), done: false }
    }

    // ------------------------------------------------------------ account state

    /// Open positions and pending orders. A fresh snapshot per call is only guaranteed right after
    /// login; long-running programs should track [`Event::Transaction`] as well.
    ///
    /// Current price and profit are recomputed from live ticks (the server does not push them);
    /// swap and commission are not included, as in the terminal's per-position profit column.
    pub async fn positions_and_orders(&self) -> Result<(Vec<Position>, Vec<Order>)> {
        if !self.trade.lock().unwrap().synced {
            let f = ok(self.session.request(cmd::INIT_TRADING, &[], T_SHORT).await?)?;
            return Ok(records::init_trading(&f.payload)?);
        }
        let (mut pos, ord): (Vec<Position>, Vec<Order>) = {
            let s = self.trade.lock().unwrap();
            (s.positions.values().cloned().collect(), s.orders.values().cloned().collect())
        };
        let acct_ccy = self.account.read().unwrap().as_ref().map(|a| a.currency.clone()).unwrap_or_default();
        // cent accounts (USC) are valued in US cents: convert to USD, then × 100
        let (ccy, mult) = if acct_ccy.eq_ignore_ascii_case("USC") { ("USD".to_string(), 100.0) } else { (acct_ccy, 1.0) };
        if !pos.is_empty() {
            self.load_symbols().await?; // ids for tick lookup
        }
        // conversion symbol per quote currency: (name, true if it quotes as Q/ACCOUNT)
        let find = |pair: &str, c: &SymbolCache| -> Option<String> {
            c.by_name.keys().filter(|n| n.starts_with(pair)).min_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b))).cloned()
        };
        let mut conv_sym: HashMap<String, Option<(String, bool)>> = HashMap::new();
        let mut want: Vec<String> = vec![];
        {
            let c = self.symbols.read().unwrap();
            for p in &pos {
                want.push(p.symbol.clone());
                if let Some(q) = quote_currency(&p.symbol).filter(|q| !ccy.is_empty() && *q != ccy) {
                    let e = conv_sym.entry(q.clone()).or_insert_with(|| find(&format!("{q}{ccy}"), &c).map(|n| (n, true)).or_else(|| find(&format!("{ccy}{q}"), &c).map(|n| (n, false))));
                    if let Some((n, _)) = e {
                        want.push(n.clone());
                    }
                }
            }
        }
        let missing: Vec<String> = {
            let sub = self.subscribed.lock().unwrap();
            let c = self.symbols.read().unwrap();
            want.into_iter().filter(|n| c.by_name.get(n).is_some_and(|s| !sub.contains(&s.id))).collect()
        };
        if !missing.is_empty() {
            let names: Vec<&str> = missing.iter().map(String::as_str).collect();
            let _ = self.subscribe_ticks(&names).await;
            tokio::time::sleep(Duration::from_millis(400)).await; // first ticks
        }
        let c = self.symbols.read().unwrap();
        let last = self.last.lock().unwrap();
        let price = |name: &str| -> Option<(f64, f64)> { last.get(&c.by_name.get(name)?.id).copied().filter(|(b, a)| *b > 0.0 && *a > 0.0) };
        for p in &mut pos {
            let Some((bid, ask)) = price(&p.symbol) else { continue };
            let buy = p.side == "BUY";
            p.price_current = if buy { bid } else { ask };
            let raw = (p.price_current - p.price_open) * if buy { 1.0 } else { -1.0 } * p.volume * p.contract_size;
            let conv = match quote_currency(&p.symbol) {
                Some(q) if q == ccy => Some(1.0),
                Some(q) => match conv_sym.get(&q) {
                    Some(Some((n, true))) => price(n).map(|(b, _)| b),
                    Some(Some((n, false))) => price(n).map(|(b, _)| 1.0 / b),
                    _ => None,
                },
                None => None,
            };
            if let Some(k) = conv {
                p.profit = (raw * k * mult * 100.0).round() / 100.0;
            }
        }
        Ok((pos, ord))
    }

    pub async fn history(&self, from: i64, to: i64) -> Result<(Vec<Deal>, Vec<Order>)> {
        let f = ok(self.session.request(cmd::HISTORY, &request::history(from.max(0) as u32, to.max(0) as u32), T_LONG).await?)?;
        Ok(records::history(&f.payload)?)
    }

    // ------------------------------------------------------------ trading

    async fn guard_live(&self) -> Result<()> {
        let acct = match self.account.read().unwrap().clone() {
            Some(a) => a,
            None => return Err(Error::NotLoggedIn),
        };
        if !acct.is_demo && !self.allow_live.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(Error::LiveTradingDisabled);
        }
        Ok(())
    }

    /// Send a raw request and wait for the final execution report.
    pub async fn send_trade(&self, req: &TradeRequest) -> Result<TradeOutcome> {
        self.guard_live().await?;
        let _one = self.trading.lock().await;
        let mut rx = self.session.subscribe(); // before sending, so the report cannot be missed
        let mut closed = self.session.closed_signal();
        // once the request may be on the wire, a lost answer does not mean "not executed"
        let unknown = |why: &str| Error::Other(format!("{why}: the order may or may not have executed — check positions before retrying"));
        let ack = match self.session.request(cmd::TRADE, &req.encode(), T_SHORT).await {
            Ok(a) => a,
            Err(Error::Timeout(_)) => return Err(unknown("no answer from the server")),
            Err(Error::Closed) => return Err(unknown("connection lost while sending")),
            Err(e) => return Err(e),
        };
        let code = mt5_proto::buf::Reader::new(&ack.payload).u32(0).unwrap_or(ack.status as u32);
        if ack.status != 0 || code != 0 {
            return Ok(TradeOutcome::from_code(if code != 0 { code } else { ack.status as u32 }));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let f = tokio::select! {
                r = tokio::time::timeout_at(deadline, rx.recv()) => r.map_err(|_| unknown("accepted, but no execution report within 30 s"))?,
                _ = closed.wait_for(|c| *c) => return Err(unknown("connection lost after the order was accepted")),
            };
            match f {
                Ok(f) if f.cmd == cmd::TRADE_RESULT => match records::trade_result(&f.payload) {
                    Ok(r) if !records::is_progress(r.retcode) => return Ok(TradeOutcome::from_result(r)),
                    Ok(_) => {}
                    Err(e) => tracing::warn!("undecodable trade result: {e}"),
                },
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(n)) => tracing::warn!("{n} frames dropped while waiting for a trade result"),
                Err(broadcast::error::RecvError::Closed) => return Err(unknown("connection lost after the order was accepted")),
            }
        }
    }

    /// Market order. `side` = "buy" | "sell". Tries FOK, then IOC, then RETURN filling if the
    /// symbol rejects the filling mode.
    pub async fn market_order(&self, symbol: &str, side: &str, lots: f64, sl: f64, tp: f64, comment: &str, deviation: u32) -> Result<TradeOutcome> {
        let s = self.symbol(symbol).await?;
        let t = side_type(side)?;
        let mut last = None;
        for fill in [filling::FOK, filling::IOC, filling::RETURN] {
            let req = TradeRequest { action: action::MARKET, symbol: s.name.clone(), lots, digits: s.digits, order_type: t, filling: fill, flags: request::FLAGS_DEFAULT, sl, tp, deviation, comment: comment.into(), ..Default::default() };
            let out = self.send_trade(&req).await?;
            if out.retcode != 10030 {
                return Ok(out);
            }
            last = Some(out);
        }
        Ok(last.unwrap())
    }

    /// Close (all or part of) an open position.
    pub async fn close_position(&self, ticket: i64, lots: Option<f64>) -> Result<TradeOutcome> {
        let (pos, _) = self.positions_and_orders().await?;
        let p = pos.into_iter().find(|p| p.ticket == ticket).ok_or_else(|| Error::Other(format!("no open position {ticket}")))?;
        let s = self.symbol(&p.symbol).await?;
        let opposite = if p.side == "BUY" { order_type::SELL } else { order_type::BUY };
        let mut last = None;
        for fill in [filling::FOK, filling::IOC, filling::RETURN] {
            let req = TradeRequest { action: action::MARKET, symbol: s.name.clone(), lots: lots.unwrap_or(p.volume), digits: s.digits, order_type: opposite, filling: fill, flags: request::FLAGS_DEFAULT, position: ticket as u64, ..Default::default() };
            let out = self.send_trade(&req).await?;
            if out.retcode != 10030 {
                return Ok(out);
            }
            last = Some(out);
        }
        Ok(last.unwrap())
    }

    /// Change SL/TP of an open position: `Some(0.0)` removes a level, `None` keeps it as it is.
    pub async fn modify_position(&self, ticket: i64, sl: Option<f64>, tp: Option<f64>) -> Result<TradeOutcome> {
        let (pos, _) = self.positions_and_orders().await?;
        let p = pos.into_iter().find(|p| p.ticket == ticket).ok_or_else(|| Error::Other(format!("no open position {ticket}")))?;
        let (sl, tp) = (sl.unwrap_or(p.sl), tp.unwrap_or(p.tp));
        let s = self.symbol(&p.symbol).await?;
        let req = TradeRequest { action: action::SLTP, symbol: s.name, digits: s.digits, filling: filling::RETURN, flags: request::FLAGS_DEFAULT, sl, tp, position: ticket as u64, ..Default::default() };
        self.send_trade(&req).await
    }

    /// Move a pending order: new price and/or SL/TP (`None` keeps a value, `Some(0.0)` removes
    /// SL/TP). One request: the order is never off the book in between.
    pub async fn modify_order(&self, ticket: i64, price: Option<f64>, sl: Option<f64>, tp: Option<f64>) -> Result<TradeOutcome> {
        let (_, orders) = self.positions_and_orders().await?;
        let o = orders.into_iter().find(|o| o.ticket == ticket).ok_or_else(|| Error::Other(format!("no pending order {ticket}")))?;
        let s = self.symbol(&o.symbol).await?;
        let req = TradeRequest {
            action: action::MODIFY,
            symbol: s.name,
            lots: o.volume_current.max(o.volume_initial),
            digits: s.digits,
            order: ticket,
            order_type: o.type_id,
            filling: filling::RETURN,
            flags: request::FLAGS_DEFAULT,
            price: price.unwrap_or(o.price),
            sl: sl.unwrap_or(o.sl),
            tp: tp.unwrap_or(o.tp),
            ..Default::default()
        };
        self.send_trade(&req).await
    }

    /// Money in the account currency that a 1.0 price move is worth on 1 lot of `symbol`
    /// (contract size × profit-currency conversion; cent accounts count in cents).
    pub async fn money_per_price_unit(&self, symbol: &str) -> Result<(Symbol, SymbolSpec, f64)> {
        let (s, spec) = self.symbol_spec(symbol).await?;
        let acct = match self.cached_account() {
            Some(a) => a,
            None => self.account().await?,
        };
        let (ccy, mult) = if acct.currency.eq_ignore_ascii_case("USC") { ("USD".to_string(), 100.0) } else { (acct.currency.clone(), 1.0) };
        let profit_ccy = if spec.currency_profit.is_empty() { quote_currency(&s.name).unwrap_or_default() } else { spec.currency_profit.clone() };
        let conv = if profit_ccy.is_empty() || profit_ccy.eq_ignore_ascii_case(&ccy) {
            1.0
        } else {
            // a symbol quoting profit-ccy in account-ccy (or the other way round)
            let pick = |pair: String| -> Option<String> {
                let c = self.symbols.read().unwrap();
                c.by_name.keys().filter(|n| n.starts_with(&pair)).min_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b))).cloned()
            };
            if let Some(n) = pick(format!("{profit_ccy}{ccy}")) {
                self.quote(&n, Duration::from_secs(10)).await?.bid
            } else if let Some(n) = pick(format!("{ccy}{profit_ccy}")) {
                1.0 / self.quote(&n, Duration::from_secs(10)).await?.bid
            } else {
                return Err(Error::Other(format!("no symbol to convert {profit_ccy} into {ccy}")));
            }
        };
        let v = spec.contract_size * conv * mult;
        Ok((s, spec, v))
    }

    /// Pending order: kind = buy_limit | sell_limit | buy_stop | sell_stop.
    pub async fn pending_order(&self, symbol: &str, kind: &str, lots: f64, price: f64, sl: f64, tp: f64, comment: &str) -> Result<TradeOutcome> {
        let s = self.symbol(symbol).await?;
        let t = match kind.to_ascii_lowercase().as_str() {
            "buy_limit" => order_type::BUY_LIMIT,
            "sell_limit" => order_type::SELL_LIMIT,
            "buy_stop" => order_type::BUY_STOP,
            "sell_stop" => order_type::SELL_STOP,
            k => return Err(Error::Other(format!("unknown pending order kind {k}"))),
        };
        let req = TradeRequest { action: action::PENDING, symbol: s.name, lots, digits: s.digits, order_type: t, filling: filling::RETURN, flags: request::FLAGS_DEFAULT, price, sl, tp, comment: comment.into(), ..Default::default() };
        self.send_trade(&req).await
    }

    /// Delete a pending order (the server wants its type, price and volume repeated).
    pub async fn cancel_order(&self, ticket: i64) -> Result<TradeOutcome> {
        let (_, orders) = self.positions_and_orders().await?;
        let o = orders.into_iter().find(|o| o.ticket == ticket).ok_or_else(|| Error::Other(format!("no pending order {ticket}")))?;
        let s = self.symbol(&o.symbol).await?;
        let req = TradeRequest { action: action::REMOVE, symbol: s.name, lots: o.volume_current.max(o.volume_initial), digits: s.digits, order: ticket, order_type: o.type_id, filling: filling::RETURN, flags: request::FLAGS_DEFAULT, price: o.price, ..Default::default() };
        self.send_trade(&req).await
    }
}

fn side_type(side: &str) -> Result<u32> {
    match side.to_ascii_lowercase().as_str() {
        "buy" | "long" => Ok(order_type::BUY),
        "sell" | "short" => Ok(order_type::SELL),
        s => Err(Error::Other(format!("side must be buy or sell, got {s}"))),
    }
}

fn ok(f: Frame) -> Result<Frame> {
    if f.status != 0 {
        return Err(Error::Status { cmd: cmd::name(f.cmd), status: f.status });
    }
    Ok(f)
}

pub(crate) fn now_secs() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Stream of decoded push events.
pub struct Events {
    rx: broadcast::Receiver<Frame>,
    symbols: Arc<RwLock<SymbolCache>>,
    last: HashMap<u32, (f64, f64)>,
    pending: std::collections::VecDeque<Event>,
    closed: tokio::sync::watch::Receiver<bool>,
    done: bool,
}

impl Events {
    /// Next frame, or `None` when the connection is gone (after which the caller gets
    /// [`Event::Disconnected`] once, then `None`).
    async fn next_frame(&mut self) -> Option<Frame> {
        loop {
            if self.done || *self.closed.borrow() {
                return None;
            }
            tokio::select! {
                r = self.rx.recv() => match r {
                    Ok(f) => return Some(f),
                    Err(broadcast::error::RecvError::Lagged(n)) => tracing::warn!("event stream lagged, {n} frames dropped"),
                    Err(broadcast::error::RecvError::Closed) => return None,
                },
                _ = self.closed.changed() => {}
            }
        }
    }

    /// Next event; `None` once the connection is gone. Ticks of unknown symbols are skipped.
    pub async fn recv(&mut self) -> Option<Event> {
        loop {
            if let Some(e) = self.pending.pop_front() {
                return Some(e);
            }
            if self.done {
                return None;
            }
            let Some(f) = self.next_frame().await else {
                self.done = true;
                return Some(Event::Disconnected);
            };
            let v = self.decode(&f);
            self.pending.extend(v);
        }
    }

    /// All events carried by one frame (a tick frame can hold many ticks).
    pub fn decode(&mut self, f: &Frame) -> Vec<Event> {
        match f.cmd {
            cmd::TICK => {
                let c = self.symbols.read().unwrap();
                let last = &mut self.last;
                records::ticks(&f.payload)
                    .into_iter()
                    .filter_map(|t| {
                        let s = c.by_id.get(&t.symbol_id)?;
                        let (b, a) = t.scaled(s.digits);
                        let prev = last.get(&t.symbol_id).copied().unwrap_or((0.0, 0.0));
                        let (bid, ask) = (if b > 0.0 { b } else { prev.0 }, if a > 0.0 { a } else { prev.1 });
                        last.insert(t.symbol_id, (bid, ask));
                        if bid <= 0.0 || ask <= 0.0 {
                            return None; // first partial tick: wait until both sides are known
                        }
                        Some(Event::Tick(Quote { symbol: s.name.clone(), bid, ask, spread: ((ask - bid) * 10f64.powi(s.digits as i32)).round() / 10f64.powi(s.digits as i32), time_ms: t.time_ms }))
                    })
                    .collect()
            }
            cmd::TRADE_TRANSACTION => match records::transactions(&f.payload) {
                Ok(v) => v.into_iter().map(Event::Transaction).collect(),
                Err(e) => {
                    tracing::warn!("undecoded transaction push: {e}");
                    vec![]
                }
            },
            cmd::TRADE_RESULT => records::trade_result(&f.payload).map(|r| vec![Event::TradeResult(r)]).unwrap_or_default(),
            _ => vec![],
        }
    }

    /// Like [`Events::recv`] but yields every event of a multi-tick frame.
    pub async fn recv_batch(&mut self) -> Option<Vec<Event>> {
        if !self.pending.is_empty() {
            return Some(self.pending.drain(..).collect());
        }
        loop {
            if self.done {
                return None;
            }
            let Some(f) = self.next_frame().await else {
                self.done = true;
                return Some(vec![Event::Disconnected]);
            };
            let v = self.decode(&f);
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
}

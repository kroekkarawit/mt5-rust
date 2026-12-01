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
    allow_live: std::sync::atomic::AtomicBool,
    /// Every symbol id ticks were asked for. The server replaces its list on each SUBSCRIBE, so the
    /// whole set is sent every time (several streams can share one connection).
    subscribed: std::sync::Mutex<std::collections::BTreeSet<u32>>,
    /// Last bid/ask per symbol id: tick pushes carry only the fields that changed.
    last: Arc<std::sync::Mutex<HashMap<u32, (f64, f64)>>>,
    trade: Arc<std::sync::Mutex<TradeState>>,
    /// latest full quote of every subscribed symbol (kept by the background tracker)
    quotes: Arc<std::sync::Mutex<HashMap<u32, Quote>>>,
}

impl Client {
    /// Open `wss://{host}/terminal` and complete the hello handshake.
    pub async fn connect(host: &str) -> Result<Self> {
        let session = Session::open(host, None).await?;
        Ok(Client { session, device_id: rand::random(), symbols: Default::default(), account: RwLock::new(None), allow_live: false.into(), subscribed: Default::default(), last: Default::default(), trade: Default::default(), quotes: Default::default() })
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
        let acct = self.account().await?;
        self.start_trade_tracking().await?;
        Ok(acct)
    }

    /// Follow TRADE_TRANSACTION pushes from now on, then take the login snapshot.
    async fn start_trade_tracking(&self) -> Result<()> {
        let mut rx = self.session.subscribe(); // before the snapshot, so nothing is missed
        let st = self.trade.clone();
        let (symbols, last, quotes) = (self.symbols.clone(), self.last.clone(), self.quotes.clone());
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
        let a = records::account(&f.payload)?;
        *self.account.write().unwrap() = Some(a.clone());
        Ok(a)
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

    pub async fn symbols(&self) -> Result<Vec<Symbol>> {
        {
            let c = self.symbols.read().unwrap();
            if !c.by_name.is_empty() {
                let mut v: Vec<_> = c.by_name.values().cloned().collect();
                v.sort_by(|a, b| a.name.cmp(&b.name));
                return Ok(v);
            }
        }
        let f = ok(self.session.request(cmd::SYMBOLS, &[], T_LONG).await?)?;
        let list = records::symbols(&f.payload)?;
        let mut c = self.symbols.write().unwrap();
        for s in &list {
            c.by_name.insert(s.name.clone(), s.clone());
            c.by_id.insert(s.id, s.clone());
        }
        Ok(list)
    }

    /// Exact name first, then case-insensitive, then the shortest name that starts with it
    /// (so `XAUUSD` finds `XAUUSDm` on Exness).
    pub async fn symbol(&self, name: &str) -> Result<Symbol> {
        let list = self.symbols().await?;
        if let Some(s) = list.iter().find(|s| s.name == name) {
            return Ok(s.clone());
        }
        if let Some(s) = list.iter().find(|s| s.name.eq_ignore_ascii_case(name)) {
            return Ok(s.clone());
        }
        let up = name.to_ascii_uppercase();
        list.iter().filter(|s| s.name.to_ascii_uppercase().starts_with(&up)).min_by_key(|s| s.name.len()).cloned().ok_or_else(|| Error::UnknownSymbol(name.into()))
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
        let mut c = self.candles(symbol, tf, now - span, now).await?;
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
        Events { rx: self.session.subscribe(), symbols: self.symbols.clone(), last: self.last.clone(), pending: Default::default() }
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
        let ccy = self.account.read().unwrap().as_ref().map(|a| a.currency.clone()).unwrap_or_default();
        // symbols whose ticks we need: each position's, plus a converter when it quotes in another currency
        let mut want: Vec<String> = vec![];
        if !pos.is_empty() {
            self.symbols().await?; // load the symbol cache (ids for tick lookup)
        }
        for p in &pos {
            want.push(p.symbol.clone());
            if let Some(q) = quote_currency(&p.symbol).filter(|q| !ccy.is_empty() && *q != ccy) {
                for pair in [format!("{ccy}{q}"), format!("{q}{ccy}")] {
                    if let Ok(s) = self.symbol(&pair).await {
                        want.push(s.name);
                        break;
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
        let price = |name: &str| -> Option<(f64, f64)> {
            let id = self.symbols.read().unwrap().by_name.get(name)?.id;
            self.last.lock().unwrap().get(&id).copied().filter(|(b, a)| *b > 0.0 && *a > 0.0)
        };
        let rate = |q: &str| -> Option<f64> {
            // account-currency value of one unit of `q`
            let names: Vec<String> = self.symbols.read().unwrap().by_name.keys().cloned().collect();
            let find = |pair: String| names.iter().filter(|n| n.starts_with(&pair)).min_by_key(|n| n.len()).cloned();
            if let Some(n) = find(format!("{q}{ccy}")) {
                return price(&n).map(|(b, _)| b);
            }
            find(format!("{ccy}{q}")).and_then(|n| price(&n)).map(|(b, _)| 1.0 / b)
        };
        for p in &mut pos {
            let Some((bid, ask)) = price(&p.symbol) else { continue };
            let buy = p.side == "BUY";
            p.price_current = if buy { bid } else { ask };
            let raw = (p.price_current - p.price_open) * if buy { 1.0 } else { -1.0 } * p.volume * p.contract_size;
            let conv = match quote_currency(&p.symbol) {
                Some(q) if q == ccy => Some(1.0),
                Some(q) => rate(&q),
                None => None,
            };
            if let Some(k) = conv {
                p.profit = (raw * k * 100.0).round() / 100.0;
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
        let mut rx = self.session.subscribe(); // before sending, so the report cannot be missed
        let ack = self.session.request(cmd::TRADE, &req.encode(), T_SHORT).await?;
        let code = mt5_proto::buf::Reader::new(&ack.payload).u32(0).unwrap_or(ack.status as u32);
        if ack.status != 0 || code != 0 {
            return Ok(TradeOutcome::from_code(if code != 0 { code } else { ack.status as u32 }));
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let f = tokio::time::timeout_at(deadline, rx.recv()).await.map_err(|_| Error::Timeout("trade result"))?;
            match f {
                Ok(f) if f.cmd == cmd::TRADE_RESULT => {
                    let r = records::trade_result(&f.payload)?;
                    if !records::is_progress(r.retcode) {
                        return Ok(TradeOutcome::from_result(r));
                    }
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return Err(Error::Closed),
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

    /// Change SL/TP of an open position (0 = remove).
    pub async fn modify_position(&self, ticket: i64, sl: f64, tp: f64) -> Result<TradeOutcome> {
        let (pos, _) = self.positions_and_orders().await?;
        let p = pos.into_iter().find(|p| p.ticket == ticket).ok_or_else(|| Error::Other(format!("no open position {ticket}")))?;
        let s = self.symbol(&p.symbol).await?;
        let req = TradeRequest { action: action::SLTP, symbol: s.name, digits: s.digits, filling: filling::RETURN, flags: request::FLAGS_DEFAULT, sl, tp, position: ticket as u64, ..Default::default() };
        self.send_trade(&req).await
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
    last: Arc<std::sync::Mutex<HashMap<u32, (f64, f64)>>>,
    pending: std::collections::VecDeque<Event>,
}

impl Events {
    /// Next event; `None` once the connection is gone. Ticks of unknown symbols are skipped.
    pub async fn recv(&mut self) -> Option<Event> {
        loop {
            if let Some(e) = self.pending.pop_front() {
                return Some(e);
            }
            let f = match self.rx.recv().await {
                Ok(f) => f,
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    tracing::warn!("event stream lagged, {n} frames dropped");
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            };
            self.pending.extend(self.decode(&f));
        }
    }

    /// All events carried by one frame (a tick frame can hold many ticks).
    pub fn decode(&self, f: &Frame) -> Vec<Event> {
        match f.cmd {
            cmd::TICK => {
                let c = self.symbols.read().unwrap();
                let mut last = self.last.lock().unwrap();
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
        loop {
            match self.rx.recv().await {
                Ok(f) => {
                    let v = self.decode(&f);
                    if !v.is_empty() {
                        return Some(v);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}

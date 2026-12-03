//! `mt5 tui`: a terminal trading screen. Candlestick chart with indicators, watchlist, positions /
//! orders / history, one-click trading. Everything goes through the account's background session,
//! so the live-trading guard and the order lock are the same as for the CLI.

use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{Event as TermEvent, EventStream, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use futures_util::StreamExt;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::Marker;
use ratatui::text::{Line, Span};
use ratatui::widgets::canvas::{Canvas, Line as CLine};
use ratatui::widgets::{Block, Cell, Clear, Paragraph, Row, Table, TableState};
use ratatui::Frame;
use serde_json::Value;
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

use crate::draw::{self, Tool};
use crate::{accounts, alerts, daemon, human, ta, Creds};

/// Why the screen closed.
pub enum Exit {
    Quit,
    /// Open this saved account instead.
    Switch(String),
    /// Run the add-account wizard.
    Add,
}

const TFS: [&str; 9] = ["M1", "M5", "M15", "M30", "H1", "H4", "D1", "W1", "MN1"];
const TF_SECS: [i64; 9] = [60, 300, 900, 1800, 3600, 14400, 86400, 0, 0]; // W1/MN1: no live bar roll
const LOAD: usize = 800;
/// Horizontal zoom levels: (screen cells per candle, bars per candle). Zooming out makes the
/// candles thinner, down to one line per candle; bars are never merged (switch timeframe for more history).
/// (Drawings and the chart geometry assume one bar per column; merging bars would need them changed.)
const ZOOMS: [(u16, usize); 5] = [(6, 1), (4, 1), (3, 1), (2, 1), (1, 1)];
const ZOOM_DEFAULT: usize = 3;
const DEFAULT_WATCH: [&str; 7] = ["XAUUSD", "GOLD", "EURUSD", "GBPUSD", "USDJPY", "BTCUSD", "US30"];

const UP: Color = Color::Rgb(38, 166, 154);
const DOWN: Color = Color::Rgb(239, 83, 80);
const DIM: Color = Color::DarkGray;

#[derive(Clone, Copy, Debug)]
struct Bar {
    t: i64,
    o: f64,
    h: f64,
    l: f64,
    c: f64,
    /// tick volume (MT5 has no real volume for CFDs)
    v: f64,
}

/// What the screen remembers per account between runs (`~/.config/mt5-rust/view/<account>.json`).
#[derive(serde::Serialize, serde::Deserialize, Default, PartialEq, Clone)]
#[serde(default)]
struct View {
    symbol: Option<String>,
    tf: Option<String>,
    zoom: Option<usize>,
    vscale: Option<f64>,
    overlay: Option<usize>,
    osc: Option<usize>,
    lots: Option<f64>,
    tab: Option<usize>,
    watch: Vec<String>,
    crosshair: Option<bool>,
    /// Settings → Chart → SHOW: ask line, trades from history, candle countdown
    show_ask: Option<bool>,
    show_trades: Option<bool>,
    show_countdown: Option<bool>,
    show_volume: Option<bool>,
    /// index into STYLE_NAMES
    chart_style: Option<usize>,
}

/// Settings → Chart → SHOW, in order (index into `App::show`).
const SHOW_NAMES: [&str; 4] = ["Bid and Ask lines (bid white, ask red)", "Trades of the last 30 days (▲ buy blue, ▼ sell red)", "Time left on the candle, under the price", "Tick volume, at the bottom of the chart"];
const SHOW_ASK: usize = 0;
const SHOW_TRADES: usize = 1;
const SHOW_COUNTDOWN: usize = 2;
const SHOW_VOLUME: usize = 3;
/// Colour of a buy deal's arrow.
const BUY_ARROW: Color = Color::Rgb(70, 140, 255);

const OVERLAYS: [Overlay; 4] = [Overlay::None, Overlay::Sma, Overlay::Ema, Overlay::Bands];
const OSCS: [Osc; 4] = [Osc::None, Osc::Rsi, Osc::Macd, Osc::Atr];

fn view_path(account: &str) -> std::path::PathBuf {
    accounts::base().join("view").join(format!("{account}.json"))
}

fn load_view(account: &str) -> View {
    std::fs::read_to_string(view_path(account)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

#[derive(Clone, Copy, PartialEq)]
enum Overlay {
    None,
    Sma,
    Ema,
    Bands,
}
#[derive(Clone, Copy, PartialEq)]
enum Osc {
    None,
    Rsi,
    Macd,
    Atr,
}
#[derive(Clone, Copy, PartialEq)]
enum Focus {
    Chart,
    Watch,
    Bottom,
}

struct WatchItem {
    name: String,
    digits: u32,
    bid: f64,
    ask: f64,
    up: Option<bool>,
}

enum Msg {
    Spec { name: String, digits: u32, min: f64, step: f64, max: f64 },
    Watch(Vec<(String, u32)>),
    Bars { sym: String, tf: usize, bars: Vec<Bar>, older: bool },
    Summary(Value),
    History(Vec<Value>),
    Tick(Value),
    Done(String, bool),
    Err(String),
    Info(String),
    /// an EA was started or stopped: (message, ok)
    EaDone(String, bool),
    /// `ea inputs`: the EA's id and its changeable settings
    EaInputs(String, Vec<Value>),
    /// connecting an alert channel: a step, then the result
    /// token accepted and saved; still waiting for Start
    AlertTelegramSaved(alerts::Telegram),
    AlertTelegram(alerts::Telegram),
    AlertDiscord(alerts::Discord),
    AlertFailed(String),
    Accounts(Vec<(accounts::Entry, bool)>),
    Eas(Vec<Value>),
    /// the tick stream of this generation ended (connection lost or session restarted)
    StreamEnded(u64),
    /// recent log lines of the EA shown in the EA tab
    EaLog(String),
    /// a stream of this generation is open
    StreamOpened(u64, tokio::task::JoinHandle<()>),
    /// a page of older bars could not be loaded (allow another try)
    OlderFailed(String),
    /// a summary poll finished without data
    SummaryFailed(String),
}

/// Something on screen a left click acts on (recorded while drawing).
#[derive(Clone, Copy)]
enum Hit {
    Tf(usize),
    Account,
    Tab(usize),
    /// table body: the row under the click is `offset + (y - top)`
    Watch { offset: usize },
    Bottom { offset: usize },
    Accounts { offset: usize },
    /// a row of the settings popup
    Settings { offset: usize },
    SettingsTab(usize),
    /// the gear at the top right
    Gear,
    /// "✎ Draw" in the chart's title
    Draw,
    /// a row of the Draw menu
    DrawMenu { offset: usize },
}

/// A horizontal line across the chart: price, colour, character, tag on its left.
type PriceLine = (f64, Color, char, String);

/// Colour of the chart drawings.
const PEN: Color = Color::Rgb(90, 150, 255);

/// Placing a drawing: the tool, its first point once set, and the screen cell being pointed at
/// (by the mouse, or moved with the arrow keys).
#[derive(Clone, Copy)]
struct Pen {
    tool: Tool,
    first: Option<draw::Pt>,
    at: Option<(u16, u16)>,
}

/// Rows of the Draw menu: the tools, the eraser, a gap, then undo and remove-all.
const ROW_MOVE: usize = Tool::ALL.len();
const ROW_ALERT: usize = ROW_MOVE + 1;
const ROW_ERASER: usize = ROW_ALERT + 1;
const ROW_GAP: usize = ROW_ERASER + 1;
const ROW_UNDO: usize = ROW_GAP + 1;
const ROW_CLEAR: usize = ROW_GAP + 2;
const DRAW_ROWS: usize = ROW_CLEAR + 1;
/// Colour of the drawing the eraser is on.
const ERASE: Color = Color::Rgb(255, 80, 80);
/// Colour of the drawing the alert tool is on, and of armed alerts.
const ALERT: Color = Color::Rgb(255, 150, 40);
/// Colour of the drawing the move tool is on, or carrying.
const MOVING: Color = Color::Rgb(255, 196, 60);

/// A drawing picked up by the move tool: where it was, and how far it has been moved.
#[derive(Clone)]
struct Grab {
    idx: usize,
    orig: draw::Drawing,
    /// the list before the move, put back on Esc
    list: Vec<draw::Drawing>,
    /// the mouse cell it was picked up at (None: moved with keys)
    from: Option<(u16, u16)>,
    /// bars sideways and price up
    dk: i64,
    dp: f64,
}

/// What the text box in the settings is asking for.
#[derive(Clone, Copy, PartialEq)]
enum Ask {
    TelegramToken,
    DiscordWebhook,
    DisconnectWait,
}

/// One EA's settings in the form: what `ea inputs` gave, and what is typed.
struct EaForm {
    id: String,
    /// (key, label, kind, min, max, value as sent back, value first shown)
    rows: Vec<(String, String, String, f64, f64, String, String)>,
    sel: usize,
    /// typing into a row replaces what it showed
    touched: bool,
}

/// Tabs of the settings popup.
const SETTINGS_TABS: [&str; 3] = ["Chart", "EAs", "Alerts"];
/// How the price is drawn (Settings → Chart → CHART TYPE).
#[derive(Clone, Copy, PartialEq, Default)]
enum ChartKind {
    #[default]
    Candles,
    HeikinAshi,
    Bars,
    Line,
    /// candles whose body is as wide as the bar's volume (thin body: little volume)
    CandleVolume,
}
// appended, not inserted: views save the index
const STYLE_NAMES: [(ChartKind, &str); 5] = [(ChartKind::Candles, "Candles"), (ChartKind::HeikinAshi, "Heikin Ashi"), (ChartKind::Bars, "Bars (OHLC)"), (ChartKind::Line, "Line (close)"), (ChartKind::CandleVolume, "Candle volume (body width = volume)")];
const OVERLAY_NAMES: [(Overlay, &str); 4] = [(Overlay::None, "no overlay"), (Overlay::Sma, "MA 20 / 50"), (Overlay::Ema, "EMA 20 / 50"), (Overlay::Bands, "Bollinger Bands 20")];
const OSC_NAMES: [(Osc, &str); 4] = [(Osc::None, "no oscillator"), (Osc::Rsi, "RSI 14"), (Osc::Macd, "MACD 12 26 9"), (Osc::Atr, "ATR 14")];

struct App {
    creds: Creds,
    live: bool,
    account_name: String,
    tx: UnboundedSender<Msg>,
    symbol: String,
    digits: u32,
    lot_min: f64,
    lot_step: f64,
    lots: f64,
    tf: usize,
    bars: Vec<Bar>,
    loading_older: bool,
    no_more: bool,
    scroll: usize,
    zoom: usize,
    /// vertical stretch of the price axis (1 = fit visible bars)
    vscale: f64,
    /// raw bars on screen at the last draw (to know how much history to keep loaded)
    view: std::cell::Cell<usize>,
    /// `x`: crosshair follows the mouse over the chart
    cross_on: bool,
    /// mouse position over the chart (while the crosshair is on)
    cross: Option<(u16, u16)>,
    /// ruler: first click locks `ruler_a`, the second click (or the end of a drag) fixes `ruler_b`;
    /// points are (bar time, price) so they stay put while zooming and scrolling
    ruler_a: Option<(i64, f64)>,
    ruler_b: Option<(i64, f64)>,
    drag_from: Option<(u16, u16)>,
    /// the Draw menu is open, on this row
    draw_menu: Option<usize>,
    pen: Option<Pen>,
    /// this symbol's drawings (`drawings_for` says which symbol they were loaded for)
    drawings: Vec<draw::Drawing>,
    drawings_for: String,
    /// drawings.json's time when they were loaded (another window may change it)
    drawings_seen: Option<std::time::SystemTime>,
    /// "Remove all" was picked once: the second pick removes
    clear_armed: bool,
    /// the eraser or the move tool is on, over drawing `pick_target` (index into `drawings`)
    erasing: bool,
    /// with `erasing`: the alert tool, which picks drawings the same way but arms / disarms a
    /// price alert on the one clicked instead of removing it
    alerting: bool,
    moving: bool,
    /// Settings → Chart → SHOW switches (SHOW_ASK, SHOW_TRADES, SHOW_COUNTDOWN)
    show: [bool; 4],
    style: ChartKind,
    /// server clock minus this machine's, from the ticks (bar times are server time)
    server_off: Option<i64>,
    grab: Option<Grab>,
    pick_target: Option<usize>,
    /// this symbol's drawings before each change, for Undo (newest last)
    undo: Vec<Vec<draw::Drawing>>,
    /// screen cell → drawing it shows (index into `drawings`), for a right-click to remove it
    drawn: std::cell::RefCell<std::collections::HashMap<(u16, u16), usize>>,
    /// chart rows of this frame's position lines that can be dragged: (row, ticket, which)
    grips: std::cell::RefCell<Vec<(u16, i64, Grip)>>,
    /// a position line being dragged to a new price
    sltp_drag: Option<SlTpDrag>,
    /// where "✎ Draw" is, to open the menu under it
    draw_btn: std::cell::Cell<Rect>,
    /// panning the chart with the mouse: (column where the drag started, scroll at that moment)
    pan_from: Option<(u16, usize)>,
    /// chart geometry from the last draw, to turn screen cells into bars and prices
    geom: std::cell::RefCell<Option<Geom>>,
    overlay: Overlay,
    osc: Osc,
    watch: Vec<WatchItem>,
    watch_state: TableState,
    stream: Option<tokio::task::JoinHandle<()>>,
    /// bumped on every (re)start so a late "ended" from an old stream is ignored
    stream_gen: u64,
    /// when the last tick arrived, or the stream was (re)started
    last_tick: std::time::Instant,
    /// the stream dropped and is being reopened
    reconnecting: bool,
    summary: Option<Value>,
    /// `mt5 ea list` of this account
    eas: Vec<Value>,
    history: Vec<Value>,
    tab: usize,
    ea_log: String,
    lot_max: f64,
    /// lots go back to the minimum once the next symbol's spec arrives (2 lots of EURUSD must
    /// not become 2 lots of gold)
    reset_lots: bool,
    /// trade requests sent and not answered yet: no second order on top of an unanswered one
    inflight: usize,
    summary_busy: bool,
    /// the last frame was the "terminal too small" notice: dialogs are not visible
    too_small: std::cell::Cell<bool>,
    /// clickable areas of the last frame, in drawing order
    hits: std::cell::RefCell<Vec<(Rect, Hit)>>,
    /// mouse pointer shape last asked of the terminal
    pointer: &'static str,
    /// what is under the mouse and clickable: (area, is a list row) — drawn highlighted
    hovered: Option<(Rect, bool)>,
    bottom_state: TableState,
    focus: Focus,
    status: Option<(String, bool, Instant)>,
    confirm: Option<(String, Vec<String>)>,
    /// SL/TP editor for an open position
    edit: Option<Edit>,
    /// Order ticket for `b`/`s`: (side, lots as typed)
    ticket: Option<(&'static str, String)>,
    accts: Option<Vec<(accounts::Entry, bool)>>,
    accts_state: TableState,
    /// `n`: alert settings (channels, then events), edited in place
    alerts: alerts::Config,
    /// the settings popup, open on this tab
    settings: Option<usize>,
    settings_state: TableState,
    /// text box over the settings: (what, typed so far)
    ask: Option<(Ask, String)>,
    /// Settings → EAs → Enter: an EA's settings being changed
    ea_form: Option<EaForm>,
    /// a channel is being connected (Telegram waits for Start): the step to show
    alert_busy: Option<String>,
    /// last saved view (to write only on change)
    saved: View,
    exit: Exit,
    quit: bool,
}

fn spawn<F>(tx: &UnboundedSender<Msg>, fut: F)
where
    F: std::future::Future<Output = Msg> + Send + 'static,
{
    let tx = tx.clone();
    tokio::spawn(async move {
        let _ = tx.send(fut.await);
    });
}

fn bars_from(v: &Value) -> Vec<Bar> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|b| Some(Bar {
                    t: b.get("time")?.as_i64()?,
                    o: b.get("open")?.as_f64()?,
                    h: b.get("high")?.as_f64()?,
                    l: b.get("low")?.as_f64()?,
                    c: b.get("close")?.as_f64()?,
                    v: b.get("tick_volume").and_then(Value::as_f64).unwrap_or(0.0),
                }))
                .collect()
        })
        .unwrap_or_default()
}

fn args(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

fn fmt_px(x: f64, digits: u32) -> String {
    format!("{x:.0$}", digits as usize)
}

fn lot_decimals(step: f64) -> usize {
    let mut d = 0;
    let mut s = step;
    while d < 4 && (s - s.round()).abs() > 1e-9 {
        s *= 10.0;
        d += 1;
    }
    d
}

impl App {
    fn info(&mut self, s: impl Into<String>, err: bool) {
        self.status = Some((s.into(), err, Instant::now()));
    }

    fn is_demo(&self) -> bool {
        self.summary.as_ref().and_then(|s| s.pointer("/account/is_demo")).and_then(Value::as_bool).unwrap_or(false)
    }

    fn positions(&self) -> Vec<Value> {
        self.summary.as_ref().and_then(|s| s.get("positions")).and_then(Value::as_array).cloned().unwrap_or_default()
    }

    fn currency(&self) -> String {
        self.summary.as_ref().and_then(|s| s.pointer("/account/currency")).and_then(Value::as_str).unwrap_or("").to_string()
    }

    /// "+$6.66" / "-5.00 EUR"
    fn money(&self, v: f64) -> String {
        let ccy = self.currency();
        let sign = if v < 0.0 { "-" } else { "+" };
        if ccy == "USD" || ccy.is_empty() { format!("{sign}${:.2}", v.abs()) } else { format!("{sign}{:.2} {ccy}", v.abs()) }
    }

    /// Profit of an open position if it closed at `price` (no swap/commission).
    fn pnl_at(&self, p: &Value, price: f64) -> Option<f64> {
        let f = |k: &str| p[k].as_f64().unwrap_or(0.0);
        let dir = if p["side"].as_str() == Some("BUY") { 1.0 } else { -1.0 };
        let per_unit = dir * f("volume") * f("contract_size");
        if per_unit == 0.0 || price <= 0.0 {
            return None;
        }
        // value of one unit of the quote currency in the account currency
        let sym = p["symbol"].as_str().unwrap_or("");
        let base: String = sym.chars().take_while(|c| c.is_ascii_uppercase()).collect();
        let quote_is_ccy = base.len() == 6 && base[3..] == self.currency();
        let k = if quote_is_ccy || self.currency().is_empty() {
            1.0
        } else {
            // learn it from the position's current profit (needs a move big enough to measure)
            let now = (f("price_current") - f("price_open")) * per_unit;
            if f("profit").abs() >= 1.0 && now.abs() > 1e-9 { f("profit") / now } else { return None }
        };
        Some((price - f("price_open")) * per_unit * k)
    }

    fn orders(&self) -> Vec<Value> {
        self.summary.as_ref().and_then(|s| s.get("orders")).and_then(Value::as_array).cloned().unwrap_or_default()
    }

    fn load_symbol(&mut self, name: &str) {
        let c = self.creds.clone();
        let name = name.to_string();
        spawn(&self.tx, async move {
            match daemon::run_json(&c, args(&["symbol", &name]), false).await {
                Ok((v, _)) => {
                    let v = v.into_iter().next().unwrap_or_default();
                    Msg::Spec {
                        name: v.pointer("/symbol/name").and_then(Value::as_str).unwrap_or(&name).to_string(),
                        digits: v.pointer("/symbol/digits").and_then(Value::as_u64).unwrap_or(2) as u32,
                        min: v.pointer("/spec/volume_min").and_then(Value::as_f64).unwrap_or(0.01),
                        max: v.pointer("/spec/volume_max").and_then(Value::as_f64).filter(|x| *x > 0.0).unwrap_or(f64::INFINITY),
                        step: v.pointer("/spec/volume_step").and_then(Value::as_f64).unwrap_or(0.01),
                    }
                }
                Err(e) => Msg::Err(format!("{name}: {e}")),
            }
        });
    }

    fn load_bars(&mut self) {
        self.bars.clear();
        self.scroll = 0;
        self.no_more = false;
        self.loading_older = false;
        let (c, sym, tf) = (self.creds.clone(), self.symbol.clone(), self.tf);
        spawn(&self.tx, async move {
            match daemon::run_json(&c, args(&["bars", &sym, "--tf", TFS[tf], "--count", &LOAD.to_string()]), false).await {
                Ok((v, _)) => Msg::Bars { sym, tf, bars: bars_from(&v.into_iter().next().unwrap_or_default()), older: false },
                Err(e) => Msg::Err(format!("bars: {e}")),
            }
        });
    }

    /// Fetch recent bars and merge them in (fills a gap after a reconnect, keeps scroll/zoom).
    fn load_bars_keep_view(&self) {
        let (c, sym, tf) = (self.creds.clone(), self.symbol.clone(), self.tf);
        spawn(&self.tx, async move {
            match daemon::run_json(&c, args(&["bars", &sym, "--tf", TFS[tf], "--count", "500"]), false).await {
                Ok((v, _)) => Msg::Bars { sym, tf, bars: bars_from(&v.into_iter().next().unwrap_or_default()), older: false },
                Err(e) => Msg::Err(format!("bars: {e}")),
            }
        });
    }

    fn refresh_last_bars(&self) {
        let (c, sym, tf) = (self.creds.clone(), self.symbol.clone(), self.tf);
        spawn(&self.tx, async move {
            match daemon::run_json(&c, args(&["bars", &sym, "--tf", TFS[tf], "--count", "3"]), false).await {
                Ok((v, _)) => Msg::Bars { sym, tf, bars: bars_from(&v.into_iter().next().unwrap_or_default()), older: false },
                Err(e) => Msg::Err(format!("bars: {e}")),
            }
        });
    }

    fn load_older(&mut self) {
        if self.loading_older || self.no_more || self.bars.is_empty() {
            return;
        }
        self.loading_older = true;
        let first = self.bars[0].t;
        // about one page of bars (weekends make it fewer; the next scroll asks again)
        let span = (TF_SECS[self.tf].max(60) * LOAD as i64 * 3 / 2).max(3 * 86400);
        let (c, sym, tf) = (self.creds.clone(), self.symbol.clone(), self.tf);
        spawn(&self.tx, async move {
            let (from, to) = ((first - span).to_string(), (first - 1).to_string());
            match daemon::run_json(&c, args(&["bars", &sym, "--tf", TFS[tf], "--from", &from, "--to", &to]), false).await {
                Ok((v, _)) => Msg::Bars { sym, tf, bars: bars_from(&v.into_iter().next().unwrap_or_default()), older: true },
                Err(e) => Msg::OlderFailed(format!("{e}")),
            }
        });
    }

    fn refresh_eas(&self) {
        let c = self.creds.clone();
        spawn(&self.tx, async move {
            match daemon::run_json(&c, args(&["ea", "list"]), false).await {
                Ok((v, 0)) => Msg::Eas(v.into_iter().next().and_then(|x| x.as_array().cloned()).unwrap_or_default()),
                Ok(_) => Msg::Eas(vec![]),
                Err(e) => Msg::Err(format!("EA list: {e}")), // keep the last list on a hiccup
            }
        });
    }

    /// Log tail of the selected EA (EA tab).
    fn refresh_ea_log(&self) {
        let Some(id) = self.eas.get(self.bottom_state.selected().unwrap_or(0)).or(self.eas.first()).and_then(|e| e["id"].as_str()).map(String::from) else { return };
        let c = self.creds.clone();
        spawn(&self.tx, async move {
            match daemon::run_json(&c, args(&["ea", "logs", &id, "-n", "200"]), false).await {
                Ok((v, _)) => Msg::EaLog(v.into_iter().next().and_then(|x| x["log"].as_str().map(String::from)).unwrap_or_default()),
                Err(e) => Msg::EaLog(format!("(log: {e})")),
            }
        });
    }

    /// Running EAs, the one trading the chart symbol first.
    fn active_eas(&self) -> Vec<&Value> {
        let mut v: Vec<&Value> = self.eas.iter().filter(|e| e["running"].as_bool() == Some(true)).collect();
        v.sort_by_key(|e| e.pointer("/settings/symbol").and_then(Value::as_str) != Some(self.symbol.as_str()));
        v
    }

    /// Position tickets opened by a running or stopped EA.
    fn ea_tickets(&self) -> Vec<i64> {
        self.eas.iter().filter_map(|e| e.pointer("/state/ticket").and_then(Value::as_i64)).collect()
    }

    fn refresh_summary(&mut self) {
        if self.summary_busy {
            return; // the last poll has not come back: do not stack them up
        }
        self.summary_busy = true;
        let c = self.creds.clone();
        spawn(&self.tx, async move {
            match daemon::run_json(&c, args(&["summary"]), false).await {
                Ok((v, _)) => Msg::Summary(v.into_iter().next().unwrap_or_default()),
                Err(e) => Msg::SummaryFailed(format!("{e}")),
            }
        });
    }

    fn refresh_history(&self) {
        let c = self.creds.clone();
        spawn(&self.tx, async move {
            match daemon::run_json(&c, args(&["history", "--days", "30"]), false).await {
                Ok((v, _)) => {
                    let mut deals: Vec<Value> = v.into_iter().next().and_then(|x| x.get("deals").and_then(Value::as_array).cloned()).unwrap_or_default();
                    deals.reverse();
                    Msg::History(deals)
                }
                Err(e) => Msg::Err(format!("history: {e}")),
            }
        });
    }

    fn resolve_watch(&self, names: Vec<String>) {
        let c = self.creds.clone();
        spawn(&self.tx, async move {
            let mut out: Vec<(String, u32)> = vec![];
            for n in names {
                if let Ok((v, _)) = daemon::run_json(&c, args(&["symbol", &n]), false).await {
                    let v = v.into_iter().next().unwrap_or_default();
                    if let Some(name) = v.pointer("/symbol/name").and_then(Value::as_str) {
                        if !out.iter().any(|(x, _)| x == name) {
                            out.push((name.to_string(), v.pointer("/symbol/digits").and_then(Value::as_u64).unwrap_or(2) as u32));
                        }
                    }
                }
            }
            Msg::Watch(out)
        });
    }

    fn restart_stream(&mut self) {
        if let Some(h) = self.stream.take() {
            h.abort();
        }
        let mut argv = vec!["ticks".to_string()];
        argv.extend(self.watch.iter().map(|w| w.name.clone()));
        self.stream_gen += 1;
        let gen = self.stream_gen;
        self.last_tick = std::time::Instant::now();
        let (tx2, mut rx2) = unbounded_channel::<Value>();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            while let Some(v) = rx2.recv().await {
                if tx.send(Msg::Tick(v)).is_err() {
                    return;
                }
            }
            // the stream task finished (or failed to open): reconnect
            let _ = tx.send(Msg::StreamEnded(gen));
        });
        // opened off the UI loop: a session that is slow to answer must not freeze the screen
        let (c, tx) = (self.creds.clone(), self.tx.clone());
        tokio::spawn(async move {
            let m = match tokio::time::timeout(Duration::from_secs(10), daemon::open_stream(&c, argv, tx2)).await {
                Ok(Ok(h)) => Msg::StreamOpened(gen, h),
                Ok(Err(e)) => Msg::Err(format!("tick stream: {e}; retrying")),
                Err(_) => Msg::Err("tick stream: session not answering; retrying".into()),
            };
            let _ = tx.send(m);
        });
        // counts as open until it reports otherwise (StreamEnded), so the timer does not pile up opens
        self.stream = Some(tokio::spawn(async {}));
    }

    /// Reopen the stream after it dropped, and reload what was missed meanwhile.
    fn reconnect(&mut self) {
        self.reconnecting = true;
        self.restart_stream();
        self.load_bars_keep_view();
        self.refresh_summary();
        self.refresh_eas();
    }

    fn switch_symbol(&mut self, name: String) {
        if name != self.symbol {
            self.reset_lots = true;
        }
        self.symbol = name.clone();
        self.load_symbol(&name);
        self.load_bars();
    }

    // ------------------------------------------------------------- trading

    fn trade(&mut self, argv: Vec<String>, desc: String, always_confirm: bool) {
        if self.inflight > 0 {
            self.info("the previous order has not been answered yet", true);
            return;
        }
        let demo = self.is_demo();
        if !demo && !self.live {
            self.info("REAL account: trading is off. Restart with `mt5 tui --live` to allow it", true);
            return;
        }
        if always_confirm {
            self.confirm = Some((desc, argv));
        } else {
            self.exec_trade(argv, desc);
        }
    }

    fn exec_trade(&mut self, argv: Vec<String>, desc: String) {
        if self.inflight > 0 {
            self.info("the previous order has not been answered yet", true);
            return;
        }
        self.inflight += 1;
        self.info(format!("{desc} …"), false);
        let (c, live) = (self.creds.clone(), self.live);
        spawn(&self.tx, async move {
            let (text, ok) = match daemon::run_json(&c, argv.clone(), live).await {
                Ok((v, code)) => {
                    let v = v.into_iter().next().unwrap_or_default();
                    match v.as_array() {
                        Some(list) => {
                            let ok = list.iter().filter(|x| x.pointer("/result/ok").and_then(Value::as_bool).unwrap_or(false)).count();
                            (format!("{desc}: {ok} done, {} failed", list.len() - ok), ok == list.len())
                        }
                        None if code != 0 || v.get("error").is_some() => {
                            let why = v.get("error").and_then(Value::as_str).map(String::from).unwrap_or_else(|| format!("{} {}", v["retcode_name"].as_str().unwrap_or("?"), v["comment"].as_str().unwrap_or("")));
                            (format!("✗ {desc} REJECTED: {why}"), false)
                        }
                        None => verify(&c, &argv, &desc, &v).await,
                    }
                }
                // the request may have reached the server before the session went away
                Err(e) => (format!("⚠ {desc}: no answer ({e}) — the order may have gone through; check Positions before retrying"), false),
            };
            Msg::Done(text, ok)
        });
    }

    fn view(&self) -> View {
        View {
            symbol: Some(self.symbol.clone()),
            tf: Some(TFS[self.tf].to_string()),
            zoom: Some(self.zoom),
            vscale: Some(self.vscale),
            overlay: OVERLAYS.iter().position(|o| *o == self.overlay),
            osc: OSCS.iter().position(|o| *o == self.osc),
            lots: Some(self.lots),
            tab: Some(self.tab),
            crosshair: Some(self.cross_on),
            show_ask: Some(self.show[SHOW_ASK]),
            show_trades: Some(self.show[SHOW_TRADES]),
            show_countdown: Some(self.show[SHOW_COUNTDOWN]),
            show_volume: Some(self.show[SHOW_VOLUME]),
            chart_style: STYLE_NAMES.iter().position(|(s, _)| *s == self.style),
            watch: self.watch.iter().map(|w| w.name.clone()).collect(),
        }
    }

    fn save_view(&mut self) {
        let v = self.view();
        if v == self.saved || std::env::var_os("MT5_TUI_SNAPSHOT").is_some() {
            return;
        }
        let p = view_path(&self.account_name);
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        if let Ok(text) = serde_json::to_string_pretty(&v) {
            let tmp = p.with_extension("tmp");
            if std::fs::write(&tmp, text).is_ok() && std::fs::rename(&tmp, &p).is_ok() {
                self.saved = v;
            }
        }
    }

    fn lots_str(&self) -> String {
        self.fmt_lots(self.lots)
    }

    fn fmt_lots(&self, lots: f64) -> String {
        let s = format!("{:.1$}", lots, lot_decimals(self.lot_step).max(2));
        let t = s.trim_end_matches('0');
        let dot = t.find('.').map_or(0, |i| t.len() - i - 1);
        if dot >= 2 { t.to_string() } else { format!("{:.2}", lots) }
    }

    // ------------------------------------------------------------- messages

    async fn apply(&mut self, m: Msg) {
        match m {
            Msg::Spec { name, digits, min, step, max } => {
                if name.eq_ignore_ascii_case(&self.symbol) || name.to_ascii_uppercase().starts_with(&self.symbol.to_ascii_uppercase()) {
                    let changed = name != self.symbol;
                    self.symbol = name.clone();
                    self.digits = digits;
                    self.lot_min = min.max(0.0001);
                    self.lot_step = step.max(0.0001);
                    self.lot_max = max.max(self.lot_min);
                    if std::mem::take(&mut self.reset_lots) {
                        self.lots = self.lot_min;
                    }
                    // on this symbol's grid and within its limits
                    self.lots = ((self.lots / self.lot_step).round() * self.lot_step).clamp(self.lot_min, self.lot_max);
                    if !self.watch.iter().any(|w| w.name == name) {
                        self.watch.insert(0, WatchItem { name, digits, bid: 0.0, ask: 0.0, up: None });
                        self.restart_stream();
                    }
                    if changed {
                        self.load_bars();
                    }
                }
            }
            Msg::Watch(list) => {
                for (name, digits) in list {
                    if !self.watch.iter().any(|w| w.name == name) {
                        self.watch.push(WatchItem { name, digits, bid: 0.0, ask: 0.0, up: None });
                    }
                }
                self.restart_stream();
            }
            Msg::Bars { sym, tf, bars, older } => {
                if sym != self.symbol || tf != self.tf {
                    return;
                }
                if older {
                    self.loading_older = false;
                    let first = self.bars.first().map_or(i64::MAX, |b| b.t);
                    let mut add: Vec<Bar> = bars.into_iter().filter(|b| b.t < first).collect();
                    if add.is_empty() {
                        self.no_more = true;
                    }
                    add.extend(self.bars.drain(..));
                    self.bars = add;
                } else if self.bars.is_empty() {
                    self.bars = bars;
                } else {
                    // in time order: also fills a gap behind bars the ticks already started
                    let newest = self.bars.last().map_or(0, |x| x.t);
                    for b in bars {
                        match self.bars.binary_search_by_key(&b.t, |x| x.t) {
                            Ok(i) => self.bars[i] = b,
                            Err(i) => {
                                self.bars.insert(i, b);
                                if b.t > newest && self.scroll > 0 {
                                    self.scroll += 1; // looking back in time: keep the view still
                                }
                            }
                        }
                    }
                }
            }
            Msg::Summary(mut v) => {
                self.summary_busy = false;
                // snapshot tests only: a made-up position to draw and drag (nothing is sent)
                if let Some(fake) = std::env::var("MT5_TUI_SNAPSHOT_POSITION").ok().filter(|_| std::env::var_os("MT5_TUI_SNAPSHOT").is_some()).and_then(|j| serde_json::from_str::<Value>(&j).ok()) {
                    if let Some(a) = v.get_mut("positions").and_then(Value::as_array_mut) {
                        a.push(fake);
                    }
                }
                // keep the highlight on the same ticket when rows come and go
                let key = |l: &[Value], i: Option<usize>| i.and_then(|i| l.get(i)).and_then(|x| x["ticket"].as_i64());
                let list = |s: &Option<Value>, k: &str| s.as_ref().and_then(|s| s.get(k)).and_then(Value::as_array).cloned().unwrap_or_default();
                let field = if self.tab == 0 { "positions" } else { "orders" };
                let before = if self.tab <= 1 { key(&list(&self.summary, field), self.bottom_state.selected()) } else { None };
                self.summary = Some(v);
                if let Some(t) = before {
                    let now = list(&self.summary, field);
                    self.bottom_state.select(now.iter().position(|x| x["ticket"].as_i64() == Some(t)).or(if now.is_empty() { None } else { Some(0) }));
                }
            }
            Msg::Eas(v) => self.eas = v,
            Msg::EaLog(l) => self.ea_log = l,
            Msg::History(h) => self.history = h,
            Msg::StreamOpened(gen, h) => {
                if gen == self.stream_gen {
                    self.stream = Some(h);
                } else {
                    h.abort(); // superseded while it was opening
                }
            }
            Msg::OlderFailed(e) => {
                self.loading_older = false;
                self.info(format!("older bars: {e}"), true);
            }
            Msg::SummaryFailed(e) => {
                self.summary_busy = false;
                // do not bury a trade result under poll errors
                if self.status.as_ref().is_none_or(|(_, err, at)| !*err || at.elapsed() > Duration::from_secs(30)) {
                    self.info(format!("summary: {e}"), true);
                }
            }
            Msg::StreamEnded(gen) => {
                if gen == self.stream_gen {
                    self.stream = None;
                    if !self.reconnecting {
                        self.info("connection lost, reconnecting…", true);
                    }
                    self.reconnecting = true;
                    // retried from the 1 s timer, so a session that is down does not spin
                }
            }
            Msg::Tick(v) => {
                if v.get("event").and_then(Value::as_str) != Some("tick") {
                    return;
                }
                self.last_tick = std::time::Instant::now();
                if self.reconnecting {
                    self.reconnecting = false;
                    self.info("reconnected", false);
                }
                let sym = v.get("symbol").and_then(Value::as_str).unwrap_or("");
                let bid = v.get("bid").and_then(Value::as_f64).unwrap_or(0.0);
                let ask = v.get("ask").and_then(Value::as_f64).unwrap_or(0.0);
                if let Some(w) = self.watch.iter_mut().find(|w| w.name == sym) {
                    if w.bid > 0.0 && bid != w.bid {
                        w.up = Some(bid > w.bid);
                    }
                    w.bid = bid;
                    w.ask = ask;
                }
                if let Some(ms) = v.get("time_ms").and_then(Value::as_i64).filter(|ms| *ms > 0) {
                    self.server_off = Some(ms / 1000 - crate::now());
                }
                if sym == self.symbol && bid > 0.0 {
                    let t = v.get("time_ms").and_then(Value::as_i64).unwrap_or(0) / 1000;
                    let secs = TF_SECS[self.tf];
                    if let Some(last) = self.bars.last_mut() {
                        let bucket = if secs > 0 { t - t.rem_euclid(secs) } else { last.t };
                        if bucket == last.t || secs == 0 {
                            last.h = last.h.max(bid);
                            last.l = last.l.min(bid);
                            last.c = bid;
                            last.v += 1.0;
                        } else if bucket > last.t {
                            self.bars.push(Bar { t: bucket, o: bid, h: bid, l: bid, c: bid, v: 1.0 });
                            if self.scroll > 0 {
                                self.scroll += 1;
                            }
                        }
                    }
                }
            }
            Msg::Done(text, ok) => {
                self.inflight = self.inflight.saturating_sub(1);
                self.info(text, !ok);
                self.refresh_summary();
            }
            Msg::Err(e) => self.info(e, true),
            Msg::Info(t) => self.info(t, false),
            Msg::AlertTelegramSaved(t) => {
                self.alert_busy = Some(format!("Open t.me/{} in Telegram and press Start — the bot then sends a test message", t.bot));
                self.alerts = alerts::load();
                self.alerts.telegram = Some(t);
                self.save_alerts();
            }
            Msg::AlertTelegram(t) => {
                self.alert_busy = None;
                self.alerts = alerts::load();
                // keep whatever was switched meanwhile; only fill in the chat
                if let Some(x) = self.alerts.telegram.as_mut().filter(|x| x.token == t.token) {
                    x.chat_id = t.chat_id;
                    self.save_alerts();
                    self.info("Telegram connected: the bot sent you a test message", false);
                }
            }
            Msg::AlertDiscord(d) => {
                self.alert_busy = None;
                self.alerts = alerts::load();
                self.alerts.discord = Some(d);
                self.save_alerts();
                self.info("Discord connected: a test message was posted", false);
            }
            Msg::AlertFailed(e) => {
                self.alert_busy = None;
                self.info(format!("✗ {e}"), true);
            }
            Msg::EaInputs(id, list) => {
                let val = |v: &Value| match v {
                    Value::Bool(b) => if *b { "on".into() } else { "off".into() },
                    Value::Number(n) => n.to_string(),
                    _ => String::new(),
                };
                let rows = list
                    .iter()
                    .map(|i| {
                        let v = val(&i["value"]);
                        // an enum carries its options in the kind: "enum:a|b|c"
                        let kind = match (i["type"].as_str().unwrap_or(""), i["options"].as_array()) {
                            ("enum", Some(o)) => format!("enum:{}", o.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("|")),
                            (k, _) => k.to_string(),
                        };
                        let v = if let Value::String(x) = &i["value"] { x.clone() } else { v };
                        (i["key"].as_str().unwrap_or("").into(), i["label"].as_str().unwrap_or("").into(), kind, i["min"].as_f64().unwrap_or(0.0), i["max"].as_f64().unwrap_or(0.0), v.clone(), v)
                    })
                    .collect();
                self.ea_form = Some(EaForm { id, rows, sel: 0, touched: false });
            }
            Msg::EaDone(t, ok) => {
                self.info(t, !ok);
                self.refresh_eas();
            }
            Msg::Accounts(list) => {
                let cur = list.iter().position(|(a, _)| a.name == self.account_name).unwrap_or(0);
                self.accts_state.select(Some(cur));
                self.accts = Some(list);
            }
        }
    }

    // ------------------------------------------------------------- keys

    fn mouse(&mut self, kind: MouseEventKind, x: u16, y: u16) {
        if matches!(kind, MouseEventKind::Moved) {
            self.hover(x, y);
        }
        if self.ticket.is_some() || self.confirm.is_some() || self.edit.is_some() || self.ask.is_some() || self.ea_form.is_some() || self.too_small.get() {
            return;
        }
        if self.sltp_mouse(kind, x, y) {
            return;
        }
        if kind == MouseEventKind::Down(crossterm::event::MouseButton::Left) && self.click(x, y) {
            return;
        }
        if self.accts.is_some() || self.settings.is_some() || self.draw_menu.is_some() {
            return;
        }
        if kind == MouseEventKind::Down(crossterm::event::MouseButton::Right) && self.pen.is_none() {
            if let Some(i) = self.drawing_near(x, y) {
                self.erase(i);
            }
            return;
        }
        if self.moving {
            use crossterm::event::MouseButton::Left;
            let (inside, per, rowp) = {
                let g = self.geom.borrow();
                (g.as_ref().is_some_and(|g| g.contains(x, y)), g.as_ref().map_or(1, |g| g.per.max(1)), g.as_ref().map(|g| (g.price_at(y), g.plot.x)))
            };
            match (kind, self.grab.is_some()) {
                (MouseEventKind::Moved | MouseEventKind::Drag(_), true) => {
                    if let (Some(gr), Some((py, _))) = (self.grab.as_mut(), rowp.filter(|_| inside)) {
                        if let Some((fx, fy)) = gr.from {
                            let p0 = self.geom.borrow().as_ref().map_or(py, |g| g.price_at(fy));
                            gr.dk = ((x as i64 - fx as i64) as f64 / per as f64).round() as i64;
                            gr.dp = py - p0;
                        }
                    }
                    self.grab_update();
                }
                (MouseEventKind::Moved, false) => self.pick_target = self.drawing_near(x, y),
                (MouseEventKind::Down(Left), false) => {
                    if let Some(i) = self.drawing_near(x, y) {
                        self.grab_start(i, Some((x, y)));
                    }
                }
                // a second click puts it down; so does letting go after dragging it
                (MouseEventKind::Down(Left), true) => self.grab_end(true),
                (MouseEventKind::Up(Left), true) => {
                    if self.grab.as_ref().is_some_and(|g| g.dk != 0 || g.dp != 0.0) {
                        self.grab_end(true);
                    }
                }
                (MouseEventKind::ScrollUp, _) => self.zoom = self.zoom.saturating_sub(1),
                (MouseEventKind::ScrollDown, _) => self.zoom = (self.zoom + 1).min(ZOOMS.len() - 1),
                _ => {}
            }
            return;
        }
        if self.erasing {
            match kind {
                MouseEventKind::Moved | MouseEventKind::Drag(_) => self.pick_target = self.drawing_near(x, y),
                MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                    if let Some(i) = self.drawing_near(x, y) {
                        self.pick_act(i);
                    }
                }
                MouseEventKind::ScrollUp => self.zoom = self.zoom.saturating_sub(1),
                MouseEventKind::ScrollDown => self.zoom = (self.zoom + 1).min(ZOOMS.len() - 1),
                _ => {}
            }
            return;
        }
        if self.pen.is_some() && !matches!(kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown | MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight) {
            let at = self.geom.borrow().as_ref().filter(|g| g.contains(x, y)).map(|g| (g.snap_x(x), y));
            if self.cross_on && matches!(kind, MouseEventKind::Moved | MouseEventKind::Drag(_)) {
                self.cross = at.map(|_| (x, y));
            }
            if let (Some(at), Some(p)) = (at, self.pen.as_mut()) {
                match kind {
                    MouseEventKind::Moved | MouseEventKind::Drag(_) => p.at = Some(at),
                    MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                        p.at = Some(at);
                        self.pen_place();
                    }
                    _ => {}
                }
            }
            return;
        }
        let (inside, pt, per, width) = {
            let g = self.geom.borrow();
            let inside = g.as_ref().is_some_and(|g| g.contains(x, y));
            (inside, g.as_ref().filter(|_| inside).and_then(|g| g.point_at(x, y)), g.as_ref().map_or(1, |g| g.per.max(1)), g.as_ref().map_or(0, |g| g.plot.width))
        };
        let max_scroll = self.bars.len().saturating_sub(10);
        // horizontal wheel / trackpad swipe pans by about 1/20 of the visible bars
        let step = ((width / per) as usize / 20).max(1);
        match kind {
            MouseEventKind::ScrollUp if inside => self.zoom = self.zoom.saturating_sub(1),
            MouseEventKind::ScrollDown if inside => self.zoom = (self.zoom + 1).min(ZOOMS.len() - 1),
            // same sense as TradingView: the swipe moves the chart, ScrollRight brings older bars
            MouseEventKind::ScrollRight if inside => self.scroll = (self.scroll + step).min(max_scroll),
            MouseEventKind::ScrollLeft if inside => self.scroll = self.scroll.saturating_sub(step),
            // without the crosshair, dragging the chart slides it (with it, dragging measures)
            MouseEventKind::Down(crossterm::event::MouseButton::Left) if !self.cross_on => {
                self.pan_from = inside.then_some((x, self.scroll));
            }
            MouseEventKind::Drag(crossterm::event::MouseButton::Left) if !self.cross_on => {
                if let Some((fx, s0)) = self.pan_from {
                    // dragging right brings older bars into view
                    let bars = (x as i64 - fx as i64) / per as i64;
                    self.scroll = (s0 as i64 + bars).clamp(0, max_scroll as i64) as usize;
                }
            }
            MouseEventKind::Up(crossterm::event::MouseButton::Left) if !self.cross_on => self.pan_from = None,
            _ if !self.cross_on => {}
            MouseEventKind::Moved | MouseEventKind::Drag(_) => self.cross = inside.then_some((x, y)),
            MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                self.cross = inside.then_some((x, y));
                if self.ruler_b.is_some() || !inside {
                    // a finished ruler, or a click outside the chart: clear
                    self.ruler_a = None;
                    self.ruler_b = None;
                } else if self.ruler_a.is_some() {
                    self.ruler_b = pt;
                } else {
                    self.ruler_a = pt;
                    self.drag_from = Some((x, y));
                }
            }
            MouseEventKind::Up(crossterm::event::MouseButton::Left) => {
                // end of a drag: fix the ruler where the button was released
                if let (Some(_), None, Some((fx, fy))) = (self.ruler_a, self.ruler_b, self.drag_from) {
                    if inside && (fx.abs_diff(x) >= 2 || fy.abs_diff(y) >= 1) {
                        self.ruler_b = pt;
                    }
                }
                self.drag_from = None;
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------- drawings

    /// Apply a change to this symbol's drawings on disk and take the result; false (and a
    /// message) if the file could not be read or written.
    fn change_drawings(&mut self, change: impl FnOnce(&mut Vec<draw::Drawing>)) -> bool {
        match draw::update(&self.drawings_for, change) {
            Ok(list) => {
                if list != self.drawings {
                    self.undo.push(std::mem::replace(&mut self.drawings, list));
                    if self.undo.len() > 100 {
                        self.undo.remove(0);
                    }
                }
                true
            }
            Err(e) => {
                self.info(format!("drawings: {e:#}"), true);
                false
            }
        }
    }

    /// Put back the drawings as they were before the last change (drawn, erased or cleared).
    fn undo_drawings(&mut self) {
        let Some(prev) = self.undo.pop() else {
            self.info("nothing to undo", true);
            return;
        };
        match draw::update(&self.drawings_for, |v| *v = prev) {
            Ok(list) => {
                self.drawings = list;
                self.pick_target = None;
                self.info(format!("undone ({} drawing{} on {})", self.drawings.len(), if self.drawings.len() == 1 { "" } else { "s" }, self.symbol), false);
            }
            Err(e) => self.info(format!("drawings: {e:#}"), true),
        }
    }

    /// Remove drawing `i` (the eraser, a right-click).
    fn erase(&mut self, i: usize) {
        let Some(d) = self.drawings.get(i).cloned() else { return };
        if self.change_drawings(|v| {
            if let Some(k) = v.iter().position(|x| *x == d) {
                v.remove(k);
            }
        }) {
            self.pick_target = None;
            self.info(format!("erased the {} · u undoes", d.tool.name().to_lowercase()), false);
        }
    }

    /// The drawing under a cell, or right next to it (a one-dot line is hard to hit exactly).
    fn drawing_near(&self, x: u16, y: u16) -> Option<usize> {
        let drawn = self.drawn.borrow();
        let exact = drawn.get(&(x, y)).copied();
        exact
            .or_else(|| {
                [(-1i32, 0i32), (1, 0), (0, -1), (0, 1), (-1, -1), (1, -1), (-1, 1), (1, 1)]
                    .iter()
                    .find_map(|(dx, dy)| drawn.get(&((x as i32 + dx).max(0) as u16, (y as i32 + dy).max(0) as u16)).copied())
            })
            .filter(|i| *i < self.drawings.len())
    }

    /// `t` moved `dk` bars along the loaded bars (counting on in bars past the newest one).
    fn shift_time(&self, t: i64, dk: i64) -> i64 {
        let bars = &self.bars;
        let n = bars.len() as i64;
        if dk == 0 || n == 0 {
            return t;
        }
        let step = self.geom.borrow().as_ref().map_or(60, |g| g.step.max(1));
        let k = bars.partition_point(|b| b.t <= t) as i64 - 1;
        if k < 0 {
            return t.saturating_add(dk.saturating_mul(step));
        }
        let j = if k == n - 1 { k + (t - bars[k as usize].t) / step } else { k } + dk;
        if j < 0 {
            bars[0].t + j * step
        } else if j < n {
            bars[j as usize].t
        } else {
            bars[n as usize - 1].t + (j - n + 1) * step
        }
    }

    /// Show the carried drawing at its new place (saved when it is put down).
    fn grab_update(&mut self) {
        let Some(g) = self.grab.clone() else { return };
        let mv = |(t, p): draw::Pt| (self.shift_time(t, g.dk), p + g.dp);
        let d = draw::Drawing { a: mv(g.orig.a), b: g.orig.b.map(mv), ..g.orig.clone() };
        if let Some(x) = self.drawings.get_mut(g.idx) {
            *x = d;
        }
    }

    /// Put the carried drawing down where it is (Esc: back where it was).
    fn grab_end(&mut self, keep: bool) {
        let Some(g) = self.grab.take() else { return };
        let moved = self.drawings.get(g.idx).cloned();
        self.drawings = g.list;
        let Some(moved) = moved.filter(|m| keep && *m != g.orig) else { return };
        let k = 10f64.powi(self.digits as i32);
        let round = |(t, p): draw::Pt| (t, (p * k).round() / k);
        let moved = draw::Drawing { a: round(moved.a), b: moved.b.map(round), ..moved };
        let orig = g.orig;
        if self.change_drawings(|v| {
            if let Some(i) = v.iter().position(|x| *x == orig) {
                v[i] = moved;
            }
        }) {
            self.info("moved · u undoes", false);
        }
    }

    /// Pick up drawing `i` (from the mouse at `from`, or with the keys).
    fn grab_start(&mut self, i: usize, from: Option<(u16, u16)>) {
        let Some(orig) = self.drawings.get(i).cloned() else { return };
        self.grab = Some(Grab { idx: i, orig, list: self.drawings.clone(), from, dk: 0, dp: 0.0 });
        self.pick_target = Some(i);
    }

    /// The eraser's click: remove drawing `i`, or with the alert tool arm / disarm its alert.
    fn pick_act(&mut self, i: usize) {
        if !self.alerting {
            self.erase(i);
            if self.drawings.is_empty() {
                self.erasing = false;
            }
            return;
        }
        let Some(d) = self.drawings.get(i).cloned() else { return };
        if !d.alertable() {
            self.info("alerts go on horizontal and trend lines", true);
            return;
        }
        let me = format!("{}@{}", self.creds.login, self.creds.server);
        let arm = d.alert.as_deref() != Some(me.as_str());
        let label = match d.tool {
            Tool::HLine => fmt_px(d.a.1, self.digits),
            _ => "the trend line".into(),
        };
        if self.change_drawings(|v| {
            if let Some(x) = v.iter_mut().find(|x| **x == d) {
                x.alert = arm.then(|| me.clone());
            }
        }) {
            let how = if alerts::load().any_channel_on() { "" } else { " (no alert channel is on: ⚙ Settings → Alerts)" };
            self.info(if arm { format!("🔔 alert armed: {} crossing {label} · notifies once{how}", self.symbol) } else { format!("alert on {label} disarmed") }, false);
        }
    }

    /// Leave the eraser / move tool (a carried drawing goes back).
    fn pick_off(&mut self) {
        self.grab_end(false);
        self.erasing = false;
        self.moving = false;
        self.pick_target = None;
    }

    /// The eraser with keys: ←/→ (or Tab) step through the drawings.
    fn pick_step(&mut self, dir: isize) {
        let n = self.drawings.len();
        if n == 0 {
            return;
        }
        self.pick_target = Some(match self.pick_target {
            Some(i) => (i as isize + dir).rem_euclid(n as isize) as usize,
            None if dir < 0 => n - 1,
            None => 0,
        });
    }

    /// Next row of the Draw menu from `i` going `dir`, over the gap between tools and actions.
    fn draw_menu_step(i: usize, dir: isize) -> usize {
        let j = (i as isize + dir).clamp(0, DRAW_ROWS as isize - 1) as usize;
        if j == ROW_GAP {
            (j as isize + dir).clamp(0, DRAW_ROWS as isize - 1) as usize
        } else {
            j
        }
    }

    /// Enter / click on row `i` of the Draw menu: pick a tool, or remove drawings.
    fn draw_pick(&mut self, i: usize) {
        self.draw_menu = None;
        if let Some(&tool) = Tool::ALL.get(i) {
            // start at the middle of the chart, on a candle
            let at = self.geom.borrow().as_ref().map(|g| (g.snap_x(g.plot.x + g.plot.width / 2), g.plot.y + g.plot.height / 2));
            self.pen = Some(Pen { tool, first: None, at });
            let how = if tool.sized() {
                "click the centre, then where its edge goes (the centre again: standard size)"
            } else if tool.points() == 2 {
                "click the first point, then the second"
            } else {
                "click where it goes"
            };
            self.info(format!("{}: {how} (or move with ←→↑↓, Enter to place) · Esc cancels", tool.name()), false);
        } else if i == ROW_MOVE {
            if self.drawings.is_empty() {
                self.info("no drawing on this symbol", true);
                return;
            }
            self.moving = true;
            self.pick_target = None;
        } else if i == ROW_ALERT {
            if !self.drawings.iter().any(|d| d.alertable()) {
                self.info("draw a horizontal or trend line first: alerts go on lines", true);
                return;
            }
            self.erasing = true;
            self.alerting = true;
            self.pick_target = None;
            self.info("alert: click a horizontal or trend line to arm / disarm it · Esc done", false);
        } else if i == ROW_ERASER {
            if self.drawings.is_empty() {
                self.info("no drawing on this symbol", true);
                return;
            }
            self.alerting = false;
            self.erasing = true;
            self.pick_target = None;
            self.info("eraser: click a drawing to remove it (or ←→ to pick one, Enter) · u undo · Esc done", false);
        } else if i == ROW_UNDO {
            self.undo_drawings();
        } else if i == ROW_CLEAR {
            let n = self.drawings.len();
            if n == 0 {
                self.info("no drawing on this symbol", true);
                return;
            }
            if !std::mem::take(&mut self.clear_armed) {
                self.clear_armed = true;
                self.draw_menu = Some(i);
                return;
            }
            if !self.change_drawings(|v| v.clear()) {
                return;
            }
            self.info(format!("removed {n} drawing{} from {}", if n == 1 { "" } else { "s" }, self.symbol), false);
        }
    }

    /// Move the pen's point with the arrow keys: a candle at a time sideways, a row up or down
    /// (five with Shift).
    fn pen_move(&mut self, code: KeyCode, fast: bool) {
        let at = {
            let g = self.geom.borrow();
            let Some(g) = g.as_ref() else { return };
            let (mut x, mut y) = self.pen.and_then(|p| p.at).filter(|&(x, y)| g.contains(x, y)).unwrap_or((g.plot.x + g.plot.width / 2, g.plot.y + g.plot.height / 2));
            let n = if fast { 5 } else { 1 };
            match code {
                KeyCode::Left => x = x.saturating_sub(g.per * n),
                KeyCode::Right => x = x.saturating_add(g.per * n),
                KeyCode::Up => y = y.saturating_sub(n),
                KeyCode::Down => y = y.saturating_add(n),
                _ => {}
            }
            (g.snap_x(x), y.clamp(g.plot.y, g.plot.y + g.plot.height - 1))
        };
        if let Some(p) = self.pen.as_mut() {
            p.at = Some(at);
        }
    }

    /// Fix the pen's point: the first of a line, or the drawing itself.
    fn pen_place(&mut self) {
        let Some(pen) = self.pen else { return };
        if pen.at.is_none() {
            // picked before the chart was drawn: show the dot first
            self.pen_move(KeyCode::Null, false);
            return;
        }
        let pt = {
            let g = self.geom.borrow();
            pen.at.and_then(|(x, y)| g.as_ref().filter(|g| g.contains(x, y)).and_then(|g| g.point_any(x, y)))
        };
        let Some((t, px)) = pt else { return };
        // on the symbol's price grid, as it is shown on the axis
        let k = 10f64.powi(self.digits as i32);
        let pt = (t, (px * k).round() / k);
        if pen.tool.points() == 2 && pen.first.is_none() {
            self.pen = Some(Pen { first: Some(pt), ..pen });
            self.info(format!("{}: now the second point · Esc cancels", pen.tool.name()), false);
            return;
        }
        let same = pen.first.is_some_and(|a| a == pt);
        if same && !pen.tool.sized() {
            self.info("the second point is the first one: move it somewhere else", true);
            return;
        }
        let d = match pen.first {
            // a circle or triangle sized on its own centre: the standard size
            Some(a) if same => draw::Drawing::new(pen.tool, a, None),
            Some(a) => draw::Drawing::new(pen.tool, a, Some(pt)),
            None => draw::Drawing::new(pen.tool, pt, None),
        };
        self.pen = None;
        if !self.change_drawings(|v| v.push(d)) {
            return;
        }
        self.info(format!("{} drawn · u undoes", pen.tool.name().to_lowercase()), false);
    }

    fn open_settings(&mut self, tab: usize) {
        self.alerts = alerts::load(); // `mt5 alert` may have changed it
        self.settings = Some(tab);
        self.settings_state.select(Some(self.settings_first()));
        if tab == 1 {
            self.refresh_eas();
        }
    }

    /// Rows of the open settings tab: `Some(item)` can be picked, `None` is a heading or a gap.
    /// Items count through the groups in order (overlays then oscillators; channels then events).
    fn settings_rows(&self) -> Vec<Option<usize>> {
        // a heading, its items, a gap and the next heading, …
        let grouped = |sizes: &[usize]| -> Vec<Option<usize>> {
            let mut v = vec![None];
            let mut at = 0;
            for (i, n) in sizes.iter().enumerate() {
                if i > 0 {
                    v.extend([None, None]);
                }
                v.extend((at..at + n).map(Some));
                at += n;
            }
            v
        };
        match self.settings {
            Some(0) => grouped(&[STYLE_NAMES.len(), OVERLAY_NAMES.len(), OSC_NAMES.len(), SHOW_NAMES.len()]),
            Some(1) => (0..self.eas.len()).map(Some).collect(),
            _ => grouped(&[alerts::CHANNELS.len(), alerts::EVENTS.len()]),
        }
    }

    fn settings_len(&self) -> usize {
        self.settings_rows().len()
    }

    /// Next pickable row from `i` going `dir` (±1), skipping headings; stays put at the ends.
    fn settings_step(&self, i: usize, dir: isize) -> usize {
        let rows = self.settings_rows();
        let mut j = i as isize;
        loop {
            j += dir;
            if j < 0 || j >= rows.len() as isize {
                return i;
            }
            if rows[j as usize].is_some() {
                return j as usize;
            }
        }
    }

    /// First pickable row (row 0 may be a heading).
    fn settings_first(&self) -> usize {
        self.settings_rows().iter().position(Option::is_some).unwrap_or(0)
    }

    /// Enter / Space / click on row `i` of the open settings tab.
    fn settings_pick(&mut self, row: usize) {
        let Some(Some(i)) = self.settings_rows().get(row).copied() else { return };
        match self.settings {
            Some(0) => {
                let (a, b, c) = (STYLE_NAMES.len(), STYLE_NAMES.len() + OVERLAY_NAMES.len(), STYLE_NAMES.len() + OVERLAY_NAMES.len() + OSC_NAMES.len());
                if let Some((st, _)) = STYLE_NAMES.get(i) {
                    self.style = *st;
                } else if let Some((o, _)) = OVERLAY_NAMES.get(i - a) {
                    self.overlay = *o;
                } else if let Some((o, _)) = OSC_NAMES.get(i - b) {
                    self.osc = *o;
                } else if let Some(v) = self.show.get_mut(i - c) {
                    *v = !*v;
                }
                self.save_view();
            }
            Some(1) => self.toggle_ea(i),
            _ => self.toggle_alert(i),
        }
    }

    /// Start or stop the EA in row `i`. Starting one that sends real orders asks first.
    fn toggle_ea(&mut self, i: usize) {
        let Some(e) = self.eas.get(i) else { return };
        let id = e["id"].as_str().unwrap_or("").to_string();
        if e["running"].as_bool() == Some(true) {
            self.ea_cmd(args(&["ea", "stop", &id]), format!("stop EA {id}"));
            return;
        }
        let dry = e.pointer("/settings/dry_run").and_then(Value::as_bool) == Some(true);
        if !dry && !self.is_demo() {
            if !self.live {
                self.info("REAL account: trading is off. Restart with `mt5 --live` to allow it", true);
                return;
            }
            self.confirm = Some((format!("START EA {id}: it sends REAL orders"), args(&["ea", "resume", &id])));
        } else {
            self.ea_cmd(args(&["ea", "resume", &id]), format!("start EA {id}"));
        }
    }

    /// Settings → EAs → Enter on row `i`: load its settings into the form.
    fn open_ea_form(&mut self, i: usize) {
        let Some(id) = self.eas.get(i).and_then(|e| e["id"].as_str()).map(String::from) else { return };
        let c = self.creds.clone();
        spawn(&self.tx, async move {
            match daemon::run_json(&c, args(&["ea", "inputs", &id]), false).await {
                Ok((v, 0)) => Msg::EaInputs(id, v.first().and_then(|x| x["inputs"].as_array().cloned()).unwrap_or_default()),
                Ok((v, _)) => Msg::Err(v.first().and_then(|x| x["error"].as_str()).unwrap_or("ea inputs failed").to_string()),
                Err(e) => Msg::Err(format!("ea inputs: {e}")),
            }
        });
    }

    /// Enter in the EA form: send what changed (`ea set`); real orders need a yes first.
    fn submit_ea_form(&mut self) {
        let Some(f) = self.ea_form.take() else { return };
        let changed: Vec<String> = f.rows.iter().filter(|r| r.5 != r.6).map(|r| format!("{}={}", r.0, r.5)).collect();
        if changed.is_empty() {
            self.info("nothing changed", false);
            return;
        }
        let mut argv = args(&["ea", "set", &f.id]);
        argv.extend(changed.iter().cloned());
        let desc = format!("{}: {}", f.id, changed.join(" "));
        // switching dry run off on a real account starts real trading
        if changed.iter().any(|c| c == "dry_run=off") && !self.is_demo() {
            if !self.live {
                self.info("REAL account: trading is off. Restart with `mt5 --live` to allow it", true);
                return;
            }
            self.confirm = Some((format!("{} now sends REAL orders", f.id), argv));
            return;
        }
        self.ea_cmd(argv, desc);
    }

    fn ea_cmd(&mut self, argv: Vec<String>, desc: String) {
        self.info(format!("{desc} …"), false);
        let (c, live) = (self.creds.clone(), self.live);
        spawn(&self.tx, async move {
            match daemon::run_json(&c, argv, live).await {
                Ok((v, 0)) if v.first().is_some_and(|x| x.get("error").is_none()) => Msg::EaDone(format!("{desc}: done"), true),
                Ok((v, _)) => Msg::EaDone(format!("✗ {desc}: {}", v.first().and_then(|x| x["error"].as_str()).unwrap_or("failed")), false),
                Err(e) => Msg::EaDone(format!("✗ {desc}: {e}"), false),
            }
        });
    }

    /// Row `i` of the alert settings: a channel, then the events.
    fn toggle_alert(&mut self, i: usize) {
        let c = &mut self.alerts;
        if let Some(ch) = alerts::CHANNELS.get(i) {
            let (set, on) = c.channel(ch);
            if !set && *ch != "mac" {
                self.ask = Some((if *ch == "telegram" { Ask::TelegramToken } else { Ask::DiscordWebhook }, String::new()));
                return;
            }
            c.set_channel(ch, !on);
        } else if let Some((k, ..)) = alerts::EVENTS.get(i - alerts::CHANNELS.len()) {
            let on = c.event_on(k);
            c.set_event(k, !on);
        }
        self.save_alerts();
    }

    fn save_alerts(&mut self) {
        if let Err(e) = alerts::save(&self.alerts) {
            self.info(format!("alerts: {e:#}"), true);
        }
    }

    /// `e` on a row of the Alerts tab: change a channel's token / webhook, or the disconnect wait.
    fn edit_alert_row(&mut self) {
        let row = self.settings_state.selected().unwrap_or(0);
        let Some(Some(i)) = self.settings_rows().get(row).copied() else { return };
        let ask = match alerts::CHANNELS.get(i).copied() {
            Some("telegram") => Ask::TelegramToken,
            Some("discord") => Ask::DiscordWebhook,
            Some(_) => return,
            None if alerts::EVENTS.get(i - alerts::CHANNELS.len()).is_some_and(|e| e.0 == "disconnect") => Ask::DisconnectWait,
            None => return,
        };
        let text = if ask == Ask::DisconnectWait { format!("{}s", self.alerts.disconnect_after_s) } else { String::new() };
        self.ask = Some((ask, text));
    }

    /// Enter in the text box.
    fn submit_ask(&mut self) {
        let Some((ask, text)) = self.ask.take() else { return };
        let text = text.trim().to_string();
        if text.is_empty() {
            return;
        }
        match ask {
            Ask::DisconnectWait => match alerts::parse_secs(&text) {
                Ok(v) => {
                    self.alerts.disconnect_after_s = v.max(10);
                    self.save_alerts();
                }
                Err(e) => self.info(format!("{e:#}"), true),
            },
            Ask::TelegramToken => {
                self.alert_busy = Some("checking the token…".into());
                let tx = self.tx.clone();
                spawn(&self.tx, async move {
                    let token = text;
                    let bot = match alerts::telegram_bot(&token).await {
                        Ok(b) => b,
                        Err(e) => return Msg::AlertFailed(format!("Telegram: {e:#}")),
                    };
                    let t = alerts::Telegram { token, chat_id: String::new(), on: true, bot };
                    let _ = tx.send(Msg::AlertTelegramSaved(t.clone()));
                    match alerts::telegram_wait_chat(t, 600).await {
                        Ok(t) => Msg::AlertTelegram(t),
                        Err(e) => Msg::AlertFailed(format!("Telegram: {e:#}")),
                    }
                });
            }
            Ask::DiscordWebhook => {
                self.alert_busy = Some("posting a test message…".into());
                spawn(&self.tx, async move {
                    match alerts::discord_connect(&text).await {
                        Ok(d) => Msg::AlertDiscord(d),
                        Err(e) => Msg::AlertFailed(format!("Discord: {e:#}")),
                    }
                });
            }
        }
    }

    /// A hand over anything clickable, a crosshair over the chart while measuring (OSC 22: Ghostty,
    /// kitty, WezTerm, foot, xterm; other terminals ignore it).
    fn hover(&mut self, x: u16, y: u16) {
        let over = self.hits.borrow().iter().rev().find(|(r, _)| r.contains(ratatui::layout::Position { x, y })).map(|(r, h)| (*r, *h));
        let blocked = self.ask.is_some() || self.confirm.is_some() || self.ticket.is_some() || self.edit.is_some();
        // the highlight works in every terminal (iTerm2 and Terminal.app ignore pointer shapes)
        self.hovered = match over {
            Some((r, h)) if !blocked => {
                let row = |offset: usize, ok: bool| ok.then_some((Rect { x: r.x, y, width: r.width, height: 1 }, true)).filter(|_| offset < usize::MAX / 4);
                let i = |offset: usize| offset.saturating_add((y - r.y) as usize);
                match h {
                    Hit::Watch { offset } => row(offset, i(offset) < self.watch.len()),
                    Hit::Bottom { offset } => {
                        let len = match self.tab {
                            0 => self.positions().len(),
                            1 => self.orders().len(),
                            2 => self.history.len(),
                            _ => self.eas.len(),
                        };
                        row(offset, i(offset) < len)
                    }
                    Hit::Accounts { offset } => row(offset, i(offset) <= self.accts.as_ref().map_or(0, |l| l.len())),
                    Hit::Settings { offset } => row(offset, self.settings_rows().get(i(offset)).is_some_and(Option::is_some)),
                    Hit::DrawMenu { offset } => row(offset, i(offset) < DRAW_ROWS && i(offset) != ROW_GAP),
                    _ => Some((r, false)),
                }
            }
            _ => None,
        };
        let over_hit = over.map(|(_, h)| h).filter(|_| self.hovered.is_some());
        let shape = match over_hit {
            // popup background (the "cover" rows) is not a button
            Some(Hit::Settings { offset } | Hit::Accounts { offset } | Hit::DrawMenu { offset }) if offset >= usize::MAX / 4 => "default",
            Some(_) if self.ask.is_none() && self.confirm.is_none() && self.ticket.is_none() && self.edit.is_none() => "pointer",
            _ if self.cross_on && self.geom.borrow().as_ref().is_some_and(|g| g.contains(x, y)) => "crosshair",
            _ => "default",
        };
        set_pointer(&mut self.pointer, shape);
    }

    fn set_tab(&mut self, tab: usize) {
        self.tab = tab;
        self.bottom_state.select(Some(0));
        match self.tab {
            2 => self.refresh_history(),
            3 => {
                self.refresh_eas();
                self.refresh_ea_log();
            }
            _ => {}
        }
    }

    /// A left click on a tab, timeframe, list row or the account name: true if it hit one.
    fn click(&mut self, x: u16, y: u16) -> bool {
        self.hovered = None; // what was under the mouse may be gone after the click
        let hit = self.hits.borrow().iter().rev().find(|(r, _)| r.contains(ratatui::layout::Position { x, y })).map(|(r, h)| (*r, *h));
        if let Some(tab) = self.settings {
            match hit {
                Some((r, Hit::Settings { offset })) => {
                    let i = offset + (y - r.y) as usize;
                    if self.settings_rows().get(i).is_some_and(Option::is_some) {
                        self.settings_state.select(Some(i));
                        self.settings_pick(i);
                    }
                }
                Some((_, Hit::SettingsTab(t))) if t != tab => self.open_settings(t),
                Some(_) => {}
                None => self.settings = None,
            }
            return true;
        }
        if self.draw_menu.is_some() {
            match hit {
                Some((r, Hit::DrawMenu { offset })) if offset < usize::MAX / 4 => {
                    let i = offset + (y - r.y) as usize;
                    if i < DRAW_ROWS && i != ROW_GAP {
                        self.draw_pick(i);
                    }
                }
                Some((_, Hit::DrawMenu { .. })) => {}
                // a click elsewhere (the button included) closes it
                _ => self.draw_menu = None,
            }
            return true;
        }
        if self.accts.is_some() {
            match hit {
                Some((r, Hit::Accounts { offset })) => {
                    let i = offset + (y - r.y) as usize;
                    if i <= self.accts.as_ref().map_or(0, |l| l.len()) {
                        self.accts_state.select(Some(i));
                        self.key(KeyCode::Enter, KeyModifiers::NONE);
                    }
                }
                // a click outside the list closes it
                _ => self.accts = None,
            }
            return true;
        }
        let Some((r, hit)) = hit else { return false };
        if !matches!(hit, Hit::Draw) {
            // a click on the rest of the screen (watchlist, tabs, timeframes…) leaves drawing mode,
            // so it acts on what was clicked instead of placing a point
            self.pen = None;
            self.pick_off();
        }
        let row = |offset: usize| offset + (y - r.y) as usize;
        match hit {
            Hit::Tf(i) => {
                if i != self.tf {
                    self.tf = i;
                    self.load_bars();
                }
            }
            Hit::Account => self.key(KeyCode::Char('a'), KeyModifiers::NONE),
            Hit::Tab(i) => {
                if i != self.tab {
                    self.set_tab(i);
                }
                self.focus = Focus::Bottom;
            }
            Hit::Watch { offset } => {
                let i = row(offset);
                if i < self.watch.len() {
                    self.focus = Focus::Watch;
                    self.watch_state.select(Some(i));
                    self.key(KeyCode::Enter, KeyModifiers::NONE);
                }
            }
            Hit::Bottom { offset } => {
                let i = row(offset);
                let len = match self.tab {
                    0 => self.positions().len(),
                    1 => self.orders().len(),
                    2 => self.history.len(),
                    _ => self.eas.len(),
                };
                if i < len {
                    // a second click on the selected position opens its SL/TP editor
                    let again = self.focus == Focus::Bottom && self.bottom_state.selected() == Some(i);
                    self.focus = Focus::Bottom;
                    self.bottom_state.select(Some(i));
                    match self.tab {
                        0 if again => self.open_edit(),
                        3 => self.refresh_ea_log(),
                        _ => {}
                    }
                }
            }
            Hit::Gear => self.open_settings(0),
            Hit::Draw => {
                if let Some(p) = self.pen.take() {
                    self.info(format!("{} cancelled", p.tool.name().to_lowercase()), false);
                } else if self.erasing || self.moving {
                    self.pick_off();
                } else {
                    self.clear_armed = false;
                    self.draw_menu = Some(0);
                }
            }
            Hit::Accounts { .. } | Hit::Settings { .. } | Hit::SettingsTab(_) | Hit::DrawMenu { .. } => {}
        }
        true
    }

    /// Drag a position's SL / TP line (or its entry line, for a new one) on the chart. Letting go
    /// opens the SL/TP dialog filled in with the new price: nothing is sent before Enter there.
    fn sltp_mouse(&mut self, kind: MouseEventKind, x: u16, y: u16) -> bool {
        use crossterm::event::MouseButton::Left;
        let price = |s: &Self| -> Option<f64> {
            let g = s.geom.borrow();
            let g = g.as_ref()?;
            let k = 10f64.powi(s.digits as i32);
            (g.contains(x, y) || (x >= g.plot.x && x < g.plot.x + g.plot.width + 12)).then(|| (g.price_at(y.clamp(g.plot.y, g.plot.y + g.plot.height - 1)) * k).round() / k)
        };
        match kind {
            MouseEventKind::Down(Left) if self.pen.is_none() && !self.erasing && !self.moving && self.accts.is_none() && self.settings.is_none() && self.draw_menu.is_none() => {
                let hit = self.grips.borrow().iter().find(|g| g.0 == y).copied();
                let inside = self.geom.borrow().as_ref().is_some_and(|g| x >= g.plot.x && x < g.plot.x + g.plot.width + 12);
                match (hit, inside, price(self)) {
                    (Some((_, ticket, grip)), true, Some(p)) => {
                        self.sltp_drag = Some(SlTpDrag { ticket, grip, price: p });
                        true
                    }
                    _ => false,
                }
            }
            MouseEventKind::Drag(Left) if self.sltp_drag.is_some() => {
                if let (Some(p), Some(d)) = (price(self), self.sltp_drag.as_mut()) {
                    d.price = p;
                }
                true
            }
            MouseEventKind::Up(Left) if self.sltp_drag.is_some() => {
                let d = self.sltp_drag.take().unwrap();
                let Some(pos) = self.positions().iter().find(|p| p["ticket"].as_i64() == Some(d.ticket)).cloned() else { return true };
                let open = pos["price_open"].as_f64().unwrap_or(0.0);
                let was = match d.grip {
                    Grip::Sl => pos["sl"].as_f64().unwrap_or(0.0),
                    Grip::Tp => pos["tp"].as_f64().unwrap_or(0.0),
                    Grip::Entry => open,
                };
                if (d.price - was).abs() < 10f64.powi(-(self.digits as i32)) / 2.0 {
                    return true; // a click, not a drag
                }
                let buy = pos["side"].as_str() == Some("BUY");
                let field = match d.grip {
                    Grip::Sl => 0,
                    Grip::Tp => 1,
                    // above the entry is profit for a buy, loss for a sell
                    Grip::Entry => usize::from((d.price > open) == buy),
                };
                // the dialog for that position, the dragged price typed in
                if let Some(i) = self.positions().iter().position(|p| p["ticket"].as_i64() == Some(d.ticket)) {
                    self.tab = 0;
                    self.bottom_state.select(Some(i));
                    self.open_edit();
                    if let Some(e) = self.edit.as_mut() {
                        let v = fmt_px(d.price, e.digits);
                        if field == 0 { e.sl = v } else { e.tp = v }
                        e.field = field;
                        e.touched[field] = true;
                    }
                }
                true
            }
            _ => false,
        }
    }

    fn open_edit(&mut self) {
        if self.tab != 0 {
            // another tab's row is selected: show the positions and take the first one
            self.tab = 0;
            self.bottom_state.select(Some(0));
        }
        let sel = self.bottom_state.selected().unwrap_or(0);
        let Some(p) = self.positions().get(sel).cloned() else {
            self.info("no open position", true);
            return;
        };
        if !self.is_demo() && !self.live {
            self.info("REAL account: trading is off. Restart with `mt5 --live` to allow it", true);
            return;
        }
        let d = p["digits"].as_u64().unwrap_or(self.digits as u64) as u32;
        let f = |v: &Value| v.as_f64().filter(|x| *x > 0.0).map(|x| fmt_px(x, d)).unwrap_or_default();
        self.edit = Some(Edit {
            ticket: p["ticket"].as_i64().unwrap_or(0),
            symbol: p["symbol"].as_str().unwrap_or("").into(),
            digits: d,
            side: p["side"].as_str().unwrap_or("").into(),
            open: p["price_open"].as_f64().unwrap_or(0.0),
            field: 0,
            sl: f(&p["sl"]),
            tp: f(&p["tp"]),
            touched: [false; 2],
        });
    }

    fn edit_key(&mut self, code: KeyCode) {
        let Some(mut e) = self.edit.take() else { return };
        let digits = e.digits;
        match code {
            KeyCode::Esc => {
                self.info("cancelled", false);
                return;
            }
            KeyCode::Tab | KeyCode::Up | KeyCode::Down | KeyCode::BackTab => e.field ^= 1,
            KeyCode::Backspace => {
                e.touched[e.field] = true;
                if e.field == 0 { e.sl.pop() } else { e.tp.pop() };
            }
            KeyCode::Delete => {
                e.touched[e.field] = true;
                if e.field == 0 { e.sl.clear() } else { e.tp.clear() };
            }
            KeyCode::Char('p') => {
                // the point locked with the crosshair: a price of the chart's symbol
                if e.symbol != self.symbol {
                    self.info(format!("the chart shows {}, not {}: p is off", self.symbol, e.symbol), true);
                } else if let Some((_, px)) = self.ruler_b.or(self.ruler_a) {
                    let v = fmt_px(px, digits);
                    e.touched[e.field] = true;
                    if e.field == 0 { e.sl = v } else { e.tp = v };
                }
            }
            KeyCode::Char(c) if c.is_ascii_digit() || c == '.' => {
                let first = !std::mem::replace(&mut e.touched[e.field], true);
                let f = if e.field == 0 { &mut e.sl } else { &mut e.tp };
                if first {
                    f.clear();
                }
                if f.len() < 14 && !(c == '.' && f.contains('.')) {
                    f.push(c);
                }
            }
            KeyCode::Enter => {
                let parse = |t: &str| if t.is_empty() { Some(0.0) } else { t.parse::<f64>().ok() };
                match (parse(&e.sl), parse(&e.tp)) {
                    (Some(sl), Some(tp)) => {
                        // only what was edited: the other level stays as the server has it (an EA
                        // may have trailed the SL since this box opened)
                        if !e.touched[0] && !e.touched[1] {
                            self.info("nothing changed", false);
                            return;
                        }
                        let mut argv = args(&["modify", &e.ticket.to_string()]);
                        let mut desc = format!("MODIFY #{}", e.ticket);
                        if e.touched[0] {
                            argv.extend(args(&["--sl", &sl.to_string()]));
                            desc.push_str(&format!(" SL {}", if sl > 0.0 { e.sl.as_str() } else { "none" }));
                        }
                        if e.touched[1] {
                            argv.extend(args(&["--tp", &tp.to_string()]));
                            desc.push_str(&format!(" TP {}", if tp > 0.0 { e.tp.as_str() } else { "none" }));
                        }
                        self.exec_trade(argv, desc);
                        return;
                    }
                    _ => self.info("not a price", true),
                }
            }
            _ => {}
        }
        self.edit = Some(e);
    }

    fn clear_ruler(&mut self) -> bool {
        let had = self.ruler_a.is_some();
        self.ruler_a = None;
        self.ruler_b = None;
        self.drag_from = None;
        had
    }

    fn key(&mut self, code: KeyCode, mods: KeyModifiers) {
        self.hovered = None; // the screen may shift under a still mouse
        if self.edit.is_some() {
            self.edit_key(code);
            return;
        }
        if self.too_small.get() && code != KeyCode::Char('q') {
            // dialogs are not drawn at this size: do not let keys act on what cannot be seen
            self.ticket = None;
            self.confirm = None;
            self.edit = None;
            return;
        }
        if code == KeyCode::Esc && self.ticket.is_none() && self.confirm.is_none() && self.accts.is_none() && self.draw_menu.is_none() && self.pen.is_none() && !self.erasing && !self.moving && self.clear_ruler() {
            return;
        }
        if let Some((side, mut text)) = self.ticket.take() {
            let step = |t: &str, d: f64, me: &Self| {
                let v = t.parse::<f64>().unwrap_or(me.lots);
                let n = ((v + d * me.lot_step) / me.lot_step).round().max(1.0) * me.lot_step;
                me.fmt_lots(n.clamp(me.lot_min, me.lot_max))
            };
            match code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.info("cancelled", false);
                    return;
                }
                KeyCode::Enter | KeyCode::Char('y') | KeyCode::Char('Y') => {
                    match text.parse::<f64>() {
                        Ok(v) if v > self.lot_max + 1e-9 => {
                            self.info(format!("{} lots is above this symbol's maximum {}", text, self.fmt_lots(self.lot_max)), true);
                            self.ticket = Some((side, text));
                        }
                        Ok(v) if v >= self.lot_min - 1e-9 && ((v / self.lot_step).round() * self.lot_step - v).abs() > 1e-9 => {
                            // never send a different size than the one on screen
                            self.info(format!("lots move in steps of {}", self.fmt_lots(self.lot_step)), true);
                            self.ticket = Some((side, step(&text, 0.0, self)));
                        }
                        Ok(v) if v >= self.lot_min - 1e-9 => {
                            let v = (v / self.lot_step).round() * self.lot_step;
                            self.lots = v;
                            let l = self.lots_str();
                            let sym = self.symbol.clone();
                            self.exec_trade(args(&[&side.to_lowercase(), &sym, &l]), format!("{side} {l} {sym}"));
                        }
                        _ => {
                            self.info(format!("lots must be at least {}", self.fmt_lots(self.lot_min)), true);
                            self.ticket = Some((side, text));
                        }
                    }
                    return;
                }
                KeyCode::Up | KeyCode::Char(']') | KeyCode::Char('+') => text = step(&text, 1.0, self),
                KeyCode::Down | KeyCode::Char('[') | KeyCode::Char('-') => text = step(&text, -1.0, self),
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char(c) if c.is_ascii_digit() || (c == '.' && !text.contains('.')) => {
                    if text.len() < 8 {
                        text.push(c);
                    }
                }
                _ => {}
            }
            self.ticket = Some((side, text));
            return;
        }
        if let Some(f) = self.ea_form.as_mut() {
            let n = f.rows.len();
            match code {
                KeyCode::Esc => {
                    self.ea_form = None;
                    self.info("not changed", false);
                }
                KeyCode::Enter => self.submit_ea_form(),
                KeyCode::Up | KeyCode::BackTab => {
                    f.sel = (f.sel + n - 1) % n.max(1);
                    f.touched = false;
                }
                KeyCode::Down | KeyCode::Tab => {
                    f.sel = (f.sel + 1) % n.max(1);
                    f.touched = false;
                }
                _ => {
                    let Some(row) = f.rows.get_mut(f.sel) else { return };
                    if row.2 == "bool" {
                        if matches!(code, KeyCode::Char(' ') | KeyCode::Left | KeyCode::Right) {
                            row.5 = if row.5 == "on" { "off".into() } else { "on".into() };
                        }
                    } else if let Some(opts) = row.2.strip_prefix("enum:") {
                        let opts: Vec<&str> = opts.split('|').collect();
                        let i = opts.iter().position(|o| *o == row.5).unwrap_or(0);
                        let n = opts.len().max(1);
                        match code {
                            KeyCode::Char(' ') | KeyCode::Right => row.5 = opts[(i + 1) % n].to_string(),
                            KeyCode::Left => row.5 = opts[(i + n - 1) % n].to_string(),
                            _ => {}
                        }
                    } else {
                        match code {
                            KeyCode::Backspace => {
                                row.5.pop();
                                f.touched = true;
                            }
                            KeyCode::Char(c) if c.is_ascii_digit() || c == '.' || c == '-' => {
                                if !f.touched {
                                    row.5.clear();
                                    f.touched = true;
                                }
                                row.5.push(c);
                            }
                            _ => {}
                        }
                    }
                }
            }
            return;
        }
        if let Some((_, text)) = self.ask.as_mut() {
            match code {
                KeyCode::Esc => self.ask = None,
                KeyCode::Enter => self.submit_ask(),
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char('u') if mods.contains(KeyModifiers::CONTROL) => text.clear(),
                KeyCode::Char(c) if !mods.contains(KeyModifiers::CONTROL) => text.push(c),
                _ => {}
            }
            return;
        }
        if let Some((desc, argv)) = self.confirm.take() {
            match code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter if argv.first().is_some_and(|a| a == "ea") => self.ea_cmd(argv, desc),
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => self.exec_trade(argv, desc),
                _ => self.info("cancelled", false),
            }
            return;
        }
        if mods.contains(KeyModifiers::CONTROL) && code == KeyCode::Char('c') {
            self.quit = true;
            return;
        }
        if let Some(tab) = self.settings {
            let n = self.settings_len();
            let i = self.settings_state.selected().unwrap_or(0);
            match code {
                KeyCode::Up => self.settings_state.select(Some(self.settings_step(i, -1))),
                KeyCode::Down => self.settings_state.select(Some(self.settings_step(i, 1))),
                KeyCode::Left | KeyCode::BackTab => self.open_settings((tab + SETTINGS_TABS.len() - 1) % SETTINGS_TABS.len()),
                KeyCode::Right | KeyCode::Tab => self.open_settings((tab + 1) % SETTINGS_TABS.len()),
                KeyCode::Enter if tab == 1 && i < n => {
                    if let Some(Some(k)) = self.settings_rows().get(i).copied() {
                        self.open_ea_form(k);
                    }
                }
                KeyCode::Enter | KeyCode::Char(' ') if i < n => self.settings_pick(i),
                KeyCode::Char('t') if tab == 2 => {
                    self.info("sending a test alert…", false);
                    let c = alerts::load();
                    spawn(&self.tx, async move {
                        let r = alerts::test(&c).await;
                        if r.is_empty() {
                            return Msg::Err("no alert channel is on".into());
                        }
                        let bad: Vec<String> = r.iter().filter_map(|(_, x)| x.as_ref().err().map(|e| format!("{e:#}"))).collect();
                        if bad.is_empty() {
                            Msg::Info(format!("test alert sent: {}", r.iter().map(|x| x.0).collect::<Vec<_>>().join(", ")))
                        } else {
                            Msg::Err(bad.join("; "))
                        }
                    });
                }
                KeyCode::Char('e') if tab == 2 => self.edit_alert_row(),
                KeyCode::Esc | KeyCode::Char(',') | KeyCode::Char('n') | KeyCode::Char('q') => self.settings = None,
                _ => {}
            }
            return;
        }
        if let Some(list) = &self.accts {
            let n = list.len() + 1; // last row: add account
            let i = self.accts_state.selected().unwrap_or(0);
            match code {
                KeyCode::Up => self.accts_state.select(Some(i.saturating_sub(1))),
                KeyCode::Down => self.accts_state.select(Some((i + 1).min(n - 1))),
                KeyCode::Char('n') => {
                    self.exit = Exit::Add;
                    self.quit = true;
                }
                KeyCode::Enter => {
                    if i == list.len() {
                        self.exit = Exit::Add;
                        self.quit = true;
                    } else if list[i].0.name != self.account_name {
                        self.exit = Exit::Switch(list[i].0.name.clone());
                        self.quit = true;
                    } else {
                        self.accts = None;
                    }
                }
                KeyCode::Esc | KeyCode::Char('a') | KeyCode::Char('q') => self.accts = None,
                _ => {}
            }
            return;
        }
        if let Some(i) = self.draw_menu {
            match code {
                KeyCode::Up | KeyCode::Down => {
                    self.clear_armed = false;
                    self.draw_menu = Some(Self::draw_menu_step(i, if code == KeyCode::Up { -1 } else { 1 }));
                }
                KeyCode::Enter | KeyCode::Char(' ') => self.draw_pick(i),
                KeyCode::Char(c @ '1'..='9') if (c as usize - '1' as usize) < Tool::ALL.len() => self.draw_pick(c as usize - '1' as usize),
                KeyCode::Char('e') => self.draw_pick(ROW_ERASER),
                KeyCode::Char('a') => self.draw_pick(ROW_ALERT),
                KeyCode::Char('m') => self.draw_pick(ROW_MOVE),
                KeyCode::Char('u') | KeyCode::Backspace => self.draw_pick(ROW_UNDO),
                KeyCode::Esc | KeyCode::Char('d') | KeyCode::Char('q') => self.draw_menu = None,
                _ => {}
            }
            return;
        }
        if let Some(pen) = self.pen {
            match code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.pen = None;
                    self.info(format!("{} cancelled", pen.tool.name().to_lowercase()), false);
                }
                KeyCode::Enter | KeyCode::Char(' ') => self.pen_place(),
                KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down => self.pen_move(code, mods.contains(KeyModifiers::SHIFT)),
                KeyCode::Char('u') if pen.first.is_none() => self.undo_drawings(),
                KeyCode::Char('d') => {
                    self.pen = None;
                    self.clear_armed = false;
                    self.draw_menu = Some(Tool::ALL.iter().position(|t| *t == pen.tool).unwrap_or(0));
                }
                _ => {}
            }
            return;
        }
        if self.moving {
            let fast = if mods.contains(KeyModifiers::SHIFT) { 5 } else { 1 };
            let rowp = self.geom.borrow().as_ref().map_or(0.0, |g| (g.hi - g.lo) / g.plot.height.max(1) as f64);
            if let Some(g) = self.grab.as_mut() {
                match code {
                    KeyCode::Esc => {
                        self.grab_end(false);
                        self.info("move cancelled", false);
                    }
                    KeyCode::Enter | KeyCode::Char(' ') => self.grab_end(true),
                    KeyCode::Left => g.dk -= fast,
                    KeyCode::Right => g.dk += fast,
                    KeyCode::Up => g.dp += rowp * fast as f64,
                    KeyCode::Down => g.dp -= rowp * fast as f64,
                    _ => {}
                }
                if self.grab.as_ref().is_some_and(|g| g.from.is_none() || matches!(code, KeyCode::Left | KeyCode::Right | KeyCode::Up | KeyCode::Down)) {
                    if let Some(g) = self.grab.as_mut() {
                        g.from = None; // keys took over from the mouse
                    }
                    self.grab_update();
                }
                return;
            }
            match code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.pick_off();
                    self.info("move off", false);
                }
                KeyCode::Right | KeyCode::Down | KeyCode::Tab => self.pick_step(1),
                KeyCode::Left | KeyCode::Up | KeyCode::BackTab => self.pick_step(-1),
                KeyCode::Enter | KeyCode::Char(' ') => match self.pick_target {
                    Some(i) => self.grab_start(i, None),
                    None => self.pick_step(1),
                },
                KeyCode::Char('u') => self.undo_drawings(),
                KeyCode::Char('d') => {
                    self.pick_off();
                    self.clear_armed = false;
                    self.draw_menu = Some(ROW_MOVE);
                }
                _ => {}
            }
            return;
        }
        if self.erasing {
            match code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.erasing = false;
                    self.info(if self.alerting { "alert tool off" } else { "eraser off" }, false);
                }
                KeyCode::Right | KeyCode::Down | KeyCode::Tab => self.pick_step(1),
                KeyCode::Left | KeyCode::Up | KeyCode::BackTab => self.pick_step(-1),
                KeyCode::Enter | KeyCode::Delete | KeyCode::Backspace | KeyCode::Char(' ') => {
                    if let Some(i) = self.pick_target {
                        self.pick_act(i);
                    } else {
                        self.pick_step(1);
                    }
                }
                KeyCode::Char('u') => self.undo_drawings(),
                KeyCode::Char('d') => {
                    self.erasing = false;
                    self.clear_armed = false;
                    self.draw_menu = Some(if self.alerting { ROW_ALERT } else { ROW_ERASER });
                }
                _ => {}
            }
            return;
        }
        match code {
            KeyCode::Char('q') => self.quit = true, // not Esc: one Esc too many after a dialog must not quit
            KeyCode::Tab => {
                self.focus = match self.focus {
                    Focus::Chart => Focus::Watch,
                    Focus::Watch => Focus::Bottom,
                    Focus::Bottom => Focus::Chart,
                }
            }
            KeyCode::Char(c @ '1'..='9') => {
                let i = c as usize - '1' as usize;
                if i != self.tf {
                    self.tf = i;
                    self.load_bars();
                }
            }
            KeyCode::Char('+') | KeyCode::Char('=') => self.zoom = self.zoom.saturating_sub(1),
            KeyCode::Char('-') => self.zoom = (self.zoom + 1).min(ZOOMS.len() - 1),
            // Shift+← more bars (zoom out), Shift+→ fewer, bigger bars
            KeyCode::Left if mods.contains(KeyModifiers::SHIFT) => self.zoom = (self.zoom + 1).min(ZOOMS.len() - 1),
            KeyCode::Right if mods.contains(KeyModifiers::SHIFT) => self.zoom = self.zoom.saturating_sub(1),
            KeyCode::Char('i') => {
                self.overlay = match self.overlay {
                    Overlay::None => Overlay::Sma,
                    Overlay::Sma => Overlay::Ema,
                    Overlay::Ema => Overlay::Bands,
                    Overlay::Bands => Overlay::None,
                }
            }
            KeyCode::Char('o') => {
                self.osc = match self.osc {
                    Osc::None => Osc::Rsi,
                    Osc::Rsi => Osc::Macd,
                    Osc::Macd => Osc::Atr,
                    Osc::Atr => Osc::None,
                }
            }
            KeyCode::Char('h') => self.set_tab((self.tab + 1) % 4),
            KeyCode::Char(',') => self.open_settings(0),
            KeyCode::Char('n') => self.open_settings(2),
            KeyCode::Char('d') => {
                self.clear_armed = false;
                self.draw_menu = Some(0);
            }
            KeyCode::Char('u') => self.undo_drawings(),
            KeyCode::Char('a') => {
                spawn(&self.tx, async move {
                    let mut list = vec![];
                    for a in accounts::list() {
                        let on = daemon::running(&Creds { server: a.server.clone(), login: a.login, password: None }).await;
                        list.push((a, on));
                    }
                    Msg::Accounts(list)
                });
            }
            KeyCode::Char('r') => {
                self.refresh_summary();
                self.refresh_history();
                self.load_bars();
            }
            KeyCode::Char('[') => self.lots = (((self.lots - self.lot_step) / self.lot_step).round() * self.lot_step).clamp(self.lot_min, self.lot_max),
            KeyCode::Char(']') => self.lots = (((self.lots + self.lot_step) / self.lot_step).round() * self.lot_step).clamp(self.lot_min, self.lot_max),
            KeyCode::Char('b') | KeyCode::Char('s') => {
                if !self.is_demo() && !self.live {
                    self.info("REAL account: trading is off. Restart with `mt5 --live` to allow it", true);
                } else {
                    self.ticket = Some((if code == KeyCode::Char('b') { "BUY" } else { "SELL" }, self.lots_str()));
                }
            }
            KeyCode::Char('c') => {
                let rows = match self.tab {
                    0 => self.positions().len(),
                    1 => self.orders().len(),
                    _ => 0,
                };
                // the row must be on screen as selected (focus on the list), or be the only one
                let sel = if self.focus == Focus::Bottom { self.bottom_state.selected() } else if rows == 1 { Some(0) } else { None };
                let Some(sel) = sel else {
                    if rows > 1 {
                        self.info("several rows: Tab to the list, pick one with ↑↓, then c", true);
                    }
                    return;
                };
                match self.tab {
                    0 => {
                        if let Some(p) = self.positions().get(sel) {
                            let t = p.get("ticket").and_then(Value::as_i64).unwrap_or(0);
                            self.trade(args(&["close", &t.to_string()]), format!("CLOSE #{t}"), false);
                        }
                    }
                    1 => {
                        if let Some(o) = self.orders().get(sel) {
                            let t = o.get("ticket").and_then(Value::as_i64).unwrap_or(0);
                            self.trade(args(&["cancel", &t.to_string()]), format!("CANCEL order #{t}"), false);
                        }
                    }
                    _ => {}
                }
            }
            KeyCode::Char('C') => self.trade(args(&["close", "--all"]), "CLOSE ALL positions".into(), true),
            KeyCode::Char('P') => self.trade(args(&["close", "--profit"]), "CLOSE all winning positions".into(), true),
            KeyCode::Char('L') => self.trade(args(&["close", "--loss"]), "CLOSE all losing positions".into(), true),
            KeyCode::Left if self.focus == Focus::Chart => {
                self.scroll = (self.scroll + 5 * ZOOMS[self.zoom].1).min(self.bars.len().saturating_sub(10));
            }
            KeyCode::Right if self.focus == Focus::Chart => self.scroll = self.scroll.saturating_sub(5 * ZOOMS[self.zoom].1),
            KeyCode::Up if self.focus == Focus::Chart => self.vscale = (self.vscale * 1.25).min(10.0),
            KeyCode::Down if self.focus == Focus::Chart => self.vscale = (self.vscale / 1.25).max(0.2),
            KeyCode::Char('e') => self.open_edit(),
            KeyCode::Enter if self.focus == Focus::Bottom && self.tab == 0 => self.open_edit(),
            KeyCode::Char('x') => {
                self.cross_on = !self.cross_on;
                self.cross = None;
                self.clear_ruler();
                self.info(if self.cross_on { "crosshair on: hover the chart; click to lock a point, click again (or drag) to measure" } else { "crosshair off" }, false);
            }
            KeyCode::Home => {
                self.zoom = ZOOM_DEFAULT;
                self.vscale = 1.0;
                self.scroll = 0;
            }
            KeyCode::PageUp => self.scroll = (self.scroll + 50).min(self.bars.len().saturating_sub(10)),
            KeyCode::PageDown => self.scroll = self.scroll.saturating_sub(50),
            KeyCode::End => {
                self.scroll = 0;
                self.vscale = 1.0;
            }
            KeyCode::Up | KeyCode::Down => {
                let down = code == KeyCode::Down;
                let (state, len) = match self.focus {
                    Focus::Watch => (&mut self.watch_state, self.watch.len()),
                    _ => {
                        let len = match self.tab {
                            0 => self.positions().len(),
                            1 => self.orders().len(),
                            2 => self.history.len(),
                            _ => self.eas.len(),
                        };
                        (&mut self.bottom_state, len)
                    }
                };
                if len > 0 {
                    let i = state.selected().unwrap_or(0);
                    state.select(Some(if down { (i + 1).min(len - 1) } else { i.saturating_sub(1) }));
                }
            }
            KeyCode::Enter if self.focus == Focus::Watch => {
                if let Some(w) = self.watch_state.selected().and_then(|i| self.watch.get(i)) {
                    let n = w.name.clone();
                    if n != self.symbol {
                        self.switch_symbol(n);
                    }
                }
            }
            _ => {}
        }
    }
}

pub async fn run(creds: Creds, account_name: String, live: bool, symbol: Option<String>, tf: Option<String>, watch: Vec<String>) -> Result<Exit> {
    let saved = load_view(&account_name);
    let symbol = symbol.or_else(|| saved.symbol.clone());
    let tf = tf.or_else(|| saved.tf.clone()).unwrap_or_else(|| "H1".into());
    let tf = tf.as_str();
    let watch = if watch.is_empty() { saved.watch.clone() } else { watch };
    daemon::ensure(&creds).await?; // log in (or fail) before taking over the screen
    let tf = TFS.iter().position(|t| t.eq_ignore_ascii_case(tf)).unwrap_or(4);
    let (tx, mut rx) = unbounded_channel::<Msg>();
    // gold by default; brokers name it differently (XAUUSDm on Exness, GOLD# on XM)
    let first = match symbol {
        Some(s) => s,
        None => {
            let mut pick = "EURUSD".to_string();
            for cand in ["XAUUSD", "GOLD", "EURUSD"] {
                if let Ok((v, _)) = daemon::run_json(&creds, args(&["symbol", cand]), false).await {
                    if let Some(n) = v.first().and_then(|v| v.pointer("/symbol/name")).and_then(Value::as_str) {
                        pick = n.to_string();
                        break;
                    }
                }
            }
            pick
        }
    };
    let mut app = App {
        creds,
        live,
        account_name,
        tx,
        symbol: first.clone(),
        digits: 2,
        lot_min: 0.01,
        lot_step: 0.01,
        lots: 0.01,
        tf,
        bars: vec![],
        loading_older: false,
        no_more: false,
        scroll: 0,
        zoom: ZOOM_DEFAULT,
        vscale: 1.0,
        view: std::cell::Cell::new(0),
        cross_on: false,
        cross: None,
        ruler_a: None,
        ruler_b: None,
        drag_from: None,
        draw_menu: None,
        pen: None,
        drawings: vec![],
        drawings_for: String::new(),
        drawings_seen: None,
        clear_armed: false,
        erasing: false,
        alerting: false,
        moving: false,
        show: [false, true, true, false],
        style: ChartKind::Candles,
        server_off: None,
        grab: None,
        pick_target: None,
        undo: vec![],
        drawn: Default::default(),
        grips: Default::default(),
        sltp_drag: None,
        draw_btn: Default::default(),
        pan_from: None,
        geom: Default::default(),
        overlay: Overlay::Sma,
        osc: Osc::None,
        watch: vec![],
        watch_state: TableState::default().with_selected(Some(0)),
        stream: None,
        stream_gen: 0,
        last_tick: std::time::Instant::now(),
        reconnecting: false,
        summary: None,
        eas: vec![],
        history: vec![],
        tab: 0,
        hits: Default::default(),
        pointer: "default",
        hovered: None,
        ea_log: String::new(),
        lot_max: f64::INFINITY,
        reset_lots: false,
        inflight: 0,
        summary_busy: false,
        too_small: std::cell::Cell::new(false),
        bottom_state: TableState::default().with_selected(Some(0)),
        focus: Focus::Chart,
        status: None,
        confirm: None,
        ticket: None,
        edit: None,
        accts: None,
        accts_state: TableState::default().with_selected(Some(0)),
        alerts: alerts::load(),
        settings: None,
        settings_state: TableState::default().with_selected(Some(0)),
        ask: None,
        ea_form: None,
        alert_busy: None,
        saved: View::default(),
        exit: Exit::Quit,
        quit: false,
    };
    app.zoom = saved.zoom.unwrap_or(ZOOM_DEFAULT).min(ZOOMS.len() - 1);
    app.vscale = saved.vscale.filter(|v| (0.2..=10.0).contains(v)).unwrap_or(1.0);
    if let Some(o) = saved.overlay.and_then(|i| OVERLAYS.get(i)) {
        app.overlay = *o;
    }
    if let Some(o) = saved.osc.and_then(|i| OSCS.get(i)) {
        app.osc = *o;
    }
    if let Some(l) = saved.lots.filter(|l| *l > 0.0) {
        app.lots = l;
    }
    app.tab = saved.tab.unwrap_or(0).min(3);
    app.cross_on = saved.crosshair.unwrap_or(false);
    app.show = [saved.show_ask.unwrap_or(false), saved.show_trades.unwrap_or(true), saved.show_countdown.unwrap_or(true), saved.show_volume.unwrap_or(false)];
    app.style = saved.chart_style.and_then(|i| STYLE_NAMES.get(i)).map_or(ChartKind::Candles, |(s, _)| *s);
    app.saved = saved;
    app.load_symbol(&first);
    app.load_bars();
    app.refresh_summary();
    app.refresh_eas();
    app.refresh_history();
    let mut names: Vec<String> = watch;
    if names.is_empty() {
        names = DEFAULT_WATCH.iter().map(|s| s.to_string()).collect();
    }
    app.resolve_watch(names);

    if let Ok(spec) = std::env::var("MT5_TUI_SNAPSHOT") {
        return snapshot(app, rx, &spec).await.map(|_| Exit::Quit);
    }
    let mut term = ratatui::init();
    let _ = crossterm::execute!(std::io::stdout(), crossterm::event::EnableMouseCapture, crossterm::event::EnableBracketedPaste);
    SCREEN.store(true, std::sync::atomic::Ordering::SeqCst); // logs on stderr would smear the screen
    let mut events = EventStream::new();
    let mut every_sec = tokio::time::interval(Duration::from_secs(1));
    // after a stall (sleep, a slow call) skip missed seconds instead of running them in a burst
    every_sec.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut n: u64 = 0;
    // Draw only when something changed: keys at once, everything else (ticks of every watched
    // symbol, mouse moves, replies) at most every FRAME. An idle screen does not redraw at all.
    const FRAME: Duration = Duration::from_millis(50);
    let (mut dirty, mut urgent) = (true, true);
    let mut last_draw = tokio::time::Instant::now();
    let res: Result<()> = async {
        while !app.quit {
            if dirty && (urgent || last_draw.elapsed() >= FRAME) {
                term.draw(|f| ui(f, &mut app))?;
                (dirty, urgent) = (false, false);
                last_draw = tokio::time::Instant::now();
            }
            let next_frame = async {
                if dirty {
                    tokio::time::sleep_until(last_draw + FRAME).await
                } else {
                    std::future::pending().await
                }
            };
            tokio::select! {
                ev = events.next() => {
                    dirty = true;
                    match ev {
                        Some(Ok(TermEvent::Key(k))) if k.kind == KeyEventKind::Press => {
                            urgent = true;
                            app.key(k.code, k.modifiers);
                        }
                        Some(Ok(TermEvent::Mouse(m))) => {
                            urgent = !matches!(m.kind, MouseEventKind::Moved | MouseEventKind::Drag(_));
                            app.mouse(m.kind, m.column, m.row);
                        }
                        Some(Ok(TermEvent::Resize(..))) => urgent = true,
                        Some(Ok(TermEvent::Paste(p))) => {
                            urgent = true;
                            if let Some((_, text)) = app.ask.as_mut() {
                                text.push_str(p.trim());
                            }
                        }
                        Some(Ok(_)) => {}
                        Some(Err(e)) => return Err(e.into()),
                        None => break,
                    }
                }
                Some(m) = rx.recv() => {
                    dirty = true;
                    app.apply(m).await;
                }
                _ = next_frame => {}
                _ = every_sec.tick() => {
                    n += 1;
                    app.refresh_summary();
                    if n % 5 == 0 {
                        app.refresh_eas();
                        if app.tab == 3 { app.refresh_ea_log(); }
                    }
                    if n % 30 == 0 { app.refresh_last_bars(); }
                    if n % 60 == 0 && app.tab == 2 { app.refresh_history(); }
                    if n % 10 == 0 { app.save_view(); }
                    // stream gone (retry every 3 s), or silent for 10 min (a session that died
                    // without saying so; a closed market is quiet too, so not sooner)
                    let quiet = app.last_tick.elapsed() > Duration::from_secs(600);
                    if (app.stream.is_none() && n % 3 == 0) || quiet {
                        app.reconnect();
                    }
                    dirty = true; // status messages expire, clocks move
                }
            }
            // reached the oldest loaded bar: fetch more history
            if app.scroll + app.view.get() + 300 >= app.bars.len() && !app.bars.is_empty() {
                app.load_older();
            }
        }
        Ok(())
    }
    .await;
    app.save_view();
    set_pointer(&mut app.pointer, "default");
    leave_screen(events);
    if let Some(h) = app.stream.take() {
        h.abort();
    }
    res.map(|_| app.exit)
}

/// Ask the terminal for a mouse pointer shape (only when it changes).
fn set_pointer(cur: &mut &'static str, shape: &'static str) {
    if *cur != shape && SCREEN.load(std::sync::atomic::Ordering::Relaxed) {
        *cur = shape;
        use std::io::Write;
        let mut o = std::io::stdout();
        let _ = write!(o, "\x1b]22;{shape}\x1b\\");
        let _ = o.flush();
    }
}

/// While the trading screen is up, warnings are not written to stderr (unless MT5_LOG is set).
pub static SCREEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Back to the shell, clean: stop mouse reports, swallow the ones already sent (with the mouse
/// moving while `q` is pressed they would land on the prompt as `35;80;12M…`), leave the
/// alternate screen, and clear what is left of the visible screen.
fn leave_screen(events: EventStream) {
    use crossterm::{cursor::MoveTo, execute, terminal::{Clear, ClearType}};
    let _ = execute!(std::io::stdout(), crossterm::event::DisableMouseCapture, crossterm::event::DisableBracketedPaste);
    drop(events);
    let until = Instant::now() + Duration::from_millis(150);
    while Instant::now() < until {
        match crossterm::event::poll(Duration::from_millis(30)) {
            Ok(true) => {
                let _ = crossterm::event::read();
            }
            Ok(false) if Instant::now() + Duration::from_millis(60) > until => break,
            Ok(false) => {}
            Err(_) => break,
        }
    }
    ratatui::restore();
    let _ = execute!(std::io::stdout(), Clear(ClearType::All), MoveTo(0, 0));
    SCREEN.store(false, std::sync::atomic::Ordering::SeqCst);
}

/// Debug/test aid: `MT5_TUI_SNAPSHOT="160x45:5:o~"` waits 5 s for data, presses the keys
/// (`<` `>` arrows, `~` Tab, `(` Esc, `` ` `` Backspace, `#` Enter, `|` wait 1.5 s for replies), renders off-screen and prints the screen as plain text.
/// `MT5_TUI_MASK=1`: show the screen as a demo account (for README screenshots): no real
/// account name, server, login or balance.
fn mask(app: &mut App) {
    if std::env::var_os("MT5_TUI_MASK").is_none() {
        return;
    }
    app.account_name = "demo".into();
    if let Some(s) = app.summary.as_mut() {
        let fl = s["floating_profit"].as_f64().unwrap_or(0.0);
        s["account"]["is_demo"] = Value::Bool(true);
        s["account"]["server"] = Value::String("Exness-MT5Trial8".into());
        s["account"]["balance"] = serde_json::json!(10000.0);
        s["equity"] = serde_json::json!(10000.0 + fl);
    }
    if let Some(list) = app.accts.as_mut() {
        let fake = [("demo", "Exness-MT5Trial8", 51234567u64, true), ("xm-demo", "XMGlobal-MT5 2", 30112233, false), ("swing", "ICMarketsSC-Demo", 88990011, true)];
        *list = fake
            .iter()
            .map(|(n, srv, l, on)| (accounts::Entry { name: n.to_string(), server: srv.to_string(), login: *l, current: *n == "demo" }, *on))
            .collect();
    }
    app.history.clear();
}

/// The buffer as HTML spans (`MT5_TUI_SNAPSHOT_HTML=1`), for rendering screenshots.
fn buffer_html(buf: &ratatui::buffer::Buffer, w: u16, h: u16) -> String {
    let css = |c: Color, fg: bool| -> Option<String> {
        Some(match c {
            Color::Reset => return None,
            Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
            Color::Black => "#1b1b1b".into(),
            Color::Red => "#ef5350".into(),
            Color::Green => "#26a69a".into(),
            Color::Yellow => "#d7ba1d".into(),
            Color::Blue => "#2b50d6".into(),
            Color::Magenta => "#c94fd1".into(),
            Color::Cyan => "#22b8c8".into(),
            Color::Gray => "#c8c8c8".into(),
            Color::DarkGray => "#6b6b6b".into(),
            Color::White => if fg { "#ffffff".into() } else { "#f2f2f2".into() },
            _ => "#cccccc".into(),
        })
    };
    let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let mut out = String::new();
    for y in 0..h {
        let mut run = String::new();
        let mut cur: Option<(Color, Color, bool)> = None;
        let flush = |out: &mut String, run: &mut String, st: Option<(Color, Color, bool)>| {
            if run.is_empty() {
                return;
            }
            let (fg, bg, bold) = st.unwrap();
            let mut style = String::new();
            if let Some(c) = css(fg, true) {
                style += &format!("color:{c};");
            }
            if let Some(c) = css(bg, false) {
                style += &format!("background:{c};");
            }
            if bold {
                style += "font-weight:700;";
            }
            *out += &format!("<span style=\"{style}\">{}</span>", esc(run));
            run.clear();
        };
        for x in 0..w {
            let c = &buf[(x, y)];
            // block and wick glyphs as CSS boxes: fonts leave gaps between rows
            let block = match c.symbol() {
                "█" => Some("full"),
                "▀" => Some("top"),
                "▄" => Some("bot"),
                "▌" => Some("left"),
                "▘" => Some("tl"),
                "▖" => Some("bl"),
                "│" => Some("v"),
                "╵" => Some("vt"),
                "╷" => Some("vb"),
                "▏" => Some("vl"),
                _ => None,
            };
            if let Some(k) = block {
                flush(&mut out, &mut run, cur);
                cur = None;
                let mut style = String::new();
                if let Some(col) = css(c.fg, true) {
                    style += &format!("color:{col};");
                }
                if let Some(col) = css(c.bg, false) {
                    style += &format!("background-color:{col};");
                }
                out += &format!("<i class=\"k k-{k}\" style=\"{style}\"></i>");
                continue;
            }
            let st = (c.fg, c.bg, c.modifier.contains(Modifier::BOLD));
            if cur != Some(st) {
                flush(&mut out, &mut run, cur);
                cur = Some(st);
            }
            run += c.symbol();
        }
        flush(&mut out, &mut run, cur);
        out.push('\n');
    }
    out
}

async fn snapshot(mut app: App, mut rx: tokio::sync::mpsc::UnboundedReceiver<Msg>, spec: &str) -> Result<i32> {
    let parts: Vec<&str> = spec.splitn(3, ':').collect();
    let (w, h) = parts.first().and_then(|s| s.split_once('x')).and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?))).unwrap_or((160u16, 45u16));
    let secs: f64 = parts.get(1).and_then(|s| s.parse().ok()).unwrap_or(5.0);
    let pump = |secs: f64| tokio::time::Instant::now() + Duration::from_secs_f64(secs);
    let until = pump(secs);
    loop {
        tokio::select! {
            Some(m) = rx.recv() => app.apply(m).await,
            _ = tokio::time::sleep_until(until) => break,
        }
    }
    if std::env::var_os("MT5_TUI_MASK").is_some() {
        app.cross_on = false;
        app.tab = 0;
    }
    mask(&mut app);
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h))?;
    let keys: Vec<char> = parts.get(2).copied().unwrap_or("").chars().collect();
    let mut i = 0;
    while i < keys.len() {
        let k = keys[i];
        i += 1;
        term.draw(|f| ui(f, &mut app))?; // the mouse and crosshair need the last frame's geometry
        // `|`: let replies arrive (a list the next click lands on, a reloaded chart)
        if k == '|' {
            let until = pump(1.5);
            loop {
                tokio::select! {
                    Some(m) = rx.recv() => app.apply(m).await,
                    _ = tokio::time::sleep_until(until) => break,
                }
            }
            continue;
        }
        // mouse: `%x,y;` move, `@x,y;` click, `!x,y;` right-click, `&x,y;` / `*x,y;` horizontal wheel left / right,
        // `$x,y,x2[,y2];` drag from (x,y) to (x2,y2)
        if matches!(k, '%' | '@' | '&' | '*' | '$' | '!') {
            let end = keys[i..].iter().position(|c| *c == ';').map_or(keys.len(), |p| i + p);
            let txt: String = keys[i..end].iter().collect();
            i = end + 1;
            let n: Vec<u16> = txt.split(',').filter_map(|v| v.parse().ok()).collect();
            if let [x, y, ..] = n[..] {
                use crossterm::event::MouseButton::Left;
                match k {
                    '%' => app.mouse(MouseEventKind::Moved, x, y),
                    '&' => app.mouse(MouseEventKind::ScrollLeft, x, y),
                    '*' => app.mouse(MouseEventKind::ScrollRight, x, y),
                    '!' => app.mouse(MouseEventKind::Down(crossterm::event::MouseButton::Right), x, y),
                    '$' => {
                        let (x2, y2) = (n.get(2).copied().unwrap_or(x), n.get(3).copied().unwrap_or(y));
                        app.mouse(MouseEventKind::Down(Left), x, y);
                        app.mouse(MouseEventKind::Drag(Left), x2, y2);
                        app.mouse(MouseEventKind::Up(Left), x2, y2);
                    }
                    _ => {
                        app.mouse(MouseEventKind::Down(Left), x, y);
                        app.mouse(MouseEventKind::Up(Left), x, y);
                    }
                }
            }
            continue;
        }
        let code = match k {
            '<' => KeyCode::Left,
            '>' => KeyCode::Right,
            '~' => KeyCode::Tab,
            '^' => KeyCode::Up,
            '_' => KeyCode::Down,
            '(' => KeyCode::Esc,
            '`' => KeyCode::Backspace,
            '#' => KeyCode::Enter,
            '{' => KeyCode::Left, // with Shift
            '}' => KeyCode::Right,
            c => KeyCode::Char(c),
        };
        app.key(code, if matches!(k, '{' | '}') { KeyModifiers::SHIFT } else { KeyModifiers::NONE });
    }
    let until = pump(2.0);
    loop {
        tokio::select! {
            Some(m) = rx.recv() => app.apply(m).await,
            _ = tokio::time::sleep_until(until) => break,
        }
    }
    mask(&mut app);
    term.draw(|f| ui(f, &mut app))?;
    let buf = term.backend().buffer().clone();
    if std::env::var_os("MT5_TUI_SNAPSHOT_HTML").is_some() {
        print!("{}", buffer_html(&buf, w, h));
        return Ok(0);
    }
    for y in 0..h {
        let line: String = (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect();
        println!("{}", line.trim_end());
    }
    if let Some(h) = app.stream.take() {
        h.abort();
    }
    Ok(0)
}

// ------------------------------------------------------------------ drawing

fn ui(f: &mut Frame, app: &mut App) {
    app.hits.borrow_mut().clear();
    // rebuilt by the chart; they stay empty while it is loading or the window is too small, so
    // nothing is placed or removed by what was on screen before
    app.drawn.borrow_mut().clear();
    app.grips.borrow_mut().clear();
    *app.geom.borrow_mut() = None;
    let seen = draw::changed();
    if (app.drawings_for != app.symbol || app.drawings_seen != seen) && app.grab.is_none() {
        if app.drawings_for != app.symbol {
            app.pen = None;
            app.erasing = false;
            app.moving = false;
            app.undo.clear();
        }
        app.pick_target = None;
        app.drawings = draw::load(&app.symbol);
        app.drawings_for = app.symbol.clone();
        app.drawings_seen = seen;
    }
    let a = f.area();
    let osc_need = if app.osc == Osc::None { 0 } else { 9 };
    if a.width < 90 || a.height < 24 + osc_need {
        let msg = format!("Terminal too small ({}x{}). Need at least 90x{} — enlarge the window. q to quit", a.width, a.height, 24 + osc_need);
        f.render_widget(Paragraph::new(msg).style(Style::default().fg(Color::Yellow)), a);
        app.too_small.set(true);
        return;
    }
    app.too_small.set(false);
    let osc_h = if app.osc == Osc::None { 0 } else { 9 };
    let [header, body, bottom, footer] = Layout::vertical([Constraint::Length(1), Constraint::Min(8), Constraint::Length(9), Constraint::Length(1)]).areas(f.area());
    let [left, right] = Layout::horizontal([Constraint::Length(30), Constraint::Min(20)]).areas(body);
    let [chart, osc] = Layout::vertical([Constraint::Min(6), Constraint::Length(osc_h)]).areas(right);

    draw_header(f, header, app);
    draw_watch(f, left, app);
    let (plot_w, per, vis) = draw_chart(f, chart, app);
    if app.osc != Osc::None {
        draw_osc(f, osc, app, plot_w, per, vis);
    }
    draw_bottom(f, bottom, app);
    draw_footer(f, footer, app);
    if app.accts.is_some() {
        draw_accounts(f, app);
    }
    if app.settings.is_some() {
        draw_settings(f, app);
    }
    if app.draw_menu.is_some() {
        draw_draw_menu(f, app);
    }
    if app.ask.is_some() {
        draw_ask(f, app);
    }
    if app.ea_form.is_some() {
        draw_ea_form(f, app);
    }
    if let Some((r, is_row)) = app.hovered {
        let r = r.intersection(f.area());
        let buf = f.buffer_mut();
        for yy in r.top()..r.bottom() {
            for xx in r.left()..r.right() {
                let c = &mut buf[(xx, yy)];
                if is_row {
                    c.set_bg(Color::Rgb(52, 58, 70));
                } else {
                    c.modifier.insert(Modifier::UNDERLINED | Modifier::BOLD);
                    if c.bg == Color::Reset {
                        c.set_bg(Color::Rgb(52, 58, 70));
                    }
                }
            }
        }
    }
    if let Some(e) = &app.edit {
        let area = f.area();
        let w = 62u16.min(area.width.saturating_sub(4));
        let r = Rect { x: area.x + (area.width.saturating_sub(w)) / 2, y: area.y + area.height / 2 - 5, width: w, height: 10 };
        let buy = e.side == "BUY";
        let now = app.positions().iter().find(|p| p["ticket"].as_i64() == Some(e.ticket)).and_then(|p| p["price_current"].as_f64()).unwrap_or(0.0);
        let pos = app.positions().into_iter().find(|p| p["ticket"].as_i64() == Some(e.ticket));
        let field = |label: &str, i: usize, v: &str, hint: &str| {
            let on = e.field == i;
            // what closing at this level would make or lose
            let est = v.parse::<f64>().ok().and_then(|px| pos.as_ref().and_then(|p| app.pnl_at(p, px)));
            let est = match est {
                Some(x) => Span::styled(format!("  ≈ {:<10}", app.money(x)), Style::default().fg(if x >= 0.0 { UP } else { DOWN }).add_modifier(Modifier::BOLD)),
                None => Span::raw(format!("  {:<12}", "")),
            };
            Line::from(vec![
                Span::styled(format!("{}{label:<4}", if on { "▶ " } else { "  " }), Style::default().add_modifier(if on { Modifier::BOLD } else { Modifier::empty() })),
                Span::styled(format!(" {:<12}", if v.is_empty() { "none" } else { v }), Style::default().bg(if on { Color::Rgb(40, 44, 52) } else { Color::Reset }).fg(if v.is_empty() { DIM } else { Color::Reset })),
                Span::styled(if on { "▏" } else { " " }, Style::default().fg(Color::Cyan)),
                est,
                Span::styled(hint.to_string(), Style::default().fg(DIM)),
            ])
        };
        // which side of the price each level belongs on
        let (sl_hint, tp_hint) = if buy { ("below price", "above price") } else { ("above price", "below price") };
        let mut keys = vec![
            Span::styled(" Enter ", Style::default().bg(UP).fg(Color::Black)),
            Span::raw(" save  "),
            Span::styled(" Tab ", Style::default().bg(DIM)),
            Span::raw(" SL/TP  "),
            Span::styled(" Del ", Style::default().bg(DIM)),
            Span::raw(" none  "),
        ];
        if let Some((_, px)) = app.ruler_b.or(app.ruler_a) {
            keys.push(Span::styled(" p ", Style::default().bg(DIM)));
            keys.push(Span::raw(format!(" {}", fmt_px(px, app.digits))));
        }
        let p = Paragraph::new(vec![
            Line::from(vec![
                Span::styled(format!(" {} ", e.side), Style::default().bg(if buy { UP } else { DOWN }).fg(Color::Black).add_modifier(Modifier::BOLD)),
                Span::raw(format!(" {}  #{}", e.symbol, e.ticket)),
            ]),
            Line::from(Span::styled(format!("open {}   now {}", fmt_px(e.open, app.digits), fmt_px(now, app.digits)), Style::default().fg(DIM))),
            Line::from(""),
            field("SL", 0, &e.sl, sl_hint),
            field("TP", 1, &e.tp, tp_hint),
            Line::from(""),
            Line::from(keys),
            Line::from(vec![Span::styled(" Esc ", Style::default().bg(DIM)), Span::raw(" cancel")]),
        ])
        .block(Block::bordered().title(" Stop loss / Take profit ").border_style(Style::default().fg(Color::Cyan)));
        f.render_widget(Clear, r);
        f.render_widget(p, r);
    }
    if let Some((side, text)) = &app.ticket {
        let area = f.area();
        let w = 46u16.min(area.width.saturating_sub(4));
        let r = Rect { x: area.x + (area.width.saturating_sub(w)) / 2, y: area.y + area.height / 2 - 4, width: w, height: 8 };
        let buy = *side == "BUY";
        let color = if buy { UP } else { DOWN };
        let q = app.watch.iter().find(|q| q.name == app.symbol);
        let px = q.map(|q| if buy { q.ask } else { q.bid }).filter(|p| *p > 0.0);
        let price = px.map(|p| format!("at market ≈ {:.*}", app.digits as usize, p)).unwrap_or_else(|| "at market".into());
        let real = if app.is_demo() { Span::styled("demo", Style::default().fg(DIM)) } else { Span::styled("REAL money", Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)) };
        let p = Paragraph::new(vec![
            Line::from(vec![Span::styled(format!(" {side} "), Style::default().bg(color).fg(Color::Black).add_modifier(Modifier::BOLD)), Span::raw(format!(" {}  ", app.symbol)), real]),
            Line::from(""),
            Line::from(vec![
                Span::raw("Lots  "),
                Span::styled(format!(" {text:<8}"), Style::default().bg(Color::Rgb(40, 44, 52)).add_modifier(Modifier::BOLD)),
                Span::styled("▏", Style::default().fg(Color::Cyan)),
                Span::styled(format!("  min {}", app.fmt_lots(app.lot_min)), Style::default().fg(DIM)),
            ]),
            Line::from(Span::styled(price, Style::default().fg(DIM))),
            Line::from(""),
            Line::from(vec![
                Span::styled(" Enter ", Style::default().bg(color).fg(Color::Black)),
                Span::raw(format!(" {}   ", side.to_lowercase())),
                Span::styled(" ↑↓ ", Style::default().bg(DIM)),
                Span::raw(" or type   "),
                Span::styled(" Esc ", Style::default().bg(DIM)),
                Span::raw(" cancel"),
            ]),
        ])
        .block(Block::bordered().title(" New order ").border_style(Style::default().fg(color)));
        f.render_widget(Clear, r);
        f.render_widget(p, r);
    }
    if let Some((desc, _)) = &app.confirm {
        let area = f.area();
        let w = (desc.len() as u16 + 10).clamp(40, area.width.saturating_sub(4));
        let r = Rect { x: area.x + (area.width.saturating_sub(w)) / 2, y: area.y + area.height / 2 - 3, width: w, height: 5 };
        f.render_widget(Clear, r);
        let real = if app.is_demo() { "" } else { "  (REAL money)" };
        let p = Paragraph::new(vec![
            Line::from(Span::styled(format!("{desc}{real}"), Style::default().add_modifier(Modifier::BOLD))),
            Line::from(""),
            Line::from(vec![Span::styled(" y ", Style::default().bg(UP).fg(Color::Black)), Span::raw(" confirm    "), Span::styled(" any key ", Style::default().bg(DIM)), Span::raw(" cancel")]),
        ])
        .block(Block::bordered().title(" Confirm ").border_style(Style::default().fg(Color::Yellow)));
        f.render_widget(p, r);
    }
}

/// The text box for a token, a webhook or the disconnect wait.
fn draw_ask(f: &mut Frame, app: &App) {
    let Some((ask, text)) = &app.ask else { return };
    let (title, help): (&str, &[&str]) = match ask {
        Ask::TelegramToken => (" Connect Telegram ", &["1. In Telegram, open @BotFather and send /newbot, pick a name", "2. Paste the token it gives you here and press Enter", "3. Then open your bot's chat in Telegram and press Start"]),
        Ask::DiscordWebhook => (" Connect Discord ", &["Server settings → Integrations → Webhooks → New Webhook,", "pick the channel, Copy Webhook URL, paste it here, Enter"]),
        Ask::DisconnectWait => (" Alert when offline longer than ", &["e.g. 90s, 3m, 10m"]),
    };
    let area = f.area();
    let w = 72u16.min(area.width.saturating_sub(4));
    let h = help.len() as u16 + 6;
    let r = Rect { x: area.x + (area.width.saturating_sub(w)) / 2, y: area.y + area.height.saturating_sub(h) / 2, width: w, height: h };
    // a secret shows only its last 4 characters
    let shown: String = if *ask == Ask::DisconnectWait {
        text.clone()
    } else {
        let n = text.chars().count();
        text.chars().enumerate().map(|(i, c)| if i + 4 < n { '•' } else { c }).collect()
    };
    let room = w.saturating_sub(6) as usize;
    let tail: String = shown.chars().rev().take(room).collect::<Vec<_>>().into_iter().rev().collect();
    let mut lines: Vec<Line> = help.iter().map(|l| Line::from(Span::styled(*l, Style::default().fg(DIM)))).collect();
    lines.push(Line::from(""));
    lines.push(Line::from(vec![Span::styled(format!(" {tail}"), Style::default().bg(Color::Rgb(40, 44, 52)).add_modifier(Modifier::BOLD)), Span::styled("▏", Style::default().fg(Color::Cyan))]));
    lines.push(Line::from(vec![Span::styled(" Enter ", Style::default().bg(UP).fg(Color::Black)), Span::raw(" save   "), Span::styled(" Esc ", Style::default().bg(DIM)), Span::raw(" cancel")]));
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(lines).block(Block::bordered().title(title).border_style(Style::default().fg(Color::Cyan))), r);
}

fn draw_ea_form(f: &mut Frame, app: &App) {
    let Some(form) = &app.ea_form else { return };
    let area = f.area();
    let w = 78u16.min(area.width.saturating_sub(4));
    let h = (form.rows.len() as u16 + 4).min(area.height.saturating_sub(2));
    let r = Rect { x: area.x + (area.width.saturating_sub(w)) / 2, y: area.y + area.height.saturating_sub(h) / 3, width: w, height: h };
    let mut lines: Vec<Line> = vec![];
    for (i, (key, label, kind, min, max, v, orig)) in form.rows.iter().enumerate() {
        let sel = i == form.sel;
        let changed = v != orig;
        let range = if kind == "bool" {
            "Space: on / off".to_string()
        } else if let Some(o) = kind.strip_prefix("enum:") {
            format!("Space: {}", o.replace('|', " / "))
        } else {
            format!("{} – {}", fmt_num(*min), fmt_num(*max))
        };
        let st = if sel { Style::default().bg(Color::Rgb(40, 44, 52)).add_modifier(Modifier::BOLD) } else { Style::default() };
        lines.push(
            Line::from(vec![
                Span::styled(if sel { "▶ " } else { "  " }, Style::default().fg(Color::Cyan)),
                Span::raw(format!("{:<34}", label.chars().take(33).collect::<String>())),
                Span::styled(format!(" {:<10}", if v.is_empty() { "…" } else { v }), Style::default().fg(if changed { Color::Yellow } else { Color::Reset })),
                Span::styled(if sel && kind != "bool" && !kind.starts_with("enum:") { "▏" } else { " " }, Style::default().fg(Color::Cyan)),
                Span::styled(format!(" {range}"), Style::default().fg(DIM)),
                Span::styled(format!("  {key}"), Style::default().fg(Color::Rgb(70, 74, 84))),
            ])
            .style(st),
        );
    }
    lines.push(Line::from(""));
    lines.push(Line::from(vec![
        Span::styled(" Enter ", Style::default().bg(UP).fg(Color::Black)),
        Span::raw(" apply (a running EA restarts on it)   "),
        Span::styled(" ↑↓ ", Style::default().bg(DIM)),
        Span::raw(" move   "),
        Span::styled(" Esc ", Style::default().bg(DIM)),
        Span::raw(" cancel"),
    ]));
    f.render_widget(Clear, r);
    f.render_widget(Paragraph::new(lines).block(Block::bordered().title(format!(" ⚙ {} — settings ", form.id)).border_style(Style::default().fg(Color::Cyan))), r);
}

/// 0.01 → "0.01", 1e9 → "any"
fn fmt_num(x: f64) -> String {
    if x.abs() >= 1e8 {
        "any".into()
    } else {
        format!("{x}")
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

fn draw_settings(f: &mut Frame, app: &mut App) {
    let Some(tab) = app.settings else { return };
    let area = f.area();
    let rows_n = (alerts::CHANNELS.len() + alerts::EVENTS.len() + 3).max(STYLE_NAMES.len() + OVERLAY_NAMES.len() + OSC_NAMES.len() + SHOW_NAMES.len() + 9) as u16;
    let h = (rows_n + 6).min(area.height.saturating_sub(2));
    let w = 84u16.min(area.width.saturating_sub(4));
    let r = Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height.saturating_sub(h)) / 3, width: w, height: h };
    f.render_widget(Clear, r);
    let block = Block::bordered().title(" ⚙ Settings — ←→ tab · ↑↓ · Space/click · Esc close ").border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(r);
    f.render_widget(block, r);
    // tab strip
    let mut x = inner.x + 1;
    let mut strip = vec![Span::raw(" ")];
    for (i, t) in SETTINGS_TABS.iter().enumerate() {
        let span = Span::styled(format!(" {t} "), if i == tab { Style::default().fg(Color::Black).bg(Color::Cyan) } else { Style::default().fg(DIM) });
        let sw = span.width() as u16;
        app.hits.borrow_mut().push((Rect { x, y: inner.y, width: sw, height: 1 }, Hit::SettingsTab(i)));
        x += sw + 1;
        strip.push(span);
        strip.push(Span::raw(" "));
    }
    f.render_widget(Paragraph::new(Line::from(strip)), Rect { height: 1, ..inner });
    let list = Rect { x: inner.x, y: inner.y + 2, width: inner.width, height: inner.height.saturating_sub(3) };
    let check = |on: bool| Span::styled(if on { "[✓]" } else { "[ ]" }, Style::default().fg(if on { UP } else { DIM }));
    let radio = |on: bool| Span::styled(if on { "(●)" } else { "( )" }, Style::default().fg(if on { UP } else { DIM }));
    let dim = |t: String| Cell::from(Span::styled(t, Style::default().fg(DIM)));
    let heading = |t: &'static str| Row::new(vec![Cell::from(""), Cell::from(Span::styled(t, Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)))]);
    let (header, rows, widths, foot): (Vec<&str>, Vec<Row>, Vec<Constraint>, String) = match tab {
        0 => {
            let mut rows = vec![heading("CHART TYPE")];
            rows.extend(STYLE_NAMES.iter().map(|(st, name)| Row::new(vec![Cell::from(radio(app.style == *st)), Cell::from(name.to_string())])));
            rows.extend([Row::new(vec![""]), heading("ON THE CHART")]);
            rows.extend(OVERLAY_NAMES.iter().map(|(o, name)| Row::new(vec![Cell::from(radio(app.overlay == *o)), Cell::from(name.to_string())])));
            rows.extend([Row::new(vec![""]), heading("BELOW THE CHART")]);
            rows.extend(OSC_NAMES.iter().map(|(o, name)| Row::new(vec![Cell::from(radio(app.osc == *o)), Cell::from(name.to_string())])));
            rows.extend([Row::new(vec![""]), heading("SHOW")]);
            rows.extend(SHOW_NAMES.iter().enumerate().map(|(i, name)| Row::new(vec![Cell::from(check(app.show[i])), Cell::from(name.to_string())])));
            (vec![], rows, vec![Constraint::Length(4), Constraint::Min(20)], "pick one in each group, switch what to show · keys: i cycles the overlay, o the oscillator".into())
        }
        1 => {
            let rows = app
                .eas
                .iter()
                .map(|e| {
                    let on = e["running"].as_bool() == Some(true);
                    let set = &e["settings"];
                    let mode = if set["dry_run"].as_bool() == Some(true) { "dry run" } else if set["live"].as_bool() == Some(true) { "REAL" } else { "demo" };
                    Row::new(vec![
                        Cell::from(check(on)),
                        Cell::from(Span::styled(e["id"].as_str().unwrap_or("").to_string(), Style::default().add_modifier(Modifier::BOLD))),
                        Cell::from(Span::styled(if on { "running" } else { "stopped" }, Style::default().fg(if on { UP } else { DIM }))),
                        Cell::from(Span::styled(mode, Style::default().fg(if mode == "REAL" { DOWN } else if mode == "dry run" { Color::Yellow } else { Color::Reset }))),
                        dim(format!("{} lots · {}", set["lots"], set["symbol"].as_str().unwrap_or(""))),
                    ])
                })
                .collect();
            let foot = if app.eas.is_empty() { "no EA yet — mt5 ea start threecandle --lots 0.01 --dry-run".to_string() } else { "Space start / stop · Enter settings · stopping leaves its open trade with its SL".into() };
            (vec!["", "EA", "STATUS", "MODE", ""], rows, vec![Constraint::Length(4), Constraint::Length(24), Constraint::Length(9), Constraint::Length(8), Constraint::Min(10)], foot)
        }
        _ => {
            let c = &app.alerts;
            let mut rows = vec![heading("SEND TO")];
            rows.extend(alerts::CHANNELS.iter().map(|ch| {
                let (_, on) = c.channel(ch);
                let name = match *ch {
                    "telegram" => "Telegram",
                    "discord" => "Discord",
                    _ => "Mac notification",
                };
                let note = match *ch {
                    "telegram" => c.telegram.as_ref().map(|t| if t.chat_id.is_empty() { format!("waiting — press Start in t.me/{}", t.bot) } else { format!("bot {} → chat {} · e change", alerts::mask(&t.token), t.chat_id) }),
                    "discord" => c.discord.as_ref().map(|d| format!("webhook {} · e change", alerts::mask(&d.webhook))),
                    _ => Some(String::new()),
                }
                .unwrap_or_else(|| "not set up — click to connect".into());
                Row::new(vec![Cell::from(check(on)), Cell::from(Line::from(vec![Span::raw(format!("{name:<18}")), Span::styled(note, Style::default().fg(DIM))]))])
            }));
            rows.extend([Row::new(vec![""]), heading("ALERT ME WHEN")]);
            rows.extend(alerts::EVENTS.iter().map(|(k, what, _)| {
                let extra = if *k == "disconnect" { format!(" (after {}s)", c.disconnect_after_s) } else { String::new() };
                Row::new(vec![Cell::from(check(c.event_on(k))), Cell::from(format!("{}{extra}", capitalize(what)))])
            }));
            (vec![], rows, vec![Constraint::Length(4), Constraint::Min(20)], match &app.alert_busy {
                Some(b) => format!("⏳ {b}"),
                None => "Space/click toggles · e on a channel or the wait changes it · t test".into(),
            })
        }
    };
    let has_header = !header.is_empty();
    let mut t = Table::new(rows, widths).row_highlight_style(Style::default().bg(Color::Rgb(40, 44, 52)));
    if has_header {
        t = t.header(Row::new(header).style(Style::default().fg(DIM)));
    }
    f.render_stateful_widget(t, list, &mut app.settings_state);
    if inner.height > 1 {
        f.render_widget(Paragraph::new(Span::styled(format!(" {foot}"), Style::default().fg(DIM))), Rect { y: inner.bottom() - 1, height: 1, ..inner });
    }
    let top = has_header as u16;
    let body = Rect { x: list.x, y: list.y + top, width: list.width, height: list.height.saturating_sub(top) };
    // the popup covers whatever was clickable under it
    app.hits.borrow_mut().push((r, Hit::Settings { offset: usize::MAX / 2 }));
    app.hits.borrow_mut().push((body, Hit::Settings { offset: app.settings_state.offset() }));
    // tab hits were pushed before the cover: push them again on top
    let tabs: Vec<(Rect, Hit)> = app.hits.borrow().iter().filter(|(_, h)| matches!(h, Hit::SettingsTab(_))).cloned().collect();
    app.hits.borrow_mut().extend(tabs);
}

fn draw_draw_menu(f: &mut Frame, app: &mut App) {
    let Some(sel) = app.draw_menu else { return };
    let area = f.area();
    let btn = app.draw_btn.get();
    let (w, h) = (44u16.min(area.width), DRAW_ROWS as u16 + 2);
    let r = Rect { x: btn.x.min(area.right().saturating_sub(w)), y: (btn.y + 1).min(area.bottom().saturating_sub(h)), width: w, height: h };
    let n = app.drawings.len();
    let mut lines = vec![];
    for (i, t) in Tool::ALL.iter().enumerate() {
        let how = if t.sized() { "centre, size" } else if t.points() == 2 { "2 points" } else { "1 point" };
        lines.push(Line::from(vec![
            Span::styled(format!(" {} ", i + 1), Style::default().fg(DIM)),
            Span::styled(format!(" {}  ", t.icon()), Style::default().fg(PEN)),
            Span::raw(format!("{:<18}", t.name())),
            Span::styled(how, Style::default().fg(DIM)),
        ]));
    }
    let st = |on: bool| Style::default().fg(if on { Color::Reset } else { DIM });
    lines.push(Line::from(vec![
        Span::styled(" m ", Style::default().fg(DIM)),
        Span::styled(" ✥  ", Style::default().fg(MOVING)),
        Span::styled(format!("{:<18}", "Move"), st(n > 0)),
        Span::styled("pick up, put down", Style::default().fg(DIM)),
    ]));
    let lines_n = app.drawings.iter().filter(|d| d.alertable()).count();
    lines.push(Line::from(vec![
        Span::styled(" a ", Style::default().fg(DIM)),
        Span::styled(" 🔔 ", Style::default().fg(ALERT)),
        Span::styled(format!("{:<18}", "Alert"), st(lines_n > 0)),
        Span::styled("price crosses a line", Style::default().fg(DIM)),
    ]));
    lines.push(Line::from(vec![
        Span::styled(" e ", Style::default().fg(DIM)),
        Span::styled(" ⌫  ", Style::default().fg(ERASE)),
        Span::styled(format!("{:<18}", "Eraser"), st(n > 0)),
        Span::styled("click to remove", Style::default().fg(DIM)),
    ]));
    lines.push(Line::from(""));
    lines.push(Line::from(vec![Span::styled(" u ", Style::default().fg(DIM)), Span::styled(" ↶  Undo", st(!app.undo.is_empty()))]));
    if app.clear_armed {
        lines.push(Line::from(vec![Span::raw("   "), Span::styled(format!(" ✕  Again to remove all {n}"), Style::default().fg(DOWN).add_modifier(Modifier::BOLD))]));
    } else {
        lines.push(Line::from(vec![Span::raw("   "), Span::styled(format!(" ✕  Remove all on {} ({n})", app.symbol), st(n > 0))]));
    }
    for (i, l) in lines.iter_mut().enumerate() {
        if i == sel {
            *l = l.clone().style(Style::default().bg(Color::Rgb(40, 44, 52)).add_modifier(Modifier::BOLD));
        }
    }
    let p = Paragraph::new(lines).block(Block::bordered().title(" ✎ Draw — ↑↓ Enter · Esc ").border_style(Style::default().fg(PEN)));
    f.render_widget(Clear, r);
    f.render_widget(p, r);
    let body = Rect { x: r.x + 1, y: r.y + 1, width: r.width.saturating_sub(2), height: r.height.saturating_sub(2) };
    app.hits.borrow_mut().push((r, Hit::DrawMenu { offset: usize::MAX / 2 }));
    app.hits.borrow_mut().push((body, Hit::DrawMenu { offset: 0 }));
}

fn draw_accounts(f: &mut Frame, app: &mut App) {
    let Some(list) = &app.accts else { return };
    let area = f.area();
    let h = (list.len() as u16 + 6).min(area.height.saturating_sub(4));
    let w = 76u16.min(area.width.saturating_sub(4));
    let r = Rect { x: area.x + (area.width - w) / 2, y: area.y + (area.height.saturating_sub(h)) / 3, width: w, height: h };
    let mut rows: Vec<Row> = list
        .iter()
        .map(|(a, on)| {
            let cur = a.name == app.account_name;
            Row::new(vec![
                Cell::from(Span::styled(format!("{}{}", if cur { "▶ " } else { "  " }, a.name), Style::default().add_modifier(if cur { Modifier::BOLD } else { Modifier::empty() }))),
                Cell::from(a.server.clone()),
                Cell::from(a.login.to_string()),
                Cell::from(Span::styled(if *on { "● connected" } else { "○ offline" }, Style::default().fg(if *on { UP } else { DIM }))),
            ])
        })
        .collect();
    rows.push(Row::new(vec![Cell::from(Span::styled("  + add account", Style::default().fg(Color::Cyan))), Cell::from(""), Cell::from(""), Cell::from("")]));
    let t = Table::new(rows, [Constraint::Length(22), Constraint::Length(24), Constraint::Length(12), Constraint::Length(12)])
        .header(Row::new(vec!["  ACCOUNT", "SERVER", "LOGIN", "SESSION"]).style(Style::default().fg(DIM)))
        .block(Block::bordered().title(" Accounts — ↑↓ Enter switch · n add · Esc close ").border_style(Style::default().fg(Color::Cyan)))
        .row_highlight_style(Style::default().bg(Color::Rgb(40, 44, 52)));
    f.render_widget(Clear, r);
    f.render_stateful_widget(t, r, &mut app.accts_state);
    let body = Rect { x: r.x + 1, y: r.y + 2, width: r.width.saturating_sub(2), height: r.height.saturating_sub(3) };
    // the popup covers whatever was clickable under it
    app.hits.borrow_mut().push((r, Hit::Accounts { offset: usize::MAX / 2 }));
    app.hits.borrow_mut().push((body, Hit::Accounts { offset: app.accts_state.offset() }));
}

fn draw_header(f: &mut Frame, area: Rect, app: &App) {
    let mut spans = vec![Span::styled(" mt5 ", Style::default().bg(Color::Blue).fg(Color::White).add_modifier(Modifier::BOLD)), Span::raw(format!(" {} ", app.account_name))];
    let w = (spans[0].width() + spans[1].width()) as u16;
    app.hits.borrow_mut().push((Rect { x: area.x, y: area.y, width: w.min(area.width), height: 1 }, Hit::Account));
    if let Some(s) = &app.summary {
        let a = &s["account"];
        let demo = a["is_demo"].as_bool().unwrap_or(false);
        spans.push(Span::styled(if demo { " DEMO " } else { " REAL " }, Style::default().bg(if demo { UP } else { DOWN }).fg(Color::Black)));
        spans.push(Span::styled(format!("  {}", a["server"].as_str().unwrap_or("")), Style::default().fg(DIM)));
        let cur = a["currency"].as_str().unwrap_or("");
        spans.push(Span::raw(format!("   Balance {:.2} {cur}", a["balance"].as_f64().unwrap_or(0.0))));
        spans.push(Span::raw(format!("   Equity {:.2}", s["equity"].as_f64().unwrap_or(0.0))));
        let fl = s["floating_profit"].as_f64().unwrap_or(0.0);
        let fl = if fl.abs() < 0.005 { 0.0 } else { fl };
        spans.push(Span::raw("   P/L "));
        spans.push(Span::styled(format!("{fl:+.2}"), Style::default().fg(if fl > 0.0 { UP } else if fl < 0.0 { DOWN } else { Color::Reset })));
    } else {
        spans.push(Span::styled(" connecting…", Style::default().fg(DIM)));
    }
    spans.push(Span::styled(format!("   lots {} ", app.lots_str()), Style::default().add_modifier(Modifier::BOLD)));
    if !app.live && !app.is_demo() && app.summary.is_some() {
        spans.push(Span::styled(" trading off (no --live) ", Style::default().fg(Color::Yellow)));
    }
    for e in app.active_eas() {
        let set = &e["settings"];
        let (state, color) = if e.pointer("/state/locked").and_then(Value::as_bool) == Some(true) {
            ("daily lock", Color::Yellow)
        } else if set["dry_run"].as_bool() == Some(true) {
            ("dry run", Color::Yellow)
        } else if e.pointer("/live/error").is_some_and(|x| !x.is_null()) && e.pointer("/live/connected").and_then(Value::as_bool) != Some(true) {
            ("paused", DOWN)
        } else {
            ("running", UP)
        };
        let sym = set["symbol"].as_str().unwrap_or("");
        let other = if sym != app.symbol { format!(" {sym}") } else { String::new() };
        spans.push(Span::raw("  "));
        spans.push(Span::styled(format!(" EA {}{other} ", set["strategy"].as_str().unwrap_or("")), Style::default().bg(Color::Rgb(41, 98, 255)).fg(Color::White)));
        spans.push(Span::styled(format!(" ● {state}"), Style::default().fg(color)));
    }
    // top right: settings (chart indicators, EAs, alerts)
    let (label, style) = (" ⚙ Settings ", Style::default().fg(Color::White).bg(Color::Rgb(60, 64, 72)));
    let bw = Span::raw(label).width() as u16;
    let used: u16 = spans.iter().map(|s| s.width() as u16).sum();
    f.render_widget(Paragraph::new(Line::from(spans)), area);
    if area.width >= used + bw + 2 {
        let r = Rect { x: area.right() - bw, y: area.y, width: bw, height: 1 };
        f.render_widget(Paragraph::new(Span::styled(label, style)), r);
        app.hits.borrow_mut().push((r, Hit::Gear));
    }
}

fn focus_style(app: &App, f: Focus) -> Style {
    if app.focus == f { Style::default().fg(Color::Cyan) } else { Style::default().fg(DIM) }
}

fn draw_watch(f: &mut Frame, area: Rect, app: &mut App) {
    let rows: Vec<Row> = app
        .watch
        .iter()
        .map(|w| {
            let col = match w.up {
                Some(true) => UP,
                Some(false) => DOWN,
                None => Color::Reset,
            };
            let spread = if w.bid > 0.0 { (w.ask - w.bid) * 10f64.powi(w.digits as i32) } else { 0.0 };
            let bold = if w.name == app.symbol { Modifier::BOLD } else { Modifier::empty() };
            Row::new(vec![
                Cell::from(Span::styled(w.name.clone(), Style::default().add_modifier(bold))),
                Cell::from(Span::styled(if w.bid > 0.0 { fmt_px(w.bid, w.digits) } else { "-".into() }, Style::default().fg(col))),
                Cell::from(Span::styled(format!("{spread:.0}"), Style::default().fg(DIM))),
            ])
        })
        .collect();
    let t = Table::new(rows, [Constraint::Length(10), Constraint::Length(11), Constraint::Length(5)])
        .header(Row::new(vec!["SYMBOL", "BID", "SPRD"]).style(Style::default().fg(DIM)))
        .block(Block::bordered().title(" Market Watch ").border_style(focus_style(app, Focus::Watch)))
        .row_highlight_style(if app.focus == Focus::Watch { Style::default().bg(Color::Rgb(40, 44, 52)) } else { Style::default() });
    f.render_stateful_widget(t, area, &mut app.watch_state);
    let body = Rect { x: area.x + 1, y: area.y + 2, width: area.width.saturating_sub(2), height: area.height.saturating_sub(3) };
    app.hits.borrow_mut().push((body, Hit::Watch { offset: app.watch_state.offset() }));
}

fn overlays(app: &App) -> Vec<(String, Vec<f64>, Color)> {
    let closes: Vec<f64> = app.bars.iter().map(|b| b.c).collect();
    match app.overlay {
        Overlay::None => vec![],
        Overlay::Sma => vec![("MA20".into(), ta::sma(&closes, 20), Color::Yellow), ("MA50".into(), ta::sma(&closes, 50), Color::Magenta)],
        Overlay::Ema => vec![("EMA20".into(), ta::ema(&closes, 20), Color::Yellow), ("EMA50".into(), ta::ema(&closes, 50), Color::Magenta)],
        Overlay::Bands => {
            let (m, u, l) = ta::bollinger(&closes, 20, 2.0);
            vec![("BB20".into(), m, Color::Yellow), ("".into(), u, Color::Cyan), ("".into(), l, Color::Cyan)]
        }
    }
}

/// Returns (plot width, visible bar range) so the oscillator pane lines up.
/// Which line of a position is dragged: its SL, its TP, or the entry (pulled out into a new SL
/// or TP, whichever side of the entry it is let go on).
#[derive(Clone, Copy, PartialEq, Debug)]
enum Grip {
    Sl,
    Tp,
    Entry,
}

#[derive(Clone, Copy)]
struct SlTpDrag {
    ticket: i64,
    grip: Grip,
    price: f64,
}

struct Edit {
    ticket: i64,
    symbol: String,
    digits: u32,
    side: String,
    open: f64,
    field: usize, // 0 = SL, 1 = TP
    sl: String,
    tp: String,
    /// typing into an untouched field replaces its pre-filled value
    touched: [bool; 2],
}

struct Geom {
    plot: Rect,
    per: u16,
    cols: Vec<Bar>,
    lo: f64,
    hi: f64,
    /// seconds per bar (to count on past the newest bar)
    step: i64,
    /// times of the bars after the last column, when scrolled back (they are real bars, with
    /// their own gaps: weekends, sessions)
    after: Vec<i64>,
    /// cell of a candle's column that holds its wick
    wick_dx: u16,
}

impl Geom {
    fn bar_at(&self, x: u16) -> Option<&Bar> {
        self.cols.get(x.checked_sub(self.plot.x)? as usize / self.per as usize)
    }
    /// Price at the middle of screen row `y`.
    fn price_at(&self, y: u16) -> f64 {
        let r = y.saturating_sub(self.plot.y) as f64;
        self.hi - ((r * 2.0 + 1.0) / (self.plot.height as f64 * 2.0)) * (self.hi - self.lo)
    }
    /// (bar time, price) under a screen cell
    fn point_at(&self, x: u16, y: u16) -> Option<(i64, f64)> {
        Some((self.bar_at(x)?.t, self.price_at(y)))
    }
    /// Screen column of the candle holding time `t` (clamped to the plot edges).
    fn x_of(&self, t: i64) -> u16 {
        let i = self.cols.partition_point(|b| b.t <= t);
        self.plot.x + i.saturating_sub(1) as u16 * self.per
    }
    fn y_of(&self, p: f64) -> u16 {
        let r = ((self.hi - p) / (self.hi - self.lo) * self.plot.height as f64).floor();
        self.plot.y + r.clamp(0.0, self.plot.height as f64 - 1.0) as u16
    }
    fn contains(&self, x: u16, y: u16) -> bool {
        x >= self.plot.x && x < self.plot.x + self.plot.width && y >= self.plot.y && y < self.plot.y + self.plot.height
    }
    /// Bar time of screen column `x`, counted on in bars past the newest one (the empty margin).
    fn time_at(&self, x: u16) -> Option<i64> {
        let i = (x.checked_sub(self.plot.x)? / self.per.max(1)) as usize;
        if let Some(b) = self.cols.get(i) {
            return Some(b.t);
        }
        let j = i - self.cols.len();
        if let Some(t) = self.after.get(j) {
            return Some(*t);
        }
        let last = self.after.last().copied().or(self.cols.last().map(|b| b.t))?;
        (self.step > 0).then(|| last + (j + 1 - self.after.len()) as i64 * self.step)
    }
    /// (time, price) of a cell anywhere in the plot, the right margin included.
    fn point_any(&self, x: u16, y: u16) -> Option<(i64, f64)> {
        Some((self.time_at(x)?, self.price_at(y)))
    }
    /// The wick cell of the candle column holding `x`.
    fn snap_x(&self, x: u16) -> u16 {
        let per = self.per.max(1);
        let x = x.clamp(self.plot.x, (self.plot.x + self.plot.width).saturating_sub(1));
        (self.plot.x + (x - self.plot.x) / per * per + self.wick_dx).min((self.plot.x + self.plot.width).saturating_sub(1))
    }
}

/// Merge consecutive bars into one (for zoomed-out views).
fn merge(b: &[Bar]) -> Bar {
    Bar {
        t: b[0].t,
        o: b[0].o,
        h: b.iter().map(|x| x.h).fold(f64::MIN, f64::max),
        l: b.iter().map(|x| x.l).fold(f64::MAX, f64::min),
        c: b[b.len() - 1].c,
        v: b.iter().map(|x| x.v).sum(),
    }
}

/// Heikin Ashi bars of `b` (each from the previous one, so computed over all loaded bars).
fn heikin_ashi(b: &[Bar]) -> Vec<Bar> {
    let mut out: Vec<Bar> = Vec::with_capacity(b.len());
    for x in b {
        let c = (x.o + x.h + x.l + x.c) / 4.0;
        let o = out.last().map_or((x.o + x.c) / 2.0, |p| (p.o + p.c) / 2.0);
        out.push(Bar { t: x.t, o, h: x.h.max(o).max(c), l: x.l.min(o).min(c), c, v: x.v });
    }
    out
}

/// Returns the plot width, cells per column, and for each column the index of its last raw bar.
fn draw_chart(f: &mut Frame, area: Rect, app: &App) -> (u16, u16, Vec<usize>) {
    let (per, group) = ZOOMS[app.zoom.min(ZOOMS.len() - 1)];
    let ovs = overlays(app);
    let end = app.bars.len().saturating_sub(app.scroll);
    let last = app.bars.get(end.wrapping_sub(1)).copied();
    // every timeframe, the current one highlighted (keys 1-9 pick them in this order)
    let mut title = vec![Span::styled(format!(" {} ", app.symbol), Style::default().add_modifier(Modifier::BOLD))];
    let mut x = area.x + 1 + title[0].width() as u16;
    for (i, t) in TFS.iter().enumerate() {
        let span = if i == app.tf {
            Span::styled(format!(" {t} "), Style::default().bg(Color::Cyan).fg(Color::Black).add_modifier(Modifier::BOLD))
        } else {
            Span::styled(format!(" {t} "), Style::default().fg(DIM))
        };
        let w = span.width() as u16;
        if x + w < area.right() {
            app.hits.borrow_mut().push((Rect { x, y: area.y, width: w, height: 1 }, Hit::Tf(i)));
        }
        x += w;
        title.push(span);
    }
    let draw_label = match app.pen {
        _ if app.erasing && app.alerting => " 🔔 Alert ".to_string(),
        _ if app.erasing => " ⌫ Eraser ".to_string(),
        _ if app.moving => " ✥ Move ".to_string(),
        Some(p) if p.tool.points() == 2 => format!(" ✎ {} {}/2 ", p.tool.name(), if p.first.is_some() { 2 } else { 1 }),
        Some(p) => format!(" ✎ {} ", p.tool.name()),
        None => " ✎ Draw ".into(),
    };
    let draw_span = if app.erasing || app.moving {
        Span::styled(draw_label, Style::default().fg(Color::Black).bg(if app.moving { MOVING } else if app.alerting { ALERT } else { ERASE }).add_modifier(Modifier::BOLD))
    } else if app.pen.is_some() || app.draw_menu.is_some() {
        Span::styled(draw_label, Style::default().fg(Color::Black).bg(PEN).add_modifier(Modifier::BOLD))
    } else {
        Span::styled(draw_label, Style::default().fg(PEN))
    };
    let w = draw_span.width() as u16;
    if x + w < area.right() {
        let r = Rect { x, y: area.y, width: w, height: 1 };
        app.hits.borrow_mut().push((r, Hit::Draw));
        app.draw_btn.set(r);
    }
    title.push(draw_span);
    let hovered = app.cross.filter(|_| app.cross_on).and_then(|(x, _)| app.geom.borrow().as_ref().and_then(|g| g.bar_at(x).copied()));
    if let Some(b) = hovered {
        title.push(Span::styled(format!(" {} ", human::fmt_time(b.t).get(5..16).unwrap_or("")), Style::default().fg(Color::Black).bg(Color::Gray)));
    }
    if let Some(b) = hovered.or(last) {
        let d = app.digits;
        title.push(Span::styled(format!(" O {} H {} L {} C {} ", fmt_px(b.o, d), fmt_px(b.h, d), fmt_px(b.l, d), fmt_px(b.c, d)), Style::default().fg(if b.c >= b.o { UP } else { DOWN })));
    }
    for (name, _, col) in &ovs {
        if !name.is_empty() {
            title.push(Span::styled(format!(" {name}"), Style::default().fg(*col)));
        }
    }
    if group > 1 {
        title.push(Span::styled(format!("  {group} bars/col "), Style::default().fg(DIM)));
    }
    if (app.vscale - 1.0).abs() > 1e-9 {
        title.push(Span::styled(format!("  ↕{:.1}x ", app.vscale), Style::default().fg(Color::Yellow)));
    }
    if app.scroll > 0 {
        title.push(Span::styled(format!("  ◀ {} bars back (End = latest) ", app.scroll), Style::default().fg(Color::Yellow)));
    }
    let block = Block::bordered().title(Line::from(title)).border_style(focus_style(app, Focus::Chart));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let axis_w = 11u16;
    if inner.width < axis_w + 10 || inner.height < 4 || app.bars.is_empty() {
        f.render_widget(Paragraph::new(Span::styled(" loading…", Style::default().fg(DIM))), inner);
        return (inner.width.saturating_sub(axis_w), per, vec![]);
    }
    let plot = Rect { x: inner.x, y: inner.y, width: inner.width - axis_w, height: inner.height - 1 };
    let right_pad = (plot.width / 16).clamp(3, 10); // breathing room before the price axis
    let cols = (plot.width.saturating_sub(right_pad) / per) as usize;
    let start = end.saturating_sub(cols * group);
    app.view.set(cols * group);
    // columns, grouped from the newest bar backwards
    let ha = (app.style == ChartKind::HeikinAshi).then(|| heikin_ashi(&app.bars[..end]));
    let src: &[Bar] = ha.as_deref().unwrap_or(&app.bars);
    let (mut vis, mut idx) = (vec![], vec![]);
    let mut i = end;
    while i > start {
        let s0 = i.saturating_sub(group).max(start);
        vis.push(merge(&src[s0..i]));
        idx.push(i - 1);
        i = s0;
    }
    vis.reverse();
    idx.reverse();
    let vis = &vis[..];

    let mut lo = vis.iter().map(|b| b.l).fold(f64::MAX, f64::min);
    let mut hi = vis.iter().map(|b| b.h).fold(f64::MIN, f64::max);
    for (_, s, _) in &ovs {
        for &k in &idx {
            let v = s[k];
            if v.is_finite() {
                lo = lo.min(v);
                hi = hi.max(v);
            }
        }
    }
    let pad = ((hi - lo) * 0.04).max(10f64.powi(-(app.digits as i32)));
    lo -= pad;
    hi += pad;
    // squeezed timeline: candles touch side by side, so flatten them to keep the shape readable
    let flat = match group {
        1 => 1.0,
        2..=3 => 0.8,
        _ => 0.65,
    };
    if flat < 1.0 {
        let (mid, half) = ((hi + lo) / 2.0, (hi - lo) / 2.0 / flat);
        hi = mid + half;
        lo = mid - half;
    }
    if (app.vscale - 1.0).abs() > 1e-9 {
        // stretch around the middle of the visible range (stable from tick to tick, unlike the last
        // price), then pan only as far as needed to keep the latest close on screen
        let (mid, half) = ((hi + lo) / 2.0, (hi - lo) / 2.0 / app.vscale);
        hi = mid + half;
        lo = mid - half;
        if let Some(c) = vis.last().map(|b| b.c) {
            let margin = (hi - lo) * 0.05;
            let shift = if c > hi - margin { c - (hi - margin) } else if c < lo + margin { c - (lo + margin) } else { 0.0 };
            hi += shift;
            lo += shift;
        }
    }
    let subs = plot.height as f64 * 2.0;
    let sub = |p: f64| -> i64 { (((hi - p) / (hi - lo)) * subs).floor().clamp(-1.0, subs) as i64 };
    let buf = f.buffer_mut();

    // candles: two vertical sub-pixels per cell. The wick (│ ╵ ╷) sits at the centre of a cell, so
    // the body must be centred on that same cell: an odd number of whole cells (███), or an even
    // width made of a right half, whole cells and a left half (▐█▌). One candle per cell: a heavy
    // line for the body and a light one for the wick, both centred (┃ ╽ ╿ ╹ ╻ │ ╵ ╷).
    let width = if per <= 4 { per.saturating_sub(1) } else { (per as f64 * 0.7).round() as u16 }; // body width in cells
    let thin = width == 0;
    let even = width % 2 == 0;
    let span = if even { width + 1 } else { width }; // cells the body touches
    let wick_dx = span / 2;
    // tick volume under the price, in the bottom fifth (drawn first: price goes over it)
    if app.show[SHOW_VOLUME] {
        let rows = (plot.height / 5).max(2) as f64;
        let vmax = vis.iter().map(|b| b.v).fold(0.0, f64::max);
        const PART: [char; 8] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇'];
        for (i, b) in vis.iter().enumerate().filter(|_| vmax > 0.0) {
            let col = if b.c >= b.o { Color::Rgb(28, 84, 76) } else { Color::Rgb(104, 44, 48) };
            let eighths = ((b.v / vmax) * rows * 8.0).round().max(1.0) as u16;
            for x in (0..span.max(1)).map(|dx| plot.x + i as u16 * per + dx) {
                for k in 0..eighths.div_ceil(8) {
                    let y = plot.y + plot.height - 1 - k;
                    let left = eighths - k * 8;
                    if let Some(c) = buf.cell_mut((x, y)) {
                        c.set_char(if left >= 8 { '█' } else { PART[left as usize] }).set_fg(col);
                    }
                }
            }
        }
    }
    if app.style == ChartKind::Line {
        // closes joined by a braille line through each column's centre
        let mut d = draw::Dots::new(plot.width, plot.height);
        let pt = |i: usize, p: f64| (((i as u16 * per + wick_dx) * 2) as f64 + 0.5, (hi - p) / (hi - lo) * plot.height as f64 * 4.0);
        for (i, w) in vis.windows(2).enumerate() {
            d.line(pt(i, w[0].c), pt(i + 1, w[1].c));
        }
        if vis.len() == 1 {
            let (x, y) = pt(0, vis[0].c);
            d.dot(x as i64, y as i64);
        }
        for ((cx, cy), ch) in d.cells() {
            if let Some(c) = buf.cell_mut((plot.x + cx, plot.y + cy)) {
                c.set_char(ch).set_fg(Color::Rgb(90, 160, 255));
            }
        }
    }
    for (i, b) in vis.iter().enumerate().filter(|_| app.style == ChartKind::Bars) {
        // OHLC bar: the high-low line, the open as a tick to the left, the close to the right
        let x = plot.x + i as u16 * per + wick_dx;
        let col = if b.c >= b.o { UP } else { DOWN };
        let (wt, wb) = (sub(b.h), sub(b.l));
        let (ro, rc) = (sub(b.o).clamp(0, subs as i64 - 1) / 2, sub(b.c).clamp(0, subs as i64 - 1) / 2);
        for r in 0..plot.height {
            let (u, d) = ((r as i64 * 2) >= wt && (r as i64 * 2) <= wb, (r as i64 * 2 + 1) >= wt && (r as i64 * 2 + 1) <= wb);
            let (open, close) = (r as i64 == ro, r as i64 == rc);
            let y = plot.y + r;
            let ch = match (wick_dx, open, close, u, d) {
                (0, true, true, ..) => '┼',
                (0, true, false, ..) => '┤',
                (0, false, true, ..) => '├',
                (_, _, _, true, true) => '│',
                (_, _, _, true, false) => '╵',
                (_, _, _, false, true) => '╷',
                _ if open || close => '│',
                _ => continue,
            };
            if let Some(c) = buf.cell_mut((x, y)) {
                c.set_char(ch).set_fg(col);
            }
            // wide enough for ticks beside the line: open on the left, close on the right
            if wick_dx > 0 {
                for (hit, tx) in [(open, x - 1), (close, x + 1)] {
                    if let (true, Some(c)) = (hit, buf.cell_mut((tx, y))) {
                        c.set_char('─').set_fg(col);
                    }
                }
            }
        }
    }
    // candle volume: the body is 0 (a heavy line) to `2 * wick_dx + 1` cells wide by volume, measured
    // against the 90th percentile of the visible bars so one spike does not make the rest thin
    let by_volume = app.style == ChartKind::CandleVolume;
    let vref = {
        let mut v: Vec<f64> = vis.iter().map(|b| b.v).filter(|v| *v > 0.0).collect();
        v.sort_by(|a, b| a.total_cmp(b));
        v.get((v.len() * 9 / 10).min(v.len().saturating_sub(1))).copied().unwrap_or(0.0)
    };
    let widest = 2 * wick_dx + 1;
    for (i, b) in vis.iter().enumerate().filter(|_| matches!(app.style, ChartKind::Candles | ChartKind::HeikinAshi | ChartKind::CandleVolume)) {
        let col = if b.c >= b.o { UP } else { DOWN };
        // this candle's body: width in cells, and the cell it starts in (centred on the wick)
        let (thin, even, span, x) = if by_volume && vref > 0.0 {
            let w = ((b.v / vref).min(1.0) * widest as f64).round() as u16;
            let (ev, sp) = (w % 2 == 0, if w % 2 == 0 { w + 1 } else { w });
            (w == 0, ev, sp, plot.x + i as u16 * per + wick_dx - sp / 2)
        } else {
            (thin, even, span, plot.x + i as u16 * per)
        };
        let wick_dx = span / 2;
        let (wt, wb) = (sub(b.h), sub(b.l));
        let (bt, bb) = (sub(b.o.max(b.c)), sub(b.o.min(b.c)));
        let kind = |s: i64| if s >= bt && s <= bb { 2 } else if s >= wt && s <= wb { 1 } else { 0 };
        for r in 0..plot.height {
            let (u, d) = (kind(r as i64 * 2), kind(r as i64 * 2 + 1));
            let y = plot.y + r;
            let mut put = |dx: u16, ch: char| {
                if let Some(c) = buf.cell_mut((x + dx, y)) {
                    c.set_char(ch).set_fg(col);
                }
            };
            if thin {
                let ch = match (u, d) {
                    (2, 2) => '┃',
                    (1, 2) => '╽',
                    (2, 1) => '╿',
                    (2, 0) => '╹',
                    (0, 2) => '╻',
                    (1, 1) => '│',
                    (1, 0) => '╵',
                    (0, 1) => '╷',
                    _ => continue,
                };
                put(0, ch);
            } else if u == 2 || d == 2 {
                // where the wick meets the body a cell can't show both halves: fill it (same on
                // every body cell, so the body edge stays straight and the wick stays attached)
                let (whole, left, right) = match (u >= 1, d >= 1) {
                    (true, true) => ('█', '▌', '▐'),
                    (true, false) => ('▀', '▘', '▝'),
                    _ => ('▄', '▖', '▗'),
                };
                for dx in 0..span {
                    let edge = even && (dx == 0 || dx == span - 1);
                    put(dx, if !edge { whole } else if dx == 0 { right } else { left });
                }
            } else {
                let ch = match (u, d) {
                    (1, 1) => '│',
                    (1, 0) => '╵',
                    (0, 1) => '╷',
                    _ => continue,
                };
                put(wick_dx, ch);
            }
        }
    }
    // indicator overlays in empty cells
    for (_, s, col) in &ovs {
        for (i, v) in idx.iter().map(|&k| &s[k]).enumerate() {
            if !v.is_finite() {
                continue;
            }
            let sp = sub(*v);
            if sp < 0 || sp >= subs as i64 {
                continue;
            }
            let ch = if sp % 2 == 0 { '˙' } else { '.' };
            for dx in 0..per {
                if let Some(c) = buf.cell_mut((plot.x + i as u16 * per + dx, plot.y + (sp / 2) as u16)) {
                    if c.symbol() == " " {
                        c.set_char(ch).set_fg(*col);
                    }
                }
            }
        }
    }
    // drawings, and the one being placed, over the empty cells (the candles stay on top)
    let bstep = match TF_SECS[app.tf] {
        0 => vis.len().checked_sub(2).map(|i| vis[i + 1].t - vis[i].t).filter(|d| *d > 0).unwrap_or(7 * 86400),
        s => s,
    };
    let after = app.bars.get(end..).unwrap_or_default().iter().take(plot.width as usize).map(|b| b.t).collect();
    let geom = Geom { plot, per, cols: vis.to_vec(), lo, hi, step: bstep, wick_dx, after };
    let pen_at = app.pen.and_then(|p| p.at).filter(|&(x, y)| geom.contains(x, y));
    let (pen_lines, vlabels) = draw_drawings(buf, app, &geom, start, group, pen_at);
    let pen_pt = pen_at.and_then(|(x, y)| geom.point_any(x, y));
    // horizontal lines: price, positions (entry/SL/TP), pending orders
    let mut lines: Vec<PriceLine> = pen_lines;
    // index into `lines` → the position line it is, for dragging
    let mut grip_of: Vec<(usize, i64, Grip)> = vec![];
    for p in app.positions().iter().filter(|p| p["symbol"].as_str() == Some(&app.symbol)) {
        let buy = p["side"].as_str() == Some("BUY");
        let ticket = p["ticket"].as_i64().unwrap_or(0);
        let open = p["price_open"].as_f64().unwrap_or(0.0);
        grip_of.push((lines.len(), ticket, Grip::Entry));
        lines.push((open, Color::Blue, '─', format!("{} {}", if buy { "BUY" } else { "SELL" }, p["volume"])));
        let drag = app.sltp_drag.filter(|d| d.ticket == ticket);
        for (k, name, col, grip) in [("sl", "SL", DOWN, Grip::Sl), ("tp", "TP", UP, Grip::Tp)] {
            // a new SL/TP pulled out of the entry line takes the side it is on
            let pulled = drag.filter(|d| d.grip == Grip::Entry && usize::from((d.price > open) == buy) == usize::from(grip == Grip::Tp));
            let px = match drag.filter(|d| d.grip == grip).or(pulled) {
                Some(d) => d.price,
                None => p[k].as_f64().unwrap_or(0.0),
            };
            let tag = match app.pnl_at(p, px) {
                Some(v) => format!("{name} {}", app.money(v)),
                None => name.to_string(),
            };
            let moving = drag.is_some_and(|d| d.grip == grip) || pulled.is_some();
            grip_of.push((lines.len(), ticket, grip));
            lines.push((px, col, '╌', if moving { format!("{tag} · let go to review") } else { tag }));
        }
    }
    for o in app.orders().iter().filter(|o| o["symbol"].as_str() == Some(&app.symbol)) {
        lines.push((o["price"].as_f64().unwrap_or(0.0), Color::Yellow, '╌', o["order_type"].as_str().unwrap_or("").to_string()));
    }
    if let Some(b) = app.bars.last() {
        lines.push((b.c, Color::White, '┈', String::new()));
    }
    if app.show[SHOW_ASK] {
        if let Some(ask) = app.watch.iter().find(|w| w.name == app.symbol).map(|w| w.ask).filter(|a| *a > 0.0) {
            lines.push((ask, DOWN, '┈', String::new()));
        }
    }
    // time left on the newest candle (bar times are the server's clock)
    let countdown = app.server_off.filter(|_| app.show[SHOW_COUNTDOWN]).and_then(|off| {
        let b = app.bars.last()?;
        let left = bar_end(b.t, app.tf) - (crate::now() + off);
        (left > 0).then(|| fmt_left(left))
    });
    let mut countdown_row = None;
    // The price line must meet the last candle's body exactly where it is drawn. A body edge can
    // fall at the middle of a cell (▀ ▄) or at its border (a whole █, also where the wick joins
    // in), so place the line on that same half-row boundary (0 = top of the plot).
    let close_edge = |b: &Bar| -> i64 {
        let (wt, wb) = (sub(b.h), sub(b.l));
        let (bt, bb) = (sub(b.o.max(b.c)), sub(b.o.min(b.c)));
        let wick = |s: i64| s >= wt && s <= wb && !(s >= bt && s <= bb);
        if b.c >= b.o {
            // close is the top of the body
            if bt % 2 == 1 && !thin && wick(bt - 1) { bt - 1 } else { bt }
        } else if bb % 2 == 0 && !thin && wick(bb + 1) {
            bb + 2
        } else {
            bb + 1
        }
    };
    // the price line sits on the candle's edge; other chart types (and Heikin Ashi, whose close is
    // not the price) put it at the price itself
    let last_edge = if app.scroll == 0 && app.style == ChartKind::Candles { vis.last().map(close_edge) } else { None };
    let axis_x = plot.x + plot.width;
    let mut labelled = vec![];
    let mut bid_row = None;
    for (li, (px, col, ch, tag)) in lines.iter().enumerate() {
        if *px <= 0.0 || *px < lo || *px > hi {
            continue;
        }
        // half-row boundary of the line: odd = middle of a cell (┈ ─ ╌), even = a cell border,
        // drawn as dots on the bottom edge (⣀) of the cell above it (top edge ⠉ at the very top)
        let is_price = *ch == '┈' && *col == Color::White && tag.is_empty();
        let is_ask = *ch == '┈' && *col == DOWN && tag.is_empty();
        let edge = if is_price {
            last_edge.unwrap_or(sub(*px) | 1)
        } else {
            sub(*px) | 1
        };
        let (r, glyph) = if edge % 2 == 1 {
            ((edge / 2) as u16, *ch)
        } else if edge > 0 {
            ((edge / 2 - 1) as u16, '⣀')
        } else {
            (0, '⠉')
        };
        let r = plot.y + r.min(plot.height.saturating_sub(1));
        if is_price {
            bid_row = Some(r);
        }
        // the ask goes at its own price, so the gap to the bid is the real spread at this zoom;
        // a spread smaller than a row would only show as a made-up gap: one line for both then
        // (the axis still shows the ask price)
        let merged = is_ask && bid_row.is_some_and(|b| r >= b);
        for x in plot.x..axis_x {
            if merged {
                break;
            }
            if let Some(c) = buf.cell_mut((x, r)) {
                if c.symbol() == " " {
                    c.set_char(glyph).set_fg(*col);
                }
            }
        }
        if !tag.is_empty() {
            buf.set_string(plot.x + 1, r, format!(" {tag} "), Style::default().fg(Color::Black).bg(*col));
        }
        if let Some(&(_, ticket, grip)) = grip_of.iter().find(|g| g.0 == li) {
            app.grips.borrow_mut().push((r, ticket, grip));
        }
        // the ask's tag stays clear of the bid's and the countdown (both placed before it)
        let mut r = r;
        while is_ask && labelled.contains(&r) && r > plot.y {
            r -= 1;
        }
        buf.set_string(axis_x, r, format!(" {:<w$}", fmt_px(*px, app.digits), w = axis_w as usize - 1), Style::default().fg(Color::Black).bg(*col));
        labelled.push(r);
        if is_price && countdown.is_some() {
            // under the price, or above it on the last row
            let cr = if r + 1 < plot.y + plot.height { r + 1 } else { r.saturating_sub(1) };
            countdown_row = Some(cr);
            labelled.push(cr);
        }
    }
    // price axis
    let step = 3;
    for r in (0..plot.height).step_by(step) {
        let y = plot.y + r;
        if labelled.iter().any(|l| l.abs_diff(y) < 1) {
            continue;
        }
        let px = hi - ((r as f64 * 2.0 + 1.0) / subs) * (hi - lo);
        buf.set_string(axis_x, y, format!(" {}", fmt_px(px, app.digits)), Style::default().fg(DIM));
    }
    if let (Some(cr), Some(left)) = (countdown_row, &countdown) {
        buf.set_string(axis_x, cr, format!(" {:<w$}", left, w = axis_w as usize - 1), Style::default().fg(Color::Gray).bg(Color::Rgb(50, 54, 62)));
    }
    // ruler: from the locked point to the second point (or to the mouse while choosing it)
    let live_b = app.cross.filter(|_| app.ruler_b.is_none()).and_then(|(x, y)| geom.contains(x, y).then(|| geom.point_at(x, y)).flatten());
    if let (Some(a), Some(b)) = (app.ruler_a.filter(|_| app.cross_on), app.ruler_b.or(live_b)) {
        draw_ruler(buf, &geom, app, a, b, axis_x, axis_w);
    } else if let Some(a) = app.ruler_a.filter(|_| app.cross_on) {
        // locked point, mouse outside the chart: mark it
        let (x, y) = (geom.x_of(a.0), geom.y_of(a.1));
        buf.set_string(x, y, "✛", Style::default().fg(Color::White).add_modifier(Modifier::BOLD));
    }
    *app.geom.borrow_mut() = Some(geom);
    // crosshair: dotted lines through empty cells, price and time on the axes
    if let Some((cx, cy)) = app.cross.filter(|_| app.cross_on).filter(|&(x, y)| x >= plot.x && x < axis_x && y >= plot.y && y < plot.y + plot.height) {
        let cx = plot.x + (cx - plot.x) / per * per; // snap to the candle
        let ch_col = Color::Rgb(150, 150, 150);
        let empty = |c: &ratatui::buffer::Cell| (c.symbol() == " " || ((c.symbol() == "┈" || c.symbol() == "⣀") && c.fg == Color::White)) && c.bg == Color::Reset;
        for x in plot.x..axis_x {
            if let Some(c) = buf.cell_mut((x, cy)) {
                if empty(c) {
                    c.set_char('┄').set_fg(ch_col);
                }
            }
        }
        for y in plot.y..plot.y + plot.height {
            if let Some(c) = buf.cell_mut((cx, y)) {
                if empty(c) {
                    c.set_char('┆').set_fg(ch_col);
                }
            }
        }
        let g = Geom { plot, per, cols: vec![], lo, hi, step: 0, wick_dx: 0, after: vec![] };
        buf.set_string(axis_x, cy, format!(" {:<w$}", fmt_px(g.price_at(cy), app.digits), w = axis_w as usize - 1), Style::default().fg(Color::Black).bg(Color::Gray));
    }
    // time axis
    let ty = plot.y + plot.height;
    let daily = app.tf >= 6;
    // time of column i: a visible bar's, or past the newest bar (the empty margin on the right)
    // counted forward in bars, as TradingView does
    let step = TF_SECS[app.tf];
    let time_at = |i: usize| -> Option<i64> {
        match vis.get(i) {
            Some(b) => Some(b.t),
            None => vis.last().filter(|_| step > 0 && step < 7 * 86400).map(|b| b.t + (i + 1 - vis.len()) as i64 * step),
        }
    };
    // "┊MM-DD HH:MM" is 12 columns: spread the labels evenly from the left edge to the price
    // axis (about one per 18 columns), so the last one sits at the right end, not short of it
    const LW: u16 = 12;
    if plot.width >= LW {
        let room = plot.width - LW;
        let gaps = (room / 18).max(1);
        for k in 0..=gaps {
            let x = room * k / gaps;
            if let Some(t) = time_at((x / per) as usize).filter(|t| *t > 0) {
                let s = human::fmt_time(t);
                let label = if daily { s.get(..10) } else { s.get(5..) }.unwrap_or(&s).to_string();
                buf.set_string(plot.x + x, ty, format!("┊{label}"), Style::default().fg(DIM));
            }
        }
    }
    if let Some((cx, _)) = app.cross.filter(|_| app.cross_on).filter(|&(x, y)| x >= plot.x && x < axis_x && y >= plot.y && y < plot.y + plot.height) {
        let i = ((cx - plot.x) / per) as usize;
        if let Some(b) = vis.get(i) {
            let s = human::fmt_time(b.t);
            let label = if daily { s.get(..10) } else { s.get(5..16) }.unwrap_or(&s).to_string();
            let x = (plot.x + i as u16 * per).min((axis_x).saturating_sub(label.len() as u16 + 2));
            time_tag(buf, x, ty, &format!(" {label} "), Color::Gray, plot.x, axis_x);
        }
    }
    // vertical drawings' times, then the pen's point (price and time), on the axes
    let fmt_t = |t: i64| {
        let s = human::fmt_time(t);
        if daily { s.get(..10) } else { s.get(5..16) }.unwrap_or(&s).to_string()
    };
    for (x, t) in vlabels {
        let label = format!(" {} ", fmt_t(t));
        time_tag(buf, x.saturating_sub(label.len() as u16 / 2), ty, &label, PEN, plot.x, axis_x);
    }
    if let Some((x, y)) = pen_at {
        if let Some((t, px)) = pen_pt {
            buf.set_string(axis_x, y, format!(" {:<w$}", fmt_px(px, app.digits), w = axis_w as usize - 1), Style::default().fg(Color::Black).bg(PEN));
            let label = format!(" {} ", fmt_t(t));
            time_tag(buf, x.saturating_sub(label.len() as u16 / 2), ty, &label, PEN, plot.x, axis_x);
        }
        if let Some(c) = buf.cell_mut((x, y)) {
            c.set_char('●').set_fg(Color::White).set_bg(Color::Reset);
        }
    }
    (plot.width, per, idx)
}

/// When the bar opened at `t` closes (MN1: the first of the next month).
fn bar_end(t: i64, tf: usize) -> i64 {
    match TF_SECS[tf] {
        0 if TFS[tf] == "W1" => t + 7 * 86400,
        0 => {
            // civil date of t, then the 1st of the next month (Howard Hinnant's algorithm)
            let days = t.div_euclid(86400);
            let z = days + 719_468;
            let era = z.div_euclid(146_097);
            let doe = z - era * 146_097;
            let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
            let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
            let mp = (5 * doy + 2) / 153;
            let m = if mp < 10 { mp + 3 } else { mp - 9 };
            let y = yoe + era * 400 + i64::from(m <= 2);
            let (y, m) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            let (y2, m2) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
            let era = y2.div_euclid(400);
            let yoe = y2 - era * 400;
            let doy = (153 * m2 + 2) / 5;
            let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
            (era * 146_097 + doe - 719_468) * 86400
        }
        s => t + s,
    }
}

/// "04:59", "1:02:03", "2d 03:00"
fn fmt_left(s: i64) -> String {
    let (d, h, m, sec) = (s / 86400, s % 86400 / 3600, s % 3600 / 60, s % 60);
    if d > 0 {
        format!("{d}d {h:02}:{m:02}")
    } else if h > 0 {
        format!("{h}:{m:02}:{sec:02}")
    } else {
        format!("{m:02}:{sec:02}")
    }
}

/// A highlighted time on the time axis, kept between `left` and `right`. The dim date labels it
/// cuts through are blanked to its sides, so no half label ("┊11-2") is left next to it.
fn time_tag(buf: &mut ratatui::buffer::Buffer, x: u16, y: u16, label: &str, bg: Color, left: u16, right: u16) {
    let w = label.chars().count() as u16;
    let x = x.min(right.saturating_sub(w)).max(left);
    // a date label is "┊MM-DD HH:MM" in dim text: one cut on its right loses its start, so blank
    // up to the next label's ┊; one cut on its left keeps its ┊, so blank back to and with it
    let dim = |c: &ratatui::buffer::Cell| c.fg == DIM && c.bg == Color::Reset;
    let mut r = x + w;
    if buf.cell((r, y)).is_some_and(|c| dim(c) && c.symbol() != " " && c.symbol() != "┊") {
        while r < right && buf.cell((r, y)).is_some_and(|c| dim(c) && c.symbol() != "┊") {
            buf[(r, y)].set_char(' ');
            r += 1;
        }
    }
    let mut l = x;
    if l > left && buf.cell((l - 1, y)).is_some_and(|c| dim(c) && c.symbol() != " ") {
        while l > left && buf.cell((l - 1, y)).is_some_and(dim) {
            l -= 1;
            let start = buf[(l, y)].symbol() == "┊";
            buf[(l, y)].set_char(' ');
            if start {
                break;
            }
        }
    }
    buf.set_string(x, y, label, Style::default().fg(Color::Black).bg(bg));
}

/// Draw the symbol's drawings and the pen's preview. Returns the horizontal lines (for the price
/// axis labels, drawn with the other lines) and the vertical lines' (column, time) for the time
/// axis. Records which drawing each cell shows, for a right-click to remove it.
fn draw_drawings(buf: &mut ratatui::buffer::Buffer, app: &App, g: &Geom, start: usize, group: usize, pen_at: Option<(u16, u16)>) -> (Vec<PriceLine>, Vec<(u16, i64)>) {
    let plot = g.plot;
    let (lo, hi) = (g.lo, g.hi);
    let mut hlines = vec![];
    let mut vlabels = vec![];
    let mut drawn = app.drawn.borrow_mut();
    drawn.clear();
    if app.bars.is_empty() || hi <= lo {
        return (hlines, vlabels);
    }
    let step = g.step.max(1);
    let bars = &app.bars;
    // before the loaded history: count back with the bars' average spacing (it includes nights
    // and weekends, unlike the timeframe's length), so the estimate moves little when older bars
    // load
    let avg = if bars.len() > 1 { ((bars[bars.len() - 1].t - bars[0].t) as f64 / (bars.len() - 1) as f64).max(1.0) } else { step as f64 };
    // column of the candle holding time `t`, in cells from the plot's left edge (fractional,
    // and possibly off screen either side)
    let col_of = |t: i64| -> f64 {
        let k = bars.partition_point(|b| b.t <= t) as i64 - 1;
        let k = if k < 0 {
            -(bars[0].t.saturating_sub(t) as f64 / avg).ceil()
        } else if k as usize == bars.len() - 1 {
            k as f64 + (t.saturating_sub(bars[k as usize].t) / step) as f64
        } else if t >= bars[k as usize].t.saturating_add(step) {
            // in a gap (a weekend, a session break): a point placed in the empty margin before
            // that bar existed was meant for the next bar, so it stays there
            (k + 1) as f64
        } else {
            k as f64
        };
        (k - start as f64) / group as f64 * g.per as f64 + g.wick_dx as f64 + 0.5
    };
    let dot = |(t, p): draw::Pt| -> (f64, f64) { (col_of(t) * 2.0 - 0.5, (hi - p) / (hi - lo) * plot.height as f64 * 4.0 - 0.5) };
    let free = |s: &str| s == " " || s == "˙" || s == ".";
    let mut list: Vec<(usize, draw::Drawing)> = app.drawings.iter().cloned().enumerate().collect();
    if let (Some(pen), Some(pt)) = (app.pen, pen_at.and_then(|(x, y)| g.point_any(x, y))) {
        let d = match (pen.tool.points(), pen.first) {
            (2, Some(a)) => Some(draw::Drawing::new(pen.tool, a, Some(pt))),
            (2, None) if !pen.tool.sized() => None,
            _ => Some(draw::Drawing::new(pen.tool, pt, None)),
        };
        list.extend(d.map(|d| (usize::MAX, d)));
    }
    let right = plot.x + plot.width;
    for (k, d) in list {
        let col = match app.pick_target == Some(k) {
            true if app.moving => MOVING,
            true if app.alerting => ALERT,
            true => ERASE,
            false if d.alert.is_some() => ALERT,
            false => PEN,
        };
        match d.tool {
            Tool::HLine => {
                let p = d.a.1;
                if p < lo || p > hi {
                    continue;
                }
                let r = (((((hi - p) / (hi - lo)) * plot.height as f64 * 2.0).floor() as i64 | 1) / 2).clamp(0, plot.height as i64 - 1) as u16;
                for x in plot.x..right {
                    if let Some(c) = buf.cell_mut((x, plot.y + r)) {
                        if free(c.symbol()) {
                            c.set_char('─').set_fg(col);
                            drawn.insert((x, plot.y + r), k);
                        }
                    }
                }
                hlines.push((p, col, '─', if d.alert.is_some() { "🔔".into() } else { String::new() }));
            }
            Tool::VLine => {
                let cx = col_of(d.a.0).floor();
                if cx < 0.0 || cx >= plot.width as f64 {
                    continue;
                }
                let x = plot.x + cx as u16;
                for y in plot.y..plot.y + plot.height {
                    if let Some(c) = buf.cell_mut((x, y)) {
                        if free(c.symbol()) {
                            c.set_char('│').set_fg(col);
                            drawn.insert((x, y), k);
                        }
                    }
                }
                vlabels.push((x, d.a.0));
            }
            tool => {
                let mut dots = draw::Dots::new(plot.width, plot.height);
                let a = dot(d.a);
                draw::raster(&mut dots, tool, a, d.b.map(dot).unwrap_or(a));
                for ((cx, cy), ch) in dots.cells() {
                    let pos = (plot.x + cx, plot.y + cy);
                    let Some(c) = buf.cell_mut(pos) else { continue };
                    let old = c.symbol().chars().next().unwrap_or(' ') as u32;
                    let ch = if (0x2800..=0x28ff).contains(&old) { char::from_u32(old | ch as u32).unwrap_or(ch) } else if free(c.symbol()) { ch } else { continue };
                    c.set_char(ch).set_fg(col);
                    drawn.insert(pos, k);
                }
            }
        }
    }
    drawn.retain(|_, k| *k != usize::MAX);
    // the account's trades on this symbol, from the history: ▲ buy deals, ▼ sell deals, at the
    // deal's price (entries and exits alike, as MT5 marks them)
    if app.show[SHOW_TRADES] {
        for d in app.history.iter().filter(|d| d["symbol"].as_str() == Some(app.symbol.as_str())) {
            let (Some(t), Some(p)) = (d["time"].as_i64(), d["price"].as_f64().filter(|p| *p > 0.0 && *p >= lo && *p <= hi)) else { continue };
            let (ch, col) = match d["side"].as_str() {
                Some("BUY") => ('▲', BUY_ARROW),
                Some("SELL") => ('▼', DOWN),
                _ => continue,
            };
            let cx = col_of(t).floor();
            if cx < 0.0 || cx >= plot.width as f64 {
                continue;
            }
            let row = (((hi - p) / (hi - lo)) * plot.height as f64).floor().clamp(0.0, plot.height as f64 - 1.0) as u16;
            if let Some(c) = buf.cell_mut((plot.x + cx as u16, plot.y + row)) {
                c.set_char(ch).set_fg(col).set_bg(Color::Reset);
            }
        }
    }
    (hlines, vlabels)
}

/// "2d 3h", "45m"
fn fmt_span(secs: i64) -> String {
    let s = secs.abs();
    let (d, h, m) = (s / 86400, s % 86400 / 3600, s % 3600 / 60);
    match (d, h, m) {
        (0, 0, m) => format!("{m}m"),
        (0, h, 0) => format!("{h}h"),
        (0, h, m) => format!("{h}h {m}m"),
        (d, 0, _) => format!("{d}d"),
        (d, h, _) => format!("{d}d {h}h"),
    }
}

fn draw_ruler(buf: &mut ratatui::buffer::Buffer, g: &Geom, app: &App, a: (i64, f64), b: (i64, f64), axis_x: u16, axis_w: u16) {
    let up = b.1 >= a.1;
    let (fg, tint) = if up { (Color::Rgb(41, 98, 255), Color::Rgb(22, 38, 78)) } else { (DOWN, Color::Rgb(72, 26, 28)) };
    let (xa, ya, xb, yb) = (g.x_of(a.0), g.y_of(a.1), g.x_of(b.0), g.y_of(b.1));
    let (x0, x1) = (xa.min(xb), xa.max(xb) + g.per.saturating_sub(1).max(1) - 1);
    let (y0, y1) = (ya.min(yb), ya.max(yb));
    for y in y0..=y1 {
        for x in x0..=x1.min(axis_x - 1) {
            if let Some(c) = buf.cell_mut((x, y)) {
                c.set_bg(tint);
            }
        }
    }
    // the measured move
    let d = b.1 - a.1;
    let pct = if a.1 != 0.0 { d / a.1 * 100.0 } else { 0.0 };
    let pts = (d * 10f64.powi(app.digits as i32)).round() as i64;
    let (ia, ib) = (app.bars.partition_point(|x| x.t < a.0), app.bars.partition_point(|x| x.t < b.0));
    let bars = ib as i64 - ia as i64;
    let l1 = format!(" {}{}  ({:+.2}%)  {:+} pts ", if d >= 0.0 { "+" } else { "" }, fmt_px(d, app.digits), pct, pts);
    let l2 = format!(" {} bar{}  {} ", bars, if bars.abs() == 1 { "" } else { "s" }, fmt_span(b.0 - a.0));
    let w = l1.chars().count().max(l2.chars().count()) as u16;
    let lx = xb.min(axis_x.saturating_sub(w)).max(g.plot.x);
    let ly = if up { yb.saturating_sub(2).max(g.plot.y) } else { (yb + 1).min(g.plot.y + g.plot.height - 2) };
    let st = Style::default().fg(Color::White).bg(fg).add_modifier(Modifier::BOLD);
    buf.set_string(lx, ly, format!("{l1:<w$}", w = w as usize), st);
    buf.set_string(lx, ly + 1, format!("{l2:<w$}", w = w as usize), st);
    // both ends on the price axis
    for (p, y) in [(a.1, ya), (b.1, yb)] {
        buf.set_string(axis_x, y, format!(" {:<w$}", fmt_px(p, app.digits), w = axis_w as usize - 1), Style::default().fg(Color::White).bg(fg));
    }
}

fn draw_osc(f: &mut Frame, area: Rect, app: &App, plot_w: u16, per: u16, vis: Vec<usize>) {
    let closes: Vec<f64> = app.bars.iter().map(|b| b.c).collect();
    let (title, series, bounds, levels): (&str, Vec<(Vec<f64>, Color)>, Option<(f64, f64)>, Vec<f64>) = match app.osc {
        Osc::Rsi => ("RSI 14", vec![(ta::rsi(&closes, 14), Color::Magenta)], Some((0.0, 100.0)), vec![30.0, 70.0]),
        Osc::Macd => {
            let (l, s, h) = ta::macd(&closes, 12, 26, 9);
            ("MACD 12 26 9", vec![(h, DIM), (l, Color::Cyan), (s, Color::Yellow)], None, vec![0.0])
        }
        Osc::Atr => {
            let (h, l): (Vec<f64>, Vec<f64>) = app.bars.iter().map(|b| (b.h, b.l)).unzip();
            ("ATR 14", vec![(ta::atr(&h, &l, &closes, 14), Color::Yellow)], None, vec![])
        }
        Osc::None => return,
    };
    let block = Block::bordered().title(Span::styled(format!(" {title} "), Style::default().fg(Color::Cyan))).border_style(Style::default().fg(DIM));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if vis.is_empty() || inner.height < 2 {
        return;
    }
    let per = per.max(1) as f64;
    let (mut lo, mut hi) = bounds.unwrap_or((f64::MAX, f64::MIN));
    if bounds.is_none() {
        for (s, _) in &series {
            for v in vis.iter().map(|&k| &s[k]) {
                if v.is_finite() {
                    lo = lo.min(*v);
                    hi = hi.max(*v);
                }
            }
        }
        if lo > hi {
            return;
        }
        if hi - lo < 1e-12 {
            hi = lo + 1.0;
        }
    }
    let w = plot_w.min(inner.width) as f64;
    let canvas_area = Rect { width: plot_w.min(inner.width), ..inner };
    let macd_hist = app.osc == Osc::Macd;
    let canvas = Canvas::default().marker(Marker::Braille).x_bounds([0.0, w]).y_bounds([lo, hi]).paint(|ctx| {
        for lv in &levels {
            ctx.draw(&CLine { x1: 0.0, y1: *lv, x2: w, y2: *lv, color: Color::Rgb(60, 60, 60) });
        }
        for (k, (s, col)) in series.iter().enumerate() {
            let pts: Vec<(f64, f64)> = vis.iter().map(|&k| &s[k]).enumerate().filter(|(_, v)| v.is_finite()).map(|(i, v)| (i as f64 * per + per / 2.0, *v)).collect();
            if macd_hist && k == 0 {
                for (x, y) in &pts {
                    ctx.draw(&CLine { x1: *x, y1: 0.0, x2: *x, y2: *y, color: if *y >= 0.0 { UP } else { DOWN } });
                }
                continue;
            }
            for pair in pts.windows(2) {
                ctx.draw(&CLine { x1: pair[0].0, y1: pair[0].1, x2: pair[1].0, y2: pair[1].1, color: *col });
            }
        }
    });
    f.render_widget(canvas, canvas_area);
    let ax = inner.x + plot_w.min(inner.width);
    let last = series.iter().rev().find_map(|(s, _)| vis.last().and_then(|&k| s.get(k)).copied()).filter(|v| v.is_finite());
    let buf = f.buffer_mut();
    buf.set_string(ax, inner.y, format!(" {hi:.2}"), Style::default().fg(DIM));
    buf.set_string(ax, inner.y + inner.height - 1, format!(" {lo:.2}"), Style::default().fg(DIM));
    if let Some(v) = last {
        buf.set_string(ax, inner.y + inner.height / 2, format!(" {v:.2}"), Style::default().fg(Color::White));
    }
}

fn draw_bottom(f: &mut Frame, area: Rect, app: &mut App) {
    let pos = app.positions();
    let ord = app.orders();
    let n_run = app.active_eas().len();
    let tabs = [format!("Positions ({})", pos.len()), format!("Orders ({})", ord.len()), "History 30d".to_string(), if app.eas.is_empty() { "EA".to_string() } else { format!("EA ({n_run}/{})", app.eas.len()) }];
    let mut title = vec![Span::raw(" ")];
    let mut x = area.x + 2;
    for (i, t) in tabs.iter().enumerate() {
        let st = if i == app.tab { Style::default().fg(Color::Black).bg(Color::Cyan) } else { Style::default().fg(DIM) };
        let span = Span::styled(format!(" {t} "), st);
        let w = span.width() as u16;
        if x + w < area.right() {
            app.hits.borrow_mut().push((Rect { x, y: area.y, width: w, height: 1 }, Hit::Tab(i)));
        }
        x += w + 1;
        title.push(span);
        title.push(Span::raw(" "));
    }
    title.push(Span::styled(" h: switch ", Style::default().fg(DIM)));
    let block = Block::bordered().title(Line::from(title)).border_style(focus_style(app, Focus::Bottom));
    let money = |v: &Value| {
        let x = v.as_f64().unwrap_or(0.0);
        Cell::from(Span::styled(format!("{x:+.2}"), Style::default().fg(if x > 0.0 { UP } else if x < 0.0 { DOWN } else { Color::Reset })))
    };
    let px = |v: &Value, d: u32| {
        let x = v.as_f64().unwrap_or(0.0);
        if x == 0.0 { "-".to_string() } else { fmt_px(x, d) }
    };
    let ea_tix = app.ea_tickets();
    if app.tab == 3 {
        return draw_ea_tab(f, area, app, block);
    }
    let (header, rows, widths): (Vec<&str>, Vec<Row>, Vec<Constraint>) = match app.tab {
        0 => (
            vec!["TICKET", "SYMBOL", "SIDE", "LOTS", "OPEN", "NOW", "SL", "TP", "PROFIT"],
            pos.iter()
                .map(|p| {
                    let d = p["digits"].as_u64().unwrap_or(2) as u32;
                    let tk = p["ticket"].as_i64().unwrap_or(0);
                    let ticket = if ea_tix.contains(&tk) {
                        Line::from(vec![Span::raw(tk.to_string()), Span::styled(" EA", Style::default().fg(Color::Rgb(130, 170, 255)).add_modifier(Modifier::BOLD))])
                    } else {
                        Line::from(tk.to_string())
                    };
                    Row::new(vec![
                        Cell::from(ticket),
                        Cell::from(p["symbol"].as_str().unwrap_or("").to_string()),
                        Cell::from(Span::styled(p["side"].as_str().unwrap_or("").to_string(), Style::default().fg(if p["side"] == "BUY" { UP } else { DOWN }))),
                        Cell::from(p["volume"].to_string()),
                        Cell::from(px(&p["price_open"], d)),
                        Cell::from(px(&p["price_current"], d)),
                        Cell::from(px(&p["sl"], d)),
                        Cell::from(px(&p["tp"], d)),
                        money(&p["profit"]),
                    ])
                })
                .collect(),
            vec![Constraint::Length(15), Constraint::Length(10), Constraint::Length(5), Constraint::Length(6), Constraint::Length(11), Constraint::Length(11), Constraint::Length(11), Constraint::Length(11), Constraint::Length(10)],
        ),
        1 => (
            vec!["TICKET", "SYMBOL", "TYPE", "LOTS", "PRICE", "SL", "TP", "PLACED"],
            ord.iter()
                .map(|o| {
                    let d = o["digits"].as_u64().unwrap_or(2) as u32;
                    Row::new(vec![
                        Cell::from(o["ticket"].to_string()),
                        Cell::from(o["symbol"].as_str().unwrap_or("").to_string()),
                        Cell::from(o["order_type"].as_str().unwrap_or("").to_string()),
                        Cell::from(o["volume_current"].to_string()),
                        Cell::from(px(&o["price"], d)),
                        Cell::from(px(&o["sl"], d)),
                        Cell::from(px(&o["tp"], d)),
                        Cell::from(human::fmt_time(o["time_setup"].as_i64().unwrap_or(0))),
                    ])
                })
                .collect(),
            vec![Constraint::Length(12), Constraint::Length(10), Constraint::Length(11), Constraint::Length(6), Constraint::Length(11), Constraint::Length(11), Constraint::Length(11), Constraint::Length(17)],
        ),
        _ => (
            vec!["TIME", "SYMBOL", "TYPE", "ENTRY", "LOTS", "PRICE", "PROFIT", "COMMENT"],
            app.history
                .iter()
                .map(|d| {
                    let entry = match d["entry"].as_i64().unwrap_or(-1) {
                        0 => "in",
                        1 => "out",
                        2 => "inout",
                        3 => "out_by",
                        _ => "",
                    };
                    let trade = !d["symbol"].as_str().unwrap_or("").is_empty();
                    Row::new(vec![
                        Cell::from(Span::styled(human::fmt_time(d["time"].as_i64().unwrap_or(0)), Style::default().fg(DIM))),
                        Cell::from(d["symbol"].as_str().unwrap_or("").to_string()),
                        Cell::from(d["side"].as_str().unwrap_or("").to_string()),
                        Cell::from(if trade { entry } else { "" }),
                        Cell::from(if trade { d["volume"].to_string() } else { String::new() }),
                        Cell::from(if trade { d["price"].to_string() } else { String::new() }),
                        money(&d["profit"]),
                        Cell::from(Span::styled(d["comment"].as_str().unwrap_or("").to_string(), Style::default().fg(DIM))),
                    ])
                })
                .collect(),
            vec![Constraint::Length(17), Constraint::Length(10), Constraint::Length(8), Constraint::Length(6), Constraint::Length(6), Constraint::Length(10), Constraint::Length(10), Constraint::Min(10)],
        ),
    };
    let empty = rows.is_empty();
    let t = Table::new(rows, widths)
        .header(Row::new(header).style(Style::default().fg(DIM)))
        .block(block)
        .row_highlight_style(if app.focus == Focus::Bottom { Style::default().bg(Color::Rgb(40, 44, 52)) } else { Style::default() });
    f.render_stateful_widget(t, area, &mut app.bottom_state);
    let body = Rect { x: area.x + 1, y: area.y + 2, width: area.width.saturating_sub(2), height: area.height.saturating_sub(3) };
    app.hits.borrow_mut().push((body, Hit::Bottom { offset: app.bottom_state.offset() }));
    if empty && area.height > 3 {
        let r = Rect { x: area.x + 2, y: area.y + 2, width: area.width.saturating_sub(4), height: 1 };
        f.render_widget(Paragraph::new(Span::styled("(none)", Style::default().fg(DIM))), r);
    }
}

/// EA tab: one row per EA, then the selected EA's log (newest at the bottom).
fn draw_ea_tab(f: &mut Frame, area: Rect, app: &mut App, block: Block) {
    let inner = block.inner(area);
    f.render_widget(block, area);
    if app.eas.is_empty() {
        f.render_widget(Paragraph::new(Span::styled("no EA on this account — mt5 ea start threecandle --lots 0.01 [--dry-run]", Style::default().fg(DIM))), inner);
        return;
    }
    let blue = Color::Rgb(130, 170, 255);
    let rows: Vec<Row> = app
        .eas
        .iter()
        .map(|e| {
            let (set, st) = (&e["settings"], &e["state"]);
            let running = e["running"].as_bool() == Some(true);
            let (status, col) = if !running {
                ("stopped", DIM)
            } else if st["locked"].as_bool() == Some(true) {
                ("daily lock", Color::Yellow)
            } else if st["pause_until"].as_i64().unwrap_or(0) > std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64) {
                ("paused", DOWN)
            } else {
                ("running", UP)
            };
            let (mode, mcol) = if set["dry_run"].as_bool() == Some(true) { ("dry run", Color::Yellow) } else if set["live"].as_bool() == Some(true) { ("REAL", DOWN) } else { ("demo", Color::Reset) };
            let profit = st["profit"].as_f64().unwrap_or(0.0);
            let last = e.pointer("/live/last_decision").and_then(Value::as_str).or(st["last_decision"].as_str()).unwrap_or("-");
            Row::new(vec![
                Cell::from(Span::styled(e["id"].as_str().unwrap_or("").to_string(), Style::default().fg(blue))),
                Cell::from(Span::styled(status, Style::default().fg(col))),
                Cell::from(Span::styled(mode, Style::default().fg(mcol))),
                Cell::from(set["symbol"].as_str().unwrap_or("").to_string()),
                Cell::from(set["lots"].to_string()),
                Cell::from(st["ticket"].as_i64().map(|t| format!("#{t}")).unwrap_or_else(|| "-".into())),
                Cell::from(format!("{} ({} won)", st["trades"].as_i64().unwrap_or(0), st["wins"].as_i64().unwrap_or(0))),
                Cell::from(Span::styled(app.money(profit), Style::default().fg(if profit > 0.0 { UP } else if profit < 0.0 { DOWN } else { Color::Reset }))),
                Cell::from(last.to_string()),
            ])
        })
        .collect();
    let table_h = (app.eas.len() as u16 + 1).min(inner.height);
    let [top, gap, bottom] = Layout::vertical([Constraint::Length(table_h), Constraint::Length(1), Constraint::Min(0)]).areas(inner);
    let _ = gap;
    let widths = [Constraint::Length(22), Constraint::Length(11), Constraint::Length(8), Constraint::Length(10), Constraint::Length(5), Constraint::Length(13), Constraint::Length(12), Constraint::Length(12), Constraint::Min(20)];
    let t = Table::new(rows, widths)
        .header(Row::new(vec!["EA", "STATUS", "MODE", "SYMBOL", "LOTS", "TRADE", "TRADES", "PROFIT", "LAST DECISION"]).style(Style::default().fg(DIM)))
        .row_highlight_style(if app.focus == Focus::Bottom { Style::default().bg(Color::Rgb(40, 44, 52)) } else { Style::default() });
    f.render_stateful_widget(t, top, &mut app.bottom_state);
    let body = Rect { x: top.x, y: top.y + 1, width: top.width, height: top.height.saturating_sub(1) };
    app.hits.borrow_mut().push((body, Hit::Bottom { offset: app.bottom_state.offset() }));
    if bottom.height == 0 {
        return;
    }
    let lines: Vec<&str> = app.ea_log.lines().collect();
    let shown = &lines[lines.len().saturating_sub(bottom.height as usize)..];
    let text: Vec<Line> = shown
        .iter()
        .map(|l| {
            let (ts, msg) = l.split_once("UTC  ").map(|(a, b)| (format!("{a}UTC "), b)).unwrap_or((String::new(), l));
            let col = if msg.contains("DRY RUN") || msg.starts_with("paused") || msg.contains("lock") {
                Color::Yellow
            } else if msg.contains("error") || msg.contains("rejected") || msg.contains("failed") {
                DOWN
            } else if msg.ends_with(": signal") || msg.starts_with("BUY ") || msg.starts_with("SELL ") || msg.starts_with("closed #") || msg.starts_with("trailing #") {
                blue
            } else {
                Color::Reset
            };
            Line::from(vec![Span::styled(ts, Style::default().fg(DIM)), Span::styled(msg.to_string(), Style::default().fg(col))])
        })
        .collect();
    f.render_widget(Paragraph::new(text), bottom);
}

fn draw_footer(f: &mut Frame, area: Rect, app: &App) {
    let fresh_error = app.status.as_ref().is_some_and(|(_, err, at)| *err && at.elapsed() < Duration::from_secs(10));
    if app.moving && !fresh_error {
        let key = |k: &str| Span::styled(format!(" {k} "), Style::default().fg(Color::Black).bg(DIM));
        let mut spans = vec![Span::styled(" ✥ Move ", Style::default().fg(Color::Black).bg(MOVING).add_modifier(Modifier::BOLD)), Span::raw("  ")];
        if app.grab.is_some() {
            spans.extend([key("move the mouse"), Span::raw(" or "), key("←→↑↓"), Span::raw(" (⇧ ×5)  then "), key("click"), Span::raw(" / "), key("Enter"), Span::raw(" put down  "), key("Esc"), Span::raw(" put back")]);
        } else {
            spans.extend([key("click"), Span::raw(" a drawing (yellow under the mouse) or drag it, or "), key("←→"), Span::raw(" pick "), key("Enter"), Span::raw(" take  "), key("u"), Span::raw(" undo  "), key("Esc"), Span::raw(" done")]);
        }
        f.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }
    if app.erasing && app.alerting && !fresh_error {
        let key = |k: &str| Span::styled(format!(" {k} "), Style::default().fg(Color::Black).bg(DIM));
        let spans = vec![
            Span::styled(" 🔔 Alert ", Style::default().fg(Color::Black).bg(ALERT).add_modifier(Modifier::BOLD)),
            Span::raw("  "),
            key("click"),
            Span::raw(" a horizontal or trend line to arm / disarm (notifies once when the price crosses it)  or  "),
            key("←→"),
            Span::raw(" pick "),
            key("Enter"),
            Span::raw("  "),
            key("Esc"),
            Span::raw(" done"),
        ];
        f.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }
    if app.erasing && !fresh_error {
        let key = |k: &str| Span::styled(format!(" {k} "), Style::default().fg(Color::Black).bg(DIM));
        let spans = vec![
            Span::styled(" ⌫ Eraser ", Style::default().fg(Color::Black).bg(ERASE).add_modifier(Modifier::BOLD)),
            Span::raw("  "),
            key("click"),
            Span::raw(" a drawing (red under the mouse)  or  "),
            key("←→"),
            Span::raw(" pick "),
            key("Enter"),
            Span::raw(" erase  "),
            key("u"),
            Span::raw(" undo  "),
            key("Esc"),
            Span::raw(" done"),
        ];
        f.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }
    if let Some(p) = app.pen.filter(|_| !fresh_error) {
        let what = match (p.tool.points(), p.first) {
            _ if p.tool.sized() && p.first.is_none() => "centre",
            _ if p.tool.sized() => "size (the centre again: standard size)",
            (2, None) => "first point",
            (2, Some(_)) => "second point",
            _ => "where it goes",
        };
        let key = |k: &str| Span::styled(format!(" {k} "), Style::default().fg(Color::Black).bg(DIM));
        let spans = vec![
            Span::styled(format!(" ✎ {} ", p.tool.name()), Style::default().fg(Color::Black).bg(PEN).add_modifier(Modifier::BOLD)),
            Span::raw(format!("  {what}:  ")),
            key("click"),
            Span::raw("  or  "),
            key("←→↑↓"),
            Span::raw(" move (⇧ ×5)  "),
            key("Enter"),
            Span::raw(" place  "),
            key("Esc"),
            Span::raw(" cancel"),
        ];
        f.render_widget(Paragraph::new(Line::from(spans)), area);
        return;
    }
    if let Some((s, err, at)) = &app.status {
        if at.elapsed() < Duration::from_secs(if *err { 30 } else { 10 }) {
            f.render_widget(Paragraph::new(Span::styled(format!(" {s}"), Style::default().fg(if *err { DOWN } else { UP }))), area);
            return;
        }
    }
    let mut spans = vec![];
    let keys: [(&str, &str); 17] = [
        ("b/s", "buy/sell"),
        ("1-9", "timeframe"),
        ("a", "accounts"),
        (",", "settings"),
        ("e", "SL/TP"),
        ("c", "close sel"),
        ("C/P/L", "close all/win/lose"),
        ("[ ]", "lots"),
        ("⇧←→ or +-", "bars"),
        ("↑↓", "height"),
        ("←→", "scroll"),
        ("x", "crosshair · click: measure"),
        ("d", "draw"),
        ("Home", "reset view"),
        ("Tab", "focus"),
        ("r", "reload"),
        ("q", "quit"),
    ];
    for (k, d) in keys {
        spans.push(Span::styled(format!(" {k} "), Style::default().fg(Color::Black).bg(DIM)));
        spans.push(Span::raw(format!(" {d}  ")));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// After the server accepted a trade request: check that what happened is what was asked
/// (filled volume, fill vs quote, the position on the server, its SL/TP) and say so either way.
async fn verify(c: &Creds, argv: &[String], desc: &str, v: &Value) -> (String, bool) {
    let f = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    let flag = |name: &str| argv.iter().position(|a| a == name).and_then(|i| argv.get(i + 1)).and_then(|x| x.parse::<f64>().ok());
    let positions = || async {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        daemon::run_json(c, args(&["positions"]), false).await.ok().and_then(|(v, _)| v.into_iter().next()).and_then(|v| v.as_array().cloned())
    };
    let near = |a: f64, b: f64| (a - b).abs() < 1e-6 * a.abs().max(1.0);
    match argv.first().map(String::as_str) {
        Some(side @ ("buy" | "sell")) => {
            let want = argv.get(2).and_then(|x| x.parse::<f64>().ok()).unwrap_or(0.0);
            let (vol, px) = (f("volume"), f("price"));
            let quote = if side == "buy" { f("ask") } else { f("bid") };
            let slip = if quote > 0.0 { (px - quote) * if side == "buy" { 1.0 } else { -1.0 } } else { 0.0 };
            let order = v.get("order").and_then(Value::as_i64).unwrap_or(0);
            let mut msg = format!("✓ {desc} filled @ {px}");
            let mut ok = true;
            if quote > 0.0 && slip.abs() > 1e-9 {
                msg.push_str(&format!(" (quote {quote}, {} {:.3})", if slip > 0.0 { "worse by" } else { "better by" }, slip.abs()));
            }
            if vol > 0.0 && !near(vol, want) {
                msg = format!("⚠ {desc}: PARTIAL fill {vol} of {want} @ {px}");
                ok = false;
            }
            match positions().await {
                Some(list) => match list.iter().find(|p| p["ticket"].as_i64() == Some(order)) {
                    Some(p) => {
                        let pv = p["volume"].as_f64().unwrap_or(0.0);
                        if !near(pv, want) {
                            msg = format!("⚠ {desc}: position #{order} has {pv} lots, asked {want}");
                            ok = false;
                        } else if ok {
                            msg.push_str(&format!(" — position #{order} confirmed"));
                        }
                    }
                    None if order > 0 => {
                        msg = format!("⚠ {desc}: accepted (order #{order}) but no such position on the server — check Positions");
                        ok = false;
                    }
                    None => {}
                },
                None => msg.push_str(" — could not re-read positions"),
            }
            (msg, ok)
        }
        Some("modify") => {
            let t = argv.get(1).and_then(|x| x.parse::<i64>().ok()).unwrap_or(0);
            let (sl, tp) = (flag("--sl"), flag("--tp")); // None = left as it was
            match positions().await.and_then(|l| l.into_iter().find(|p| p["ticket"].as_i64() == Some(t))) {
                Some(p) => {
                    let d = p["digits"].as_u64().unwrap_or(3) as i32;
                    let tol = 0.5 * 10f64.powi(-d);
                    let (ssl, stp) = (p["sl"].as_f64().unwrap_or(0.0), p["tp"].as_f64().unwrap_or(0.0));
                    let mut bad = vec![];
                    if let Some(sl) = sl.filter(|sl| (ssl - sl).abs() > tol) {
                        bad.push(format!("SL is {ssl} on the server, asked {sl}"));
                    }
                    if let Some(tp) = tp.filter(|tp| (stp - tp).abs() > tol) {
                        bad.push(format!("TP is {stp} on the server, asked {tp}"));
                    }
                    if bad.is_empty() {
                        (format!("✓ {desc} — server shows SL {ssl} TP {stp}"), true)
                    } else {
                        (format!("⚠ {desc}: {}", bad.join(", ")), false)
                    }
                }
                None => (format!("⚠ {desc}: position #{t} not found after the change"), false),
            }
        }
        Some("close") if argv.get(1).is_some_and(|x| x.parse::<i64>().is_ok()) => {
            let t = argv[1].parse::<i64>().unwrap_or(0);
            let px = f("price");
            match positions().await {
                Some(l) if l.iter().any(|p| p["ticket"].as_i64() == Some(t)) => (format!("⚠ {desc}: accepted @ {px} but #{t} is still open"), false),
                Some(_) => (format!("✓ {desc} closed @ {px}"), true),
                None => (format!("⚠ {desc} accepted @ {px} — could not re-read positions to confirm"), false),
            }
        }
        _ => {
            let name = v.get("retcode_name").and_then(Value::as_str).unwrap_or("done");
            (format!("✓ {desc}: {name}"), true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{bar_end, fmt_left};

    #[test]
    fn candle_close_times() {
        // H1 bar at 2026-12-01 10:00 closes at 11:00
        assert_eq!(bar_end(1_796_119_200, 4), 1_796_119_200 + 3600);
        // MN1: 2026-12-01 → 2027-01-01, 2027-02-01 → 2027-03-01, 2028-02-01 → 2028-03-01 (leap)
        assert_eq!(bar_end(1_796_083_200, 8), 1_798_761_600);
        assert_eq!(bar_end(1_801_440_000, 8), 1_803_859_200);
        assert_eq!(bar_end(1_832_976_000, 8), 1_835_481_600);
        // W1
        assert_eq!(bar_end(1_796_083_200, 7), 1_796_083_200 + 7 * 86400);
        assert_eq!(fmt_left(299), "04:59");
        assert_eq!(fmt_left(3723), "1:02:03");
        assert_eq!(fmt_left(2 * 86400 + 3 * 3600), "2d 03:00");
    }
}

//! `mt5` — MetaTrader 5 from the shell.
//!
//! In a terminal, results are tables; piped (scripts, AI agents) or with `--json`, every command
//! prints one JSON document (streams: one JSON object per line). Errors are `{"error": ...}` with
//! exit 1; a rejected order exits 2.
//!
//! Accounts are saved once with `mt5 login <name>`; like the MT5 terminal, a background session
//! (`mt5 daemon`) stays logged in and later commands reuse it.

mod accounts;
mod agent;
mod alerts;
mod daemon;
mod draw;
mod ea;
mod guard;
mod home;
mod human;
mod mcp;
mod ta;
mod tui;
mod update;

use std::future::Future;
use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use mt5_client::{discovery, Client, Event, Timeframe, TradeOutcome};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;

#[derive(Parser, Clone)]
#[command(name = "mt5", version = update::version(), about = "MetaTrader 5 without the terminal. Tables for people, JSON for scripts and AI agents.", after_help = "Also: --pretty, --no-daemon (log in for one command), --env-file, --server/--login/--password (MT5_* env).\nAI agents: `mt5 reference` is every command on one page.")]
pub struct Cli {
    /// Saved account to use (see `mt5 accounts`); default: the one set with `mt5 use`
    #[arg(short = 'a', long, env = "MT5_ACCOUNT", hide_env_values = true, global = true)]
    account: Option<String>,
    /// Trade server name (e.g. Exness-MT5Trial8) or web-terminal host
    #[arg(long, env = "MT5_SERVER", hide_env_values = true, global = true, hide = true)]
    server: Option<String>,
    /// Account number (login)
    #[arg(long, env = "MT5_LOGIN", hide_env_values = true, global = true, hide = true)]
    login: Option<u64>,
    /// Prefer `mt5 login` or MT5_PASSWORD over this flag (shell history)
    #[arg(long, env = "MT5_PASSWORD", hide_env_values = true, global = true, hide = true)]
    password: Option<String>,
    /// Env file with MT5_* keys instead of a saved account
    #[arg(long, global = true, hide = true)]
    env_file: Option<String>,
    /// Allow orders on a REAL (non-demo) account
    #[arg(long, env = "MT5_ALLOW_LIVE", global = true)]
    live: bool,
    /// Log in for this one command instead of using the background session
    #[arg(long, env = "MT5_NO_DAEMON", global = true, hide = true)]
    no_daemon: bool,
    /// JSON output even in a terminal
    #[arg(long, global = true)]
    json: bool,
    /// Pretty-printed JSON
    #[arg(long, global = true, hide = true)]
    pretty: bool,
    /// No command: open the trading screen (or the add-account wizard the first time)
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand, Clone)]
pub enum Cmd {
    // ---------------------------------------------------------------- accounts
    /// Save an account under a name (asks for the password, checks it once)
    Login {
        name: String,
        /// Read the password from stdin instead of prompting
        #[arg(long)]
        password_stdin: bool,
    },
    /// Saved accounts: list (default), rename, relogin, delete, use
    Accounts {
        #[command(subcommand)]
        action: Option<AccountsCmd>,
    },
    /// Make a saved account the default
    Use { name: String },
    /// End an account's session (`--forget` also deletes the saved password)
    Logout {
        name: Option<String>,
        #[arg(long)]
        forget: bool,
    },
    /// Balance, currency, leverage, demo/real
    Account,
    /// Balance, equity, floating P/L, open positions and pending orders
    #[command(visible_alias = "balance")]
    Summary,

    // ---------------------------------------------------------------- market
    /// List symbols
    Symbols {
        /// Case-insensitive substring filter on name/path
        #[arg(long)]
        filter: Option<String>,
    },
    /// One symbol: contract size, volume limits, tick size, what a tick / point is worth in the
    /// account currency, profit currency
    Symbol { name: String },
    /// Current bid/ask (waits for the next tick)
    Quote {
        symbol: String,
        #[arg(long, default_value_t = 15)]
        timeout: u64,
    },
    /// OHLC bars
    Bars {
        symbol: String,
        #[arg(long, default_value = "H1")]
        tf: String,
        #[arg(long, default_value_t = 100)]
        count: usize,
        /// Start: YYYY-MM-DD[ HH:MM] or unix seconds (overrides --count)
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        to: Option<String>,
        /// json (an object per bar) or compact ({cols, rows}: about a third of the size)
        #[arg(long, default_value = "json")]
        format: String,
        /// Times as `YYYY-MM-DD HH:MM` (server clock) instead of unix seconds (compact format)
        #[arg(long)]
        iso: bool,
    },
    /// Indicators in one line per timeframe: close, EMA 9/21/50/200, RSI 14, ATR 14, 20-bar
    /// high/low, trend
    Analyze {
        symbol: String,
        #[arg(long, default_value = "M5,M15,H1", value_delimiter = ',')]
        tf: Vec<String>,
    },
    /// Everything for one decision in one call: account, positions (with R and distances),
    /// orders, quote, last bars, indicators, sessions, high-impact news in the next 4 h
    Snapshot {
        symbol: String,
        #[arg(long, default_value = "M5,H1", value_delimiter = ',')]
        tf: Vec<String>,
        /// Bars of the first timeframe to include
        #[arg(long, default_value_t = 4)]
        bars: usize,
    },
    /// Wait until something happens, then print one line: --until candle:M5 | price>X | price<X |
    /// position-opened | position-closed[:ticket] | order-gone[:ticket] | equity<X | equity>X
    /// (several: the first one wins)
    Wait {
        symbol: Option<String>,
        #[arg(long, required = true)]
        until: Vec<String>,
        /// Seconds; answers {"event":"timeout"} after it
        #[arg(long, default_value_t = 300)]
        timeout: u64,
    },
    /// UTC, the server's clock and its offset, which market sessions are open
    Time { symbol: Option<String> },
    /// Economic calendar (ForexFactory, this week): --impact high|medium|low, --hours ahead,
    /// --currency USD,EUR
    Calendar {
        #[arg(long, default_value = "high")]
        impact: String,
        #[arg(long, default_value_t = 24.0)]
        hours: f64,
        /// Also events up to this many hours ago
        #[arg(long, default_value_t = 1.0)]
        past: f64,
        #[arg(long, value_delimiter = ',')]
        currency: Vec<String>,
    },
    /// Lots for a risk (--risk 1% or --risk 50 with --sl), or the risk of some --lots
    Calc {
        symbol: String,
        #[arg(long, default_value = "buy")]
        side: String,
        /// Pending entry price (default: the market price)
        #[arg(long)]
        entry: Option<f64>,
        #[arg(long, default_value_t = 0.0)]
        sl: f64,
        #[arg(long, default_value_t = 0.0)]
        tp: f64,
        #[arg(long, conflicts_with = "lots")]
        risk: Option<String>,
        #[arg(long)]
        lots: Option<f64>,
    },
    /// Stream ticks
    Ticks {
        symbols: Vec<String>,
        /// Stop after N seconds (0 = forever)
        #[arg(long, default_value_t = 0)]
        seconds: u64,
    },
    /// Stream every push (ticks of --symbols, trade transactions, trade results)
    Watch {
        #[arg(long, value_delimiter = ',')]
        symbols: Vec<String>,
        #[arg(long, default_value_t = 0)]
        seconds: u64,
    },

    // ---------------------------------------------------------------- trading
    /// Market buy
    Buy(OrderArgs),
    /// Market sell
    Sell(OrderArgs),
    /// Pending buy below the market
    BuyLimit(PendingArgs),
    /// Pending sell above the market
    SellLimit(PendingArgs),
    /// Pending buy above the market (breakout)
    BuyStop(PendingArgs),
    /// Pending sell below the market (breakout)
    SellStop(PendingArgs),
    /// Open positions
    Positions,
    /// One open position
    Position { ticket: i64 },
    /// Change SL/TP of a position (0 removes a level; one left out stays as it is)
    Modify {
        ticket: i64,
        #[arg(long)]
        sl: Option<f64>,
        #[arg(long)]
        tp: Option<f64>,
    },
    /// Move a pending order (price and/or SL/TP) in one request: it never leaves the book
    ModifyOrder {
        ticket: i64,
        #[arg(long)]
        price: Option<f64>,
        #[arg(long)]
        sl: Option<f64>,
        #[arg(long)]
        tp: Option<f64>,
    },
    /// Close a position (all of it, or part with --lots 0.04), or many: --all, --symbol,
    /// --side buy|sell, --profit, --loss (combinable; from a script these need -a <account>)
    Close {
        ticket: Option<i64>,
        /// Close only this volume of the ticket (partial close)
        #[arg(long)]
        lots: Option<f64>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        symbol: Option<String>,
        #[arg(long)]
        side: Option<String>,
        /// Only positions currently in profit
        #[arg(long, conflicts_with = "loss")]
        profit: bool,
        /// Only positions currently at a loss
        #[arg(long)]
        loss: bool,
    },
    /// Pending orders
    Orders,
    /// Delete a pending order, or many: --all, --symbol (from a script these need -a <account>)
    Cancel {
        ticket: Option<i64>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        symbol: Option<String>,
    },
    /// Keep a note with a ticket (why the trade was taken); empty text removes it
    Note { ticket: i64, text: String },
    /// Win rate, expectancy, profit factor, average R, max drawdown, by comment (setup)
    Stats {
        #[arg(long, default_value_t = 30)]
        days: i64,
        /// YYYY-MM-DD[ HH:MM] or unix seconds, server time
        #[arg(long)]
        from: Option<String>,
    },
    /// Safety rules the background session enforces after you are gone: oco, breakeven, trail,
    /// equity-floor (need --live on a real account)
    Guard {
        #[command(subcommand)]
        action: guard::GuardCmd,
    },
    /// Closed deals, with totals
    History {
        /// Last N days (ignored when --from is given)
        #[arg(long, default_value_t = 7)]
        days: i64,
        /// YYYY-MM-DD[ HH:MM] or unix seconds, in server time
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        to: Option<String>,
        /// One row per trade (entry → exit, P/L, R, note) instead of raw deals
        #[arg(long)]
        trades: bool,
    },
    /// Pending order by kind name: buy_limit | sell_limit | buy_stop | sell_stop
    #[command(hide = true)]
    Pending {
        kind: String,
        #[command(flatten)]
        args: PendingArgs,
    },

    /// Full-screen trading view: chart, indicators, watchlist, positions, one-click orders
    Tui {
        /// Chart symbol (default XAUUSD)
        symbol: Option<String>,
        /// Timeframe (default: the one you used last)
        #[arg(long)]
        tf: Option<String>,
        /// Watchlist symbols, comma separated
        #[arg(long, value_delimiter = ',')]
        watch: Vec<String>,
    },

    // ---------------------------------------------------------------- plumbing
    /// Search the MetaQuotes directory of ~2,800 MT5 server names
    Servers { search: Option<String> },
    /// Find and verify the web-terminal host for a server name, or learn one from a broker's
    /// web-terminal URL. No login.
    Probe { server: String },
    /// Remembered server → host entries
    Hosts,
    /// Telegram / Discord / desktop alerts: SL/TP hit, positions opened and closed, EA orders and
    /// errors, connection lost. `mt5 alert setup telegram`, then `mt5 alert on|off <channel|event>`
    Alert {
        #[command(subcommand)]
        action: Option<alerts::AlertCmd>,
    },
    /// Update mt5 to the latest version on GitHub and restart running sessions on it
    Update {
        /// Only say whether a newer version exists
        #[arg(long)]
        check: bool,
        /// Install from GitHub even if mt5 was built from a local clone
        #[arg(long)]
        github: bool,
    },
    /// Connect and complete the encrypted handshake (no login)
    Hello,
    /// Every command and option in one short page (for AI agents)
    Reference,
    /// Run as an MCP server on stdin/stdout (tools for AI agents), bound to this account;
    /// --live lets its order tools trade on a real account
    Mcp,
    /// Expert advisors running in the background session: start, list, logs, stop, backtest
    Ea {
        #[command(subcommand)]
        action: ea::EaCmd,
    },
    /// Background session that stays logged in (started automatically)
    Daemon {
        #[command(subcommand)]
        action: DaemonCmd,
    },
}

#[derive(Subcommand, Clone)]
pub enum AccountsCmd {
    /// List saved accounts and which have a live session
    List,
    /// Rename a saved account
    Rename { from: String, to: String },
    /// Enter the password again (e.g. after changing it), check it, save it, restart the session
    Relogin {
        /// Default: the current account
        name: Option<String>,
        #[arg(long)]
        password_stdin: bool,
    },
    /// Delete a saved account and end its session
    Delete {
        name: String,
        /// Do not ask for confirmation
        #[arg(long, short = 'y')]
        yes: bool,
    },
    /// Make a saved account the default (same as `mt5 use`)
    Use { name: String },
}

#[derive(Subcommand, Clone, Copy)]
pub enum DaemonCmd {
    /// Start in the background and log in (no-op if already running)
    Start,
    /// Run in the foreground (systemd / launchd)
    Run,
    /// Connection state of this account's session
    Status,
    /// Log out and stop this account's session
    Stop,
    /// Start this account's session again on the installed program (after an update), keeping
    /// its login
    Restart,
    /// Every running session
    List,
}

#[derive(clap::Args, Clone)]
pub struct OrderArgs {
    symbol: String,
    /// Volume; or leave it out and give --risk
    lots: Option<f64>,
    /// Stop loss price
    #[arg(long, default_value_t = 0.0)]
    sl: f64,
    /// Take profit price
    #[arg(long, default_value_t = 0.0)]
    tp: f64,
    /// Stop loss as a distance in points from the entry price
    #[arg(long, conflicts_with = "sl")]
    sl_points: Option<f64>,
    /// Take profit as a distance in points from the entry price
    #[arg(long, conflicts_with = "tp")]
    tp_points: Option<f64>,
    #[arg(long, default_value = "")]
    comment: String,
    /// Max slippage in points
    #[arg(long, default_value_t = 20)]
    deviation: u32,
    #[command(flatten)]
    extra: OrderExtra,
}

/// Options every new order takes.
#[derive(clap::Args, Clone)]
pub struct OrderExtra {
    /// Size by risk instead of lots: `1%` of equity or an amount in the account currency (needs a stop loss)
    #[arg(long)]
    risk: Option<String>,
    /// Only check: volume, stops, price side, margin, risk; nothing is sent
    #[arg(long)]
    check: bool,
    /// Your id for this order: sending it again returns the first result instead of a second order
    #[arg(long)]
    client_id: Option<String>,
    /// Why: kept on this computer with the ticket; shown in positions, history, stats and alerts
    #[arg(long)]
    note: Option<String>,
}

#[derive(clap::Args, Clone)]
pub struct PendingArgs {
    symbol: String,
    /// `LOTS PRICE`, or only `PRICE` with --risk
    #[arg(num_args = 1..=2, required = true, allow_negative_numbers = false)]
    values: Vec<f64>,
    #[arg(long, default_value_t = 0.0)]
    sl: f64,
    #[arg(long, default_value_t = 0.0)]
    tp: f64,
    #[arg(long, default_value = "")]
    comment: String,
    #[command(flatten)]
    extra: OrderExtra,
}

fn load_env_file(path: &std::path::Path, force: bool) -> bool {
    if !path.exists() {
        return false;
    }
    // a saved account: with its password from the Keychain
    let saved = path.parent() == accounts::path("x").parent() && path.extension().is_some_and(|e| e == "env");
    let env = match path.file_stem().and_then(|s| s.to_str()).filter(|_| saved) {
        Some(name) => accounts::read_account(name),
        None => accounts::read_env(path),
    };
    for (k, v) in env {
        if k.starts_with("MT5_") && (force || std::env::var_os(&k).is_none()) {
            std::env::set_var(k, v);
        }
    }
    true
}

/// Fill MT5_* from (in order) --env-file, -a/--account / MT5_ACCOUNT, ./.env, the default account,
/// ~/.config/mt5-rust/.env. Runs before clap so `env = ...` defaults see the values.
fn preload_env(pre: &[String]) -> Result<()> {
    let flag = |names: &[&str]| -> Option<String> {
        pre.iter().enumerate().find_map(|(i, a)| {
            names.iter().find_map(|n| if a == n { pre.get(i + 1).cloned() } else { a.strip_prefix(&format!("{n}=")).map(String::from) })
        })
    };
    if pre.iter().skip(1).find(|a| !a.starts_with('-')).is_some_and(|a| a == "login") {
        return Ok(()); // credentials come from the flags and the prompt only
    }
    if let Some(ef) = flag(&["--env-file"]) {
        if !load_env_file(std::path::Path::new(&ef), false) {
            bail!("env file not found: {ef}");
        }
        return Ok(());
    }
    if let Some(name) = flag(&["-a", "--account"]).or_else(|| std::env::var("MT5_ACCOUNT").ok()) {
        accounts::valid_name(&name)?;
        if !load_env_file(&accounts::path(&name), true) {
            bail!("no saved account {name:?}; add it with `mt5 login {name} --server <server> --login <number>`");
        }
        return Ok(());
    }
    // a project's own .env counts only if it is an MT5 one
    if accounts::read_env(std::path::Path::new(".env")).contains_key("MT5_SERVER") {
        load_env_file(std::path::Path::new(".env"), false);
        return Ok(());
    }
    if let Some(cur) = accounts::current() {
        load_env_file(&accounts::path(&cur), false);
        return Ok(());
    }
    load_env_file(&accounts::base().join(".env"), false);
    Ok(())
}

/// Where command output goes: this process's stdout (tables when `human` is set), or a client
/// connected to the daemon.
pub enum Out {
    Stdout { pretty: bool, human: Option<Box<Cmd>> },
    Sock(tokio::net::unix::OwnedWriteHalf),
}

impl Out {
    pub fn stdout(cli: &Cli) -> Out {
        let human = !cli.json && !cli.pretty && std::io::stdout().is_terminal();
        Out::Stdout { pretty: cli.pretty, human: if human { cli.cmd.clone().map(Box::new) } else { None } }
    }

    /// Write one JSON value. An error means the reader is gone (closed pipe / client hung up).
    pub async fn emit(&mut self, v: &Value) -> Result<()> {
        match self {
            Out::Stdout { pretty, human } => {
                let text = match human.as_deref().and_then(|c| human::render(c, v)) {
                    Some(t) => t,
                    None if *pretty => serde_json::to_string_pretty(v)?,
                    None => v.to_string(),
                };
                let mut o = std::io::stdout().lock();
                writeln!(o, "{text}")?;
                o.flush()?;
            }
            Out::Sock(w) => {
                let mut s = v.to_string();
                s.push('\n');
                w.write_all(s.as_bytes()).await?;
            }
        }
        Ok(())
    }
}

/// A logged-in account plus the per-request trading permission.
pub struct Ctx {
    pub client: Arc<Client>,
    pub live: bool,
    /// Serialises orders so one request's `--live` cannot leak into another's.
    pub trade_lock: Arc<tokio::sync::Mutex<()>>,
    /// EA host of the background session (None with --no-daemon)
    pub ea: Option<Arc<ea::Host>>,
    /// guard rules of the background session (None with --no-daemon)
    pub guards: Option<Arc<guard::Guards>>,
}

#[derive(Clone)]
pub struct Creds {
    pub server: String,
    pub login: u64,
    pub password: Option<String>,
}

fn creds(cli: &Cli) -> Result<Creds> {
    let hint = "no account selected: `mt5 login <name> --server <server> --login <number>`, then `mt5 use <name>` or `-a <name>`";
    Ok(Creds { server: cli.server.clone().context(hint)?, login: cli.login.context(hint)?, password: cli.password.clone().filter(|p| !p.is_empty()) })
}

/// The password for a login that is about to happen: given, or read from the Keychain now.
pub fn password_now(c: &Creds) -> Option<String> {
    c.password.clone().or_else(|| accounts::keychain_password(&c.server, c.login))
}

pub async fn login_session(server: &str, login: u64, password: &str) -> Result<Arc<Client>> {
    let ep = discovery::resolve_server(server).await?;
    let c = Client::connect(&ep.host).await?;
    c.login(login, password).await?;
    let c = Arc::new(c);
    c.spawn_keepalive(Duration::from_secs(20));
    Ok(c)
}

/// Sum of money values without float noise (-3.4799999999999995 → -3.48).
fn cents(x: f64) -> f64 {
    (x * 100.0).round() / 100.0 + 0.0 // + 0.0 turns -0.0 into 0.0
}

fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64
}

// two workers: the daemon and the TUI are mostly idle; one per core only adds wakeups and RAM
#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() {
    let pre: Vec<String> = std::env::args().collect();
    let is_daemon = pre.windows(2).any(|w| w[0] == "daemon" && w[1] == "run");
    let default_log = if is_daemon { "info" } else { "warn" };
    tracing_subscriber::fmt()
        .with_writer(|| -> Box<dyn std::io::Write> {
            // quiet while the trading screen is drawn (MT5_LOG asks for the logs anyway)
            if tui::SCREEN.load(std::sync::atomic::Ordering::Relaxed) && std::env::var_os("MT5_LOG").is_none() {
                Box::new(std::io::sink())
            } else {
                Box::new(std::io::stderr())
            }
        })
        .with_ansi(!is_daemon && std::io::stderr().is_terminal())
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_env("MT5_LOG").unwrap_or_else(|_| default_log.into()))
        .init();
    if let Err(e) = preload_env(&pre) {
        println!("{}", json!({ "error": format!("{e:#}") }));
        std::process::exit(1);
    }
    let cli = Cli::parse();
    let code = match run(&cli).await {
        Ok(c) => c,
        Err(e) => {
            if is_daemon {
                tracing::error!("{e:#}");
            }
            if cli.cmd.is_none() && !cli.json && std::io::stdout().is_terminal() {
                eprintln!("\x1b[31merror:\x1b[0m {e:#}");
            } else {
                let _ = Out::stdout(&cli).emit(&json!({ "error": format!("{e:#}") })).await;
            }
            1
        }
    };
    std::process::exit(code);
}

/// This program's path. On Linux, once `mt5 update` has renamed a new file over it, the running
/// process sees its own path as "<path> (deleted)": the new file is at the plain path.
pub fn exe() -> std::io::Result<std::path::PathBuf> {
    let p = std::env::current_exe()?;
    Ok(match p.to_str().and_then(|s| s.strip_suffix(" (deleted)")) {
        Some(s) => std::path::PathBuf::from(s),
        None => p,
    })
}

async fn run(cli: &Cli) -> Result<i32> {
    let mut out = Out::stdout(cli);
    let Some(cmd) = &cli.cmd else {
        return home::run(cli, None, None, vec![]).await;
    };
    match cmd {
        Cmd::Servers { search } => out.emit(&serde_json::to_value(discovery::list_servers(search.as_deref()).await?)?).await?,
        Cmd::Hosts => out.emit(&serde_json::to_value(discovery::load_registry())?).await?,
        Cmd::Probe { server } => {
            let ep = discovery::resolve_server(server).await?;
            let mut v = serde_json::to_value(&ep)?;
            // a host the built-in list does not lead to yet: offer to add it for everyone
            let names: Vec<&String> = [&ep.trade_server_real, &ep.trade_server_demo].into_iter().filter(|s| !s.is_empty()).collect();
            if let Some(name) = names.iter().find(|s| !discovery::is_builtin(s, &ep.host)) {
                v["share"] = json!(discovery::share_url(name, &ep.host, &ep.broker));
                if std::io::stderr().is_terminal() {
                    eprintln!("Not in mt5's broker list yet. Add it for everyone (opens a prefilled GitHub issue):\n  {}", v["share"].as_str().unwrap_or(""));
                }
            }
            out.emit(&v).await?;
        }
        Cmd::Hello => {
            let server = cli.server.as_deref().context("set --server")?;
            let c = Client::connect(&discovery::resolve_server(server).await?.host).await?;
            out.emit(&json!({ "ok": true, "host": c.host() })).await?;
            c.logout().await;
        }
        Cmd::Daemon { action } => return daemon::command(cli, *action).await,
        Cmd::Login { name, password_stdin } => {
            let server = cli.server.clone().context("give --server, e.g. `mt5 login xm --server \"XMGlobal-MT5 8\" --login 12345`")?;
            let login_no = cli.login.context("give --login <account number>")?;
            return login(name, &server, login_no, *password_stdin, &mut out).await;
        }
        Cmd::Accounts { action } => return accounts_cmd(cli, action.clone().unwrap_or(AccountsCmd::List), &mut out).await,
        Cmd::Use { name } => {
            accounts::set_current(name)?;
            out.emit(&json!({ "current": name })).await?;
        }
        Cmd::Logout { name, forget } => {
            let name = name.clone().or_else(accounts::current).context("which account? `mt5 logout <name>`")?;
            accounts::valid_name(&name)?;
            let env = accounts::read_env(&accounts::path(&name));
            let (server, login) = (env.get("MT5_SERVER").cloned().with_context(|| format!("no saved account {name:?}"))?, env.get("MT5_LOGIN").and_then(|s| s.parse().ok()).unwrap_or(0));
            let stopped = daemon::stop(&Creds { server, login, password: None }).await;
            if *forget {
                accounts::forget(&name)?;
            }
            out.emit(&json!({ "account": name, "session_stopped": stopped, "forgotten": forget })).await?;
        }
        Cmd::Tui { symbol, tf, watch } => return home::run(cli, symbol.clone(), tf.clone(), watch.clone()).await,
        Cmd::Update { check, github } => return update::command(*check, *github).await,
        Cmd::Alert { action } => return alerts::command(action.clone()).await,
        Cmd::Reference => {
            print!("{}", REFERENCE);
            return Ok(0);
        }
        Cmd::Calendar { impact, hours, past, currency } => {
            let v = agent::calendar(&agent::CalendarQuery { impact: impact.clone(), hours: *hours, past_hours: *past, currencies: currency.clone() }).await?;
            out.emit(&v).await?;
        }
        Cmd::Mcp => return mcp::serve(cli).await,
        // closing or cancelling many at once from a script must name the account: the default one
        // can be changed by anyone at any time
        Cmd::Close { ticket: None, .. } | Cmd::Cancel { ticket: None, .. } if !std::io::stdout().is_terminal() && cli.account.is_none() && cli.env_file.is_none() => {
            bail!("closing or cancelling several at once from a script needs the account named: -a <name> (or MT5_ACCOUNT)");
        }
        // script files: checked and stored right here (no account session needed)
        Cmd::Ea { action } if ea::is_local(action) => return ea::local(action, &mut out).await,
        _ if cli.no_daemon => {
            let c = creds(cli)?;
            let pw = password_now(&c).with_context(|| std::env::var("MT5_KEYCHAIN_ERROR").unwrap_or_else(|_| "no password: use `mt5 login <name>` or set MT5_PASSWORD".into()))?;
            let pw = pw.as_str();
            let client = login_session(&c.server, c.login, pw).await?;
            let ctx = Ctx { client: client.clone(), live: cli.live, trade_lock: Default::default(), ea: None, guards: None };
            let code = exec(cmd, &ctx, &mut out).await;
            client.logout().await;
            return code;
        }
        _ => return daemon::forward(cli).await,
    }
    Ok(0)
}

async fn accounts_cmd(cli: &Cli, action: AccountsCmd, out: &mut Out) -> Result<i32> {
    let saved = |name: &str| -> Result<(String, u64)> {
        accounts::valid_name(name)?;
        let env = accounts::read_env(&accounts::path(name));
        let server = env.get("MT5_SERVER").cloned().with_context(|| format!("no saved account {name:?} (see `mt5 accounts`)"))?;
        Ok((server, env.get("MT5_LOGIN").and_then(|s| s.parse().ok()).unwrap_or(0)))
    };
    match action {
        AccountsCmd::List => {
            let mut list = vec![];
            for a in accounts::list() {
                let running = daemon::running(&Creds { server: a.server.clone(), login: a.login, password: None }).await;
                let mut v = serde_json::to_value(&a)?;
                v["session"] = json!(running);
                list.push(v);
            }
            out.emit(&Value::Array(list)).await?;
        }
        AccountsCmd::Use { name } => {
            accounts::set_current(&name)?;
            out.emit(&json!({ "ok": true, "message": format!("{name} is now the default account") })).await?;
        }
        AccountsCmd::Rename { from, to } => {
            accounts::rename(&from, &to)?;
            out.emit(&json!({ "ok": true, "message": format!("renamed {from} → {to}") })).await?;
        }
        AccountsCmd::Relogin { name, password_stdin } => {
            let name = name.or_else(accounts::current).context("which account? `mt5 accounts relogin <name>`")?;
            let (server, login_no) = saved(&name)?;
            return login(&name, &server, login_no, password_stdin, out).await;
        }
        AccountsCmd::Delete { name, yes } => {
            let (server, login_no) = saved(&name)?;
            if !yes {
                if !std::io::stdin().is_terminal() {
                    bail!("refusing to delete {name:?} without confirmation: add --yes");
                }
                eprint!("Delete saved account {name} ({login_no} on {server}) and its password? [y/N] ");
                let mut ans = String::new();
                std::io::stdin().read_line(&mut ans)?;
                if !matches!(ans.trim(), "y" | "Y" | "yes") {
                    out.emit(&json!({ "ok": false, "message": "cancelled" })).await?;
                    return Ok(1);
                }
            }
            // keep the session if another saved name points at the same account
            let shared = accounts::list().iter().any(|a| a.name != name && a.login == login_no && a.server.eq_ignore_ascii_case(&server));
            let stopped = !shared && daemon::stop(&Creds { server, login: login_no, password: None }).await;
            accounts::forget(&name)?;
            let _ = cli;
            out.emit(&json!({ "ok": true, "message": format!("deleted {name}{}", if stopped { ", session ended" } else { "" }) })).await?;
        }
    }
    Ok(0)
}

pub async fn login(name: &str, server: &str, login: u64, from_stdin: bool, out: &mut Out) -> Result<i32> {
    accounts::valid_name(name)?;
    let server = server.to_string();
    // a saved account with the same number on another server is the usual mix-up (real vs demo)
    let same_number: Vec<String> = accounts::list().into_iter().filter(|a| a.login == login && !a.server.eq_ignore_ascii_case(&server)).map(|a| format!("{} ({})", a.name, a.server)).collect();
    let hint = |e: &anyhow::Error| -> String {
        let mut m = format!("{e:#}");
        if !same_number.is_empty() {
            m.push_str(&format!(". Note: {login} is saved as {}; a demo account has its own number and password", same_number.join(", ")));
        }
        m
    };
    let interactive = !from_stdin && std::io::stdin().is_terminal();
    const TRIES: u32 = 3; // MT5 servers lock an account after a few more failures; stop well before
    let mut attempt = 0;
    let (client, password) = loop {
        attempt += 1;
        let password = if interactive {
            rpassword::prompt_password(format!("Password for {login} on {server}: "))?
        } else {
            let mut s = String::new();
            std::io::stdin().read_line(&mut s)?;
            s.trim_end_matches(['\r', '\n']).to_string()
        };
        if password.is_empty() {
            bail!("empty password");
        }
        match login_session(&server, login, &password).await {
            Ok(c) => break (c, password),
            Err(e) => {
                let rejected = matches!(e.downcast_ref::<mt5_client::Error>(), Some(mt5_client::Error::LoginFailed(_)));
                if rejected && interactive && attempt < TRIES {
                    eprintln!("{} (try {attempt}/{TRIES})", hint(&e));
                    continue;
                }
                bail!("{}", hint(&e));
            }
        }
    };
    let acct = client.account().await?;
    client.logout().await;
    let creds = Creds { server: server.clone(), login, password: None };
    daemon::stop(&creds).await; // an old session may hold an old password
    accounts::save(name, &server, login, &password)?;
    let first = accounts::current().is_none();
    if first {
        accounts::set_current(name)?;
    }
    let mut v = json!({ "saved": name, "default": first || accounts::current().as_deref() == Some(name), "account": acct });
    if !acct.is_demo && name.to_ascii_lowercase().contains("demo") {
        v["warning"] = json!(format!("{name:?} is a REAL account ({}), not a demo. Rename it: `mt5 logout {name} --forget`, then save it under another name", acct.server));
    }
    out.emit(&v).await?;
    Ok(0)
}

/// Run one account command against a logged-in session. Returns the exit code.
pub async fn exec(cmd: &Cmd, ctx: &Ctx, out: &mut Out) -> Result<i32> {
    let c = &ctx.client;
    match cmd {
        Cmd::Ea { action } => return ea::command(action, ctx, out).await,
        Cmd::Account => {
            let a = c.account().await?;
            let mut v = serde_json::to_value(&a)?;
            v["name"] = json!(alerts::account_label(&a.server, a.login));
            out.emit(&v).await?;
        }
        Cmd::Summary => {
            // the TUI asks every second: balance from the cache unless a deal happened (30 s max)
            let a = c.account_recent(Duration::from_secs(30)).await?;
            let (pos, orders) = c.positions_and_orders().await?;
            let floating: f64 = pos.iter().map(|x| x.profit).sum();
            let mut acct = serde_json::to_value(&a)?;
            acct["name"] = json!(alerts::account_label(&a.server, a.login));
            out.emit(&json!({ "account": acct, "equity": cents(a.balance + a.credit + floating), "floating_profit": cents(floating), "positions": pos, "orders": orders })).await?;
        }
        Cmd::Symbols { filter } => {
            let f = filter.as_ref().map(|s| s.to_lowercase());
            let list: Vec<_> = c.symbols().await?.into_iter().filter(|s| f.as_ref().map_or(true, |f| s.name.to_lowercase().contains(f) || s.path.to_lowercase().contains(f))).collect();
            out.emit(&serde_json::to_value(list)?).await?;
        }
        Cmd::Symbol { name } => out.emit(&agent::symbol_info(c, name).await?).await?,
        Cmd::Analyze { symbol, tf } => out.emit(&agent::analyze(c, symbol, tf).await?).await?,
        Cmd::Snapshot { symbol, tf, bars } => out.emit(&agent::snapshot(c, symbol, tf, *bars).await?).await?,
        Cmd::Wait { symbol, until, timeout } => out.emit(&agent::wait(c, symbol.as_deref(), until, *timeout).await?).await?,
        Cmd::Time { symbol } => out.emit(&agent::time_json(c, symbol.as_deref()).await?).await?,
        Cmd::Calc { symbol, side, entry, sl, tp, risk, lots } => out.emit(&agent::calc(c, symbol, &side.to_ascii_lowercase(), *entry, *sl, *tp, risk.clone(), *lots).await?).await?,
        Cmd::Note { ticket, text } => {
            agent::note_set(&agent::acct_key(c), *ticket, text)?;
            out.emit(&json!({ "ok": true, "ticket": ticket, "note": text })).await?;
        }
        Cmd::Stats { days, from } => {
            let from = match from {
                Some(f) => human::parse_time(f).with_context(|| format!("bad --from {f:?}"))?,
                None => now() - days * 86400,
            };
            let (deals, orders) = c.history(from, now() + 86400).await?;
            let tr = agent::trades(&deals, &orders, &agent::notes(&agent::acct_key(c)));
            let mut v = agent::stats(&tr);
            v["from"] = json!(human::fmt_time(from));
            out.emit(&v).await?;
        }
        Cmd::Guard { action } => return guard::command(action, ctx, out).await,
        Cmd::Quote { symbol, timeout } => out.emit(&serde_json::to_value(c.quote(symbol, Duration::from_secs(*timeout)).await?)?).await?,
        Cmd::Bars { symbol, tf, count, from, to, format, iso } => {
            let tf: Timeframe = tf.parse()?;
            let bars = match from {
                Some(f) => {
                    let from = human::parse_time(f).with_context(|| format!("bad --from {f:?}"))?;
                    let to = match to {
                        Some(t) => human::parse_time(t).with_context(|| format!("bad --to {t:?}"))?,
                        None => now() + 86400,
                    };
                    c.candles(symbol, tf, from, to).await?
                }
                None => c.last_candles(symbol, tf, *count).await?,
            };
            match format.as_str() {
                "json" => out.emit(&serde_json::to_value(bars)?).await?,
                "compact" => {
                    let s = c.symbol(symbol).await?;
                    let mut v = agent::bars_compact(&bars, Some(s.digits), *iso);
                    v["symbol"] = json!(s.name);
                    out.emit(&v).await?;
                }
                f => bail!("--format json | compact, got {f}"),
            }
        }
        Cmd::Ticks { symbols, seconds } => {
            let mut ev = c.events();
            let names: Vec<&str> = symbols.iter().map(String::as_str).collect();
            let wanted: Vec<String> = c.subscribe_ticks(&names).await?.into_iter().map(|s| s.name).collect();
            return stream(&c, &mut ev, *seconds, Some(&wanted), out).await;
        }
        Cmd::Watch { symbols, seconds } => {
            let mut ev = c.events();
            if !symbols.is_empty() {
                let names: Vec<&str> = symbols.iter().map(String::as_str).collect();
                c.subscribe_ticks(&names).await?;
            }
            return stream(&c, &mut ev, *seconds, None, out).await;
        }
        Cmd::Positions => {
            let pos = c.positions_and_orders().await?.0;
            out.emit(&Value::Array(agent::positions_rich(c, pos).await)).await?;
        }
        Cmd::Position { ticket } => {
            let p = c.positions_and_orders().await?.0.into_iter().find(|p| p.ticket == *ticket).with_context(|| format!("no open position {ticket}"))?;
            out.emit(&agent::positions_rich(c, vec![p]).await.remove(0)).await?;
        }
        Cmd::Orders => out.emit(&serde_json::to_value(c.positions_and_orders().await?.1)?).await?,
        Cmd::History { days, from, to, trades } => {
            let from = match from {
                Some(f) => human::parse_time(f).with_context(|| format!("bad --from {f:?}"))?,
                None => now() - days * 86400,
            };
            let to = match to {
                Some(t) => human::parse_time(t).with_context(|| format!("bad --to {t:?}"))?,
                None => now() + 86400,
            };
            let (deals, orders) = c.history(from, to).await?;
            if *trades {
                let tr = agent::trades(&deals, &orders, &agent::notes(&agent::acct_key(c)));
                let net: f64 = tr.iter().map(|t| t["profit"].as_f64().unwrap_or(0.0)).sum();
                out.emit(&json!({ "from": human::fmt_time(from), "to": human::fmt_time(to), "net": cents(net), "trades": tr })).await?;
                return Ok(0);
            }
            let trades: Vec<_> = deals.iter().filter(|d| !d.symbol.is_empty()).collect();
            let closes: Vec<_> = trades.iter().filter(|d| matches!(d.entry, 1 | 3)).collect();
            let summary = json!({
                "trades": closes.len(),
                "won": closes.iter().filter(|d| d.profit > 0.0).count(),
                "lost": closes.iter().filter(|d| d.profit < 0.0).count(),
                "trade_profit": cents(trades.iter().map(|d| d.profit).sum::<f64>()),
                "balance_ops": cents(deals.iter().filter(|d| d.symbol.is_empty()).map(|d| d.profit).sum::<f64>()),
            });
            out.emit(&json!({ "from": from, "to": to, "summary": summary, "deals": deals, "orders": orders })).await?;
        }
        Cmd::Buy(a) | Cmd::Sell(a) => {
            let side = if matches!(cmd, Cmd::Buy(_)) { "buy" } else { "sell" };
            let o = agent::OrderSpec {
                symbol: a.symbol.clone(),
                kind: side.into(),
                lots: a.lots,
                risk: a.extra.risk.clone(),
                price: None,
                sl: a.sl,
                tp: a.tp,
                sl_points: a.sl_points,
                tp_points: a.tp_points,
                comment: a.comment.clone(),
                deviation: a.deviation,
                check: a.extra.check,
                client_id: a.extra.client_id.clone(),
                note: a.extra.note.clone(),
            };
            let (v, code) = agent::place(ctx, o).await?;
            out.emit(&v).await?;
            return Ok(code);
        }
        Cmd::BuyLimit(p) | Cmd::SellLimit(p) | Cmd::BuyStop(p) | Cmd::SellStop(p) | Cmd::Pending { args: p, .. } => {
            let kind = match cmd {
                Cmd::BuyLimit(_) => "buy_limit".to_string(),
                Cmd::SellLimit(_) => "sell_limit".to_string(),
                Cmd::BuyStop(_) => "buy_stop".to_string(),
                Cmd::SellStop(_) => "sell_stop".to_string(),
                Cmd::Pending { kind, .. } => kind.to_ascii_lowercase(),
                _ => unreachable!(),
            };
            if !["buy_limit", "sell_limit", "buy_stop", "sell_stop"].contains(&kind.as_str()) {
                bail!("unknown pending order kind {kind}");
            }
            let (lots, price) = match p.values.as_slice() {
                [l, pr] => (Some(*l), *pr),
                [pr] if p.extra.risk.is_some() => (None, *pr),
                [_] => bail!("give LOTS PRICE, or PRICE with --risk"),
                _ => unreachable!(),
            };
            let o = agent::OrderSpec {
                symbol: p.symbol.clone(),
                kind,
                lots,
                risk: p.extra.risk.clone(),
                price: Some(price),
                sl: p.sl,
                tp: p.tp,
                sl_points: None,
                tp_points: None,
                comment: p.comment.clone(),
                deviation: 0,
                check: p.extra.check,
                client_id: p.extra.client_id.clone(),
                note: p.extra.note.clone(),
            };
            let (v, code) = agent::place(ctx, o).await?;
            out.emit(&v).await?;
            return Ok(code);
        }
        Cmd::ModifyOrder { ticket, price, sl, tp } => {
            if price.is_none() && sl.is_none() && tp.is_none() {
                bail!("change what? --price, --sl, --tp");
            }
            let (t, pr, sl, tp) = (*ticket, *price, *sl, *tp);
            let outcome = locked(ctx, move |c| async move { Ok(c.modify_order(t, pr, sl, tp).await?) }).await?;
            let mut v = serde_json::to_value(&outcome)?;
            if outcome.ok {
                let st = agent::state_after(c, t, sl, tp, pr).await;
                v["order_state"] = st["order"].clone();
            }
            out.emit(&v).await?;
            return Ok(if outcome.ok { 0 } else { 2 });
        }
        Cmd::Modify { ticket, sl, tp } => {
            if sl.is_none() && tp.is_none() {
                bail!("change what? --sl and/or --tp (0 removes a level)");
            }
            let (t, sl, tp) = (*ticket, *sl, *tp);
            let outcome = locked(ctx, move |c| async move { Ok(c.modify_position(t, sl, tp).await?) }).await?;
            let mut v = serde_json::to_value(&outcome)?;
            if outcome.ok {
                let st = agent::state_after(c, t, sl, tp, None).await;
                v["position"] = st["position"].clone();
            }
            out.emit(&v).await?;
            return Ok(if outcome.ok { 0 } else { 2 });
        }
        Cmd::Close { ticket: Some(t), lots, all, symbol, side, profit, loss } => {
            if *all || symbol.is_some() || side.is_some() || *profit || *loss {
                bail!("give either a ticket or filters (--all/--symbol/--side/--profit/--loss), not both");
            }
            let (t, l) = (*t, *lots);
            return trade(ctx, out, move |c| async move { c.close_position(t, l).await }).await;
        }
        Cmd::Close { ticket: None, lots, all, symbol, side, profit, loss } => {
            if lots.is_some() {
                bail!("--lots needs a single ticket");
            }
            if !(*all || symbol.is_some() || side.is_some() || *profit || *loss) {
                bail!("close what? give a ticket, or --all / --symbol X / --side buy|sell / --profit / --loss");
            }
            let sym = match symbol {
                Some(s) => Some(c.symbol(s).await?.name),
                None => None,
            };
            let side = side.as_ref().map(|s| s.to_ascii_uppercase());
            if side.as_deref().is_some_and(|s| s != "BUY" && s != "SELL") {
                bail!("--side must be buy or sell");
            }
            let targets: Vec<_> = c
                .positions_and_orders()
                .await?
                .0
                .into_iter()
                .filter(|p| sym.as_ref().map_or(true, |s| *s == p.symbol))
                .filter(|p| side.as_deref().map_or(true, |s| s == p.side))
                .filter(|p| !*profit || p.profit > 0.0)
                .filter(|p| !*loss || p.profit < 0.0)
                .collect();
            let results = locked(ctx, move |c| async move {
                let mut res = vec![];
                for p in targets {
                    let r = c.close_position(p.ticket, None).await;
                    res.push((p, r));
                }
                Ok(res)
            })
            .await?;
            let mut failed = false;
            let mut list = vec![];
            for (p, r) in results {
                let r = match r {
                    Ok(o) => {
                        failed |= !o.ok;
                        serde_json::to_value(o)?
                    }
                    Err(e) => {
                        failed = true;
                        json!({ "ok": false, "retcode": 0, "retcode_name": "ERROR", "comment": e.to_string() })
                    }
                };
                list.push(json!({ "ticket": p.ticket, "symbol": p.symbol, "side": p.side, "volume": p.volume, "profit": p.profit, "result": r }));
            }
            out.emit(&Value::Array(list)).await?;
            return Ok(if failed { 2 } else { 0 });
        }
        Cmd::Cancel { ticket: Some(t), all, symbol } => {
            if *all || symbol.is_some() {
                bail!("give either a ticket or --all/--symbol, not both");
            }
            let t = *t;
            return trade(ctx, out, move |c| async move { c.cancel_order(t).await }).await;
        }
        Cmd::Cancel { ticket: None, all, symbol } => {
            if !*all && symbol.is_none() {
                bail!("cancel what? give a ticket, or --all / --symbol X");
            }
            let sym = match symbol {
                Some(s) => Some(c.symbol(s).await?.name),
                None => None,
            };
            let targets: Vec<_> = c.positions_and_orders().await?.1.into_iter().filter(|o| sym.as_ref().map_or(true, |s| *s == o.symbol)).collect();
            let results = locked(ctx, move |c| async move {
                let mut res = vec![];
                for o in targets {
                    let r = c.cancel_order(o.ticket).await;
                    res.push((o, r));
                }
                Ok(res)
            })
            .await?;
            let mut failed = false;
            let mut list = vec![];
            for (o, r) in results {
                let r = match r {
                    Ok(x) => {
                        failed |= !x.ok;
                        serde_json::to_value(x)?
                    }
                    Err(e) => {
                        failed = true;
                        json!({ "ok": false, "retcode": 0, "retcode_name": "ERROR", "comment": e.to_string() })
                    }
                };
                list.push(json!({ "ticket": o.ticket, "symbol": o.symbol, "type": o.order_type, "result": r }));
            }
            out.emit(&Value::Array(list)).await?;
            return Ok(if failed { 2 } else { 0 });
        }
        Cmd::Login { .. } | Cmd::Accounts { .. } | Cmd::Use { .. } | Cmd::Logout { .. } | Cmd::Servers { .. } | Cmd::Probe { .. } | Cmd::Hosts | Cmd::Update { .. } | Cmd::Alert { .. } | Cmd::Hello | Cmd::Daemon { .. } | Cmd::Tui { .. } | Cmd::Reference | Cmd::Mcp => bail!("not an account command"),
        Cmd::Calendar { impact, hours, past, currency } => {
            let v = agent::calendar(&agent::CalendarQuery { impact: impact.clone(), hours: *hours, past_hours: *past, currencies: currency.clone() }).await?;
            out.emit(&v).await?;
        }
    }
    Ok(0)
}

/// Orders change state on the server: the daemon never abandons them half-way.
pub fn is_trade(cmd: &Cmd) -> bool {
    matches!(cmd, Cmd::Buy(_) | Cmd::Sell(_) | Cmd::BuyLimit(_) | Cmd::SellLimit(_) | Cmd::BuyStop(_) | Cmd::SellStop(_) | Cmd::Pending { .. } | Cmd::Close { .. } | Cmd::Modify { .. } | Cmd::ModifyOrder { .. } | Cmd::Cancel { .. } | Cmd::Ea { .. } | Cmd::Guard { .. } | Cmd::Note { .. })
}

/// Resets the live-trading permission even if the request is cancelled half-way.
struct LiveReset(Arc<Client>);
impl Drop for LiveReset {
    fn drop(&mut self) {
        self.0.allow_live_trading(false);
    }
}

/// Run `f` holding the trade lock, with this request's live permission.
async fn locked<T, F, Fut>(ctx: &Ctx, f: F) -> Result<T>
where
    F: FnOnce(Arc<Client>) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let _lock = ctx.trade_lock.lock().await;
    let _reset = LiveReset(ctx.client.clone());
    ctx.client.allow_live_trading(ctx.live);
    f(ctx.client.clone()).await
}

async fn trade<F, Fut>(ctx: &Ctx, out: &mut Out, f: F) -> Result<i32>
where
    F: FnOnce(Arc<Client>) -> Fut,
    Fut: Future<Output = mt5_client::Result<TradeOutcome>>,
{
    let outcome = locked(ctx, move |c| async move { Ok(f(c).await?) }).await?;
    out.emit(&serde_json::to_value(&outcome)?).await?;
    Ok(if outcome.ok { 0 } else { 2 })
}

/// Event stream. `ticks_of`: only ticks of these symbols; `None`: every event.
async fn stream(c: &Client, ev: &mut mt5_client::client::Events, seconds: u64, ticks_of: Option<&[String]>, out: &mut Out) -> Result<i32> {
    let until = (seconds > 0).then(|| tokio::time::Instant::now() + Duration::from_secs(seconds));
    // the event channel outlives a dropped connection (the client still holds its sender), so
    // look at the connection itself too, or a stream on a dead session would wait forever
    let mut check = tokio::time::interval(Duration::from_secs(2));
    loop {
        let next = tokio::select! {
            e = ev.recv() => e,
            _ = check.tick() => {
                if c.is_closed() {
                    return Err(anyhow!("connection closed"));
                }
                continue;
            }
            _ = async { match until { Some(t) => tokio::time::sleep_until(t).await, None => std::future::pending().await } } => return Ok(0),
        };
        let e = match next {
            None | Some(Event::Disconnected) => return Err(anyhow!("connection closed")),
            Some(e) => e,
        };
        let keep = match (&e, ticks_of) {
            (_, None) => true,
            (Event::Tick(q), Some(names)) => names.iter().any(|n| *n == q.symbol),
            _ => false,
        };
        if keep && out.emit(&serde_json::to_value(&e)?).await.is_err() {
            return Ok(0); // reader went away
        }
    }
}

/// `mt5 reference`: the whole CLI on one page, for an AI agent's context.
const REFERENCE: &str = include_str!("reference.txt");

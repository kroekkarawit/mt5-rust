//! Alerts: Telegram, Discord and desktop (macOS) notifications from the background session.
//!
//! One file, `~/.config/mt5-rust/alerts.json` (0600: it holds the bot token and webhook), says
//! which channels are on and which events go out. Every running session reads it each time it
//! has something to say, so `mt5 alert on/off` takes effect at once, without a restart.

use std::collections::BTreeMap;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Subcommand;
use serde::{Deserialize, Serialize};

use crate::accounts;

/// (key, what it is, on by default)
pub const EVENTS: &[(&str, &str, bool)] = &[
    ("open", "a position opened", true),
    ("close", "a position closed (by hand, by an EA or a rule)", true),
    ("sl", "stop loss hit", true),
    ("tp", "take profit hit", true),
    ("stopout", "stop out (closed by the broker for margin)", true),
    ("ea", "EA order sent, or a dry-run signal", true),
    ("trail", "EA moved a trailing stop", false),
    ("ea_error", "EA rejected, failed, paused or hit its daily loss lock", true),
    ("disconnect", "connection lost for a while, and back again", true),
    ("price", "price crossed a line with an alert on it (✎ Draw → 🔔 Alert)", true),
    ("guard", "a guard rule acted: OCO cancel, breakeven, equity floor (or failed to)", true),
];
pub const CHANNELS: &[&str] = &["telegram", "discord", "mac"];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Telegram {
    pub token: String,
    /// "" until someone presses Start in the bot's chat (found on the next check or alert)
    pub chat_id: String,
    pub on: bool,
    /// the bot's @username, to say where to press Start
    #[serde(default)]
    pub bot: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Discord {
    pub webhook: String,
    pub on: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Mac {
    pub on: bool,
}

fn default_disconnect() -> u64 {
    180
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub telegram: Option<Telegram>,
    pub discord: Option<Discord>,
    pub mac: Option<Mac>,
    /// events switched away from their default
    pub events: BTreeMap<String, bool>,
    /// seconds offline before "disconnected" goes out (short blips are not worth a message)
    #[serde(default = "default_disconnect")]
    pub disconnect_after_s: u64,
    /// name of this computer in message footers (default: its host name)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

impl Config {
    /// Which computer sent a message: the name set with `mt5 alert set device`, else the host name.
    pub fn device(&self) -> String {
        static HOST: std::sync::OnceLock<String> = std::sync::OnceLock::new();
        self.device.clone().filter(|d| !d.trim().is_empty()).unwrap_or_else(|| {
            HOST.get_or_init(|| {
                std::process::Command::new("hostname")
                    .output()
                    .ok()
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().trim_end_matches(".local").to_string())
                    .filter(|h| !h.is_empty())
                    .unwrap_or_else(|| "this computer".into())
            })
            .clone()
        })
    }
}

impl Default for Config {
    fn default() -> Self {
        Config { telegram: None, discord: None, mac: None, events: BTreeMap::new(), disconnect_after_s: default_disconnect(), device: None }
    }
}

impl Config {
    pub fn event_on(&self, ev: &str) -> bool {
        self.events.get(ev).copied().unwrap_or_else(|| EVENTS.iter().find(|e| e.0 == ev).is_some_and(|e| e.2))
    }

    pub fn set_event(&mut self, ev: &str, on: bool) {
        let default = EVENTS.iter().find(|e| e.0 == ev).is_some_and(|e| e.2);
        if on == default {
            self.events.remove(ev);
        } else {
            self.events.insert(ev.to_string(), on);
        }
    }

    /// (set up, on)
    pub fn channel(&self, ch: &str) -> (bool, bool) {
        match ch {
            "telegram" => (self.telegram.is_some(), self.telegram.as_ref().is_some_and(|t| t.on)),
            "discord" => (self.discord.is_some(), self.discord.as_ref().is_some_and(|t| t.on)),
            _ => (self.mac.is_some(), self.mac.as_ref().is_some_and(|t| t.on)),
        }
    }

    /// Switch a channel that is set up; false if it is not.
    pub fn set_channel(&mut self, ch: &str, on: bool) -> bool {
        match ch {
            "telegram" => self.telegram.as_mut().map(|t| t.on = on).is_some(),
            "discord" => self.discord.as_mut().map(|t| t.on = on).is_some(),
            _ => {
                // the desktop needs no setup
                self.mac = Some(Mac { on });
                true
            }
        }
    }

    pub fn any_channel_on(&self) -> bool {
        CHANNELS.iter().any(|c| self.channel(c).1)
    }
}

fn path() -> PathBuf {
    accounts::base().join("alerts.json")
}

pub fn load() -> Config {
    match std::fs::read_to_string(path()) {
        Ok(t) => serde_json::from_str(&t).unwrap_or_else(|e| {
            tracing::warn!("alerts.json unreadable: {e}");
            Config::default()
        }),
        Err(_) => Config::default(),
    }
}

pub fn save(c: &Config) -> Result<()> {
    let p = path();
    if let Some(d) = p.parent() {
        std::fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension("json.tmp");
    {
        let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(serde_json::to_string_pretty(c)?.as_bytes())?;
    }
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(&tmp, &p)?;
    Ok(())
}


// ------------------------------------------------------------------ sending

fn http() -> reqwest::Client {
    static C: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    C.get_or_init(|| reqwest::Client::builder().user_agent("mt5-rust").timeout(Duration::from_secs(15)).build().unwrap_or_default()).clone()
}

async fn send_telegram(t: &Telegram, text: &str) -> Result<()> {
    let r = http()
        .post(format!("https://api.telegram.org/bot{}/sendMessage", t.token))
        .json(&serde_json::json!({ "chat_id": t.chat_id, "text": text, "disable_web_page_preview": true }))
        .send()
        .await
        .map_err(|e| anyhow::anyhow!("telegram: {}", e.without_url()))?;
    if !r.status().is_success() {
        let v: serde_json::Value = r.json().await.unwrap_or_default();
        bail!("telegram: {}", v["description"].as_str().unwrap_or("request refused"));
    }
    Ok(())
}

async fn send_discord(d: &Discord, title: &str, body: &str, account: &str) -> Result<()> {
    let content = format!("**{title}**\n{body}\n-# {account}");
    // no @everyone / role pings from a message text
    let r = http().post(&d.webhook).json(&serde_json::json!({ "content": content, "allowed_mentions": { "parse": [] } })).send().await.map_err(|e| anyhow::anyhow!("discord: {}", e.without_url()))?;
    if !r.status().is_success() {
        bail!("discord: webhook answered {}", r.status());
    }
    Ok(())
}

async fn send_desktop(title: &str, body: &str, account: &str) -> Result<()> {
    let q = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let out = if cfg!(target_os = "macos") {
        let script = format!("display notification \"{}\" with title \"mt5 · {}\" subtitle \"{}\"", q(body), q(account), q(title));
        let mut c = std::process::Command::new("osascript");
        c.args(["-e", &script]);
        c
    } else {
        let mut c = std::process::Command::new("notify-send");
        c.args([&format!("mt5 · {account}: {title}"), body]);
        c
    };
    let out = tokio::task::spawn_blocking(move || { let mut c = out; c.output() }).await.map_err(|e| anyhow::anyhow!("{e}"))?;
    match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => bail!("desktop: {}", String::from_utf8_lossy(&o.stderr).trim()),
        Err(e) => bail!("desktop: {e}"),
    }
}

/// Send to every channel that is on; one result per channel.
async fn send_all(c: &Config, title: &str, body: &str, account: &str) -> Vec<(&'static str, Result<()>)> {
    let account = format!("{account} · 🖥 {}", c.device());
    let account = account.as_str();
    let text = format!("{title}\n{body}\n— {account}");
    let mut out = vec![];
    if let Some(t) = c.telegram.as_ref().filter(|t| t.on) {
        let mut t = t.clone();
        if t.chat_id.is_empty() {
            // the token was saved before anyone pressed Start: look again now
            if let Ok(Some(id)) = telegram_find_chat(&t.token, 0).await {
                t.chat_id = id;
                let mut now = load();
                if let Some(x) = now.telegram.as_mut().filter(|x| x.token == t.token) {
                    x.chat_id = t.chat_id.clone();
                    let _ = save(&now);
                }
            }
        }
        let r = if t.chat_id.is_empty() { Err(anyhow::anyhow!("telegram: press Start in t.me/{} first", t.bot)) } else { send_telegram(&t, &text).await };
        out.push(("telegram", r));
    }
    if let Some(d) = c.discord.as_ref().filter(|d| d.on) {
        out.push(("discord", send_discord(d, title, body, account).await));
    }
    if c.mac.as_ref().is_some_and(|m| m.on) {
        out.push(("mac", send_desktop(title, body, account).await));
    }
    out
}

/// A test message on every channel that is on.
pub async fn test(c: &Config) -> Vec<(&'static str, Result<()>)> {
    send_all(c, "🔔 mt5 test", "Test message: alerts work.", "mt5").await
}

/// Fire and forget: send `ev` if it is switched on (the session must never wait on this).
pub fn notify(account: &str, ev: &'static str, title: String, body: String) {
    let c = load();
    if !c.event_on(ev) || !c.any_channel_on() {
        return;
    }
    let account = account.to_string();
    tokio::spawn(async move {
        for (ch, r) in send_all(&c, &title, &body, &account).await {
            if let Err(e) = r {
                tracing::warn!("alert via {ch} failed: {e:#}");
            }
        }
    });
}

/// The saved account name for a session, for message footers ("12345678@Broker-Server" if none).
pub fn account_label(server: &str, login: u64) -> String {
    accounts::list().into_iter().find(|a| a.server == server && a.login == login).map(|a| a.name).unwrap_or_else(|| format!("{login}@{server}"))
}

/// What an EA log line is worth telling, if anything.
pub fn ea_event(msg: &str) -> Option<&'static str> {
    if msg.starts_with("trailing #") {
        return Some(if msg.contains(" → ") { "trail" } else { "ea_error" });
    }
    let bad = ["paused", "rejected", "failed", "refused", "daily loss limit", "losses in a row", "outcome unknown", "not recorded"];
    if bad.iter().any(|b| msg.contains(b)) {
        return Some("ea_error");
    }
    (msg.starts_with("BUY ") || msg.starts_with("SELL ") || msg.starts_with("DRY RUN")).then_some("ea")
}

// ------------------------------------------------------------------ connecting channels

/// Check a bot token, wait (up to 2 min) for the person to press Start in the bot's chat to learn
/// the chat id, then send a test message. `progress` gets the steps to show.
/// Check a bot token (getMe): the bot's @username.
pub async fn telegram_bot(token: &str) -> Result<String> {
    let me: serde_json::Value = http().get(format!("https://api.telegram.org/bot{}/getMe", token.trim())).send().await.map_err(|e| anyhow::anyhow!("telegram: {}", e.without_url()))?.json().await.unwrap_or_default();
    if me["ok"] != true {
        bail!("Telegram does not accept that token (copy it again from @BotFather)");
    }
    Ok(me.pointer("/result/username").and_then(|v| v.as_str()).unwrap_or("your bot").to_string())
}

/// The chat that last messaged the bot (pressing Start sends /start), waiting up to `wait_s`.
pub async fn telegram_find_chat(token: &str, wait_s: u64) -> Result<Option<String>> {
    let url = format!("https://api.telegram.org/bot{token}/getUpdates?timeout={wait_s}");
    let u: serde_json::Value = http().get(url).timeout(Duration::from_secs(wait_s + 10)).send().await.map_err(|e| anyhow::anyhow!("telegram: {}", e.without_url()))?.json().await.unwrap_or_default();
    if u["ok"] != true {
        // e.g. the bot has a webhook set, which turns getUpdates off
        bail!("telegram: {}", u["description"].as_str().unwrap_or("getUpdates refused"));
    }
    Ok(u["result"].as_array().into_iter().flatten().filter_map(|x| x.pointer("/message/chat/id").or_else(|| x.pointer("/my_chat_member/chat/id"))?.as_i64()).next_back().map(|id| id.to_string()))
}

/// Wait (up to `secs`) for someone to press Start, then send a test message.
pub async fn telegram_wait_chat(mut t: Telegram, secs: u64) -> Result<Telegram> {
    let until = std::time::Instant::now() + Duration::from_secs(secs);
    while std::time::Instant::now() < until {
        match telegram_find_chat(&t.token, 20).await {
            Ok(Some(id)) => {
                t.chat_id = id;
                send_telegram(&t, "✅ mt5 alerts are connected to this chat").await?;
                return Ok(t);
            }
            Ok(None) => {}
            Err(e) if e.to_string().contains("webhook") => return Err(e),
            Err(_) => tokio::time::sleep(Duration::from_secs(2)).await,
        }
    }
    bail!("no one pressed Start in t.me/{} yet; alerts begin once you do", t.bot)
}

/// CLI setup: check the token, then wait for Start.
pub async fn telegram_connect(token: &str, progress: impl Fn(String)) -> Result<Telegram> {
    let token = token.trim().to_string();
    let bot = telegram_bot(&token).await?;
    progress(format!("Open t.me/{bot} in Telegram and press Start (or send it any message) — waiting up to 2 min…"));
    telegram_wait_chat(Telegram { token, chat_id: String::new(), on: true, bot }, 120).await
}

/// Check a webhook URL and post a test message with it.
pub async fn discord_connect(url: &str) -> Result<Discord> {
    let url = url.trim().to_string();
    if !url.starts_with("https://discord.com/api/webhooks/") && !url.starts_with("https://discordapp.com/api/webhooks/") {
        bail!("that is not a Discord webhook URL (https://discord.com/api/webhooks/…)");
    }
    let d = Discord { webhook: url, on: true };
    send_discord(&d, "✅ mt5 alerts are connected", "This channel will get the alerts you switch on.", "mt5").await?;
    Ok(d)
}

// ------------------------------------------------------------------ mt5 alert

#[derive(Debug, Clone, Subcommand)]
pub enum AlertCmd {
    /// Channels and events, and what is on
    Status,
    /// Connect a channel: telegram (bot token, then message the bot once), discord (webhook URL), mac
    Setup { channel: String },
    /// Switch on channels and/or events, e.g. `mt5 alert on telegram sl tp` (`all` = every event)
    On { items: Vec<String> },
    /// Switch off channels and/or events, e.g. `mt5 alert off mac open`
    Off { items: Vec<String> },
    /// `mt5 alert set disconnect 3m`: how long offline before "disconnected" goes out;
    /// `mt5 alert set device "Pi at home"`: this computer's name in messages
    Set { key: String, value: String },
    /// Send a test message to every channel that is on
    Test { message: Option<String> },
    /// Forget a channel and its token / webhook
    Remove { channel: String },
}

fn prompt_secret(label: &str) -> Result<String> {
    let v = rpassword::prompt_password(label).context("needs a terminal")?;
    let v = v.trim().to_string();
    if v.is_empty() {
        bail!("nothing entered");
    }
    Ok(v)
}

pub fn mask(s: &str) -> String {
    let n = s.chars().count();
    if n <= 8 { "****".into() } else { format!("{}…{}", s.chars().take(4).collect::<String>(), s.chars().skip(n - 4).collect::<String>()) }
}

pub fn parse_secs(v: &str) -> Result<u64> {
    let v = v.trim();
    let (num, mult) = match v.chars().last() {
        Some('s') => (&v[..v.len() - 1], 1),
        Some('m') => (&v[..v.len() - 1], 60),
        Some('h') => (&v[..v.len() - 1], 3600),
        _ => (v, 1),
    };
    Ok(num.parse::<u64>().with_context(|| format!("not a duration: {v} (e.g. 90s, 3m)"))? * mult)
}

fn print_status(c: &Config) {
    println!("Channels");
    for ch in CHANNELS {
        let (set, on) = c.channel(ch);
        let detail = match *ch {
            "telegram" => c.telegram.as_ref().map(|t| if t.chat_id.is_empty() { format!("bot {} → waiting: press Start in t.me/{}", mask(&t.token), t.bot) } else { format!("bot {} → chat {}", mask(&t.token), t.chat_id) }),
            "discord" => c.discord.as_ref().map(|d| format!("webhook {}", mask(&d.webhook))),
            _ => Some(if cfg!(target_os = "macos") { "macOS notification center".into() } else { "notify-send".into() }),
        };
        let state = if !set && *ch != "mac" { "not set up".to_string() } else if on { "on".into() } else { "off".into() };
        println!("  {} {:<9} {:<11} {}", if on { "●" } else { "○" }, ch, state, if set || *ch == "mac" { detail.unwrap_or_default() } else { format!("mt5 alert setup {ch}") });
    }
    println!("\nDevice  {}  (in every message; change: mt5 alert set device <name>)", c.device());
    println!("\nEvents");
    for (k, what, _) in EVENTS {
        let on = c.event_on(k);
        let extra = if *k == "disconnect" { format!(" (after {}s offline)", c.disconnect_after_s) } else { String::new() };
        println!("  {} {:<11} {what}{extra}", if on { "●" } else { "○" }, k);
    }
    if !c.any_channel_on() {
        println!("\nNo channel is on: nothing is sent. Start with `mt5 alert setup telegram` (or discord, mac).");
    }
}

pub async fn command(action: Option<AlertCmd>) -> Result<i32> {
    let mut c = load();
    match action.unwrap_or(AlertCmd::Status) {
        AlertCmd::Status => print_status(&c),
        AlertCmd::Setup { channel } => {
            match channel.as_str() {
                "telegram" => {
                    println!("1. In Telegram, talk to @BotFather: /newbot, pick a name; it gives you a token.");
                    let token = prompt_secret("2. Paste the bot token (hidden): ")?;
                    let t = telegram_connect(&token, |m| println!("{m}")).await?;
                    c.telegram = Some(t);
                    println!("Connected: the bot sent you a test message.");
                }
                "discord" => {
                    println!("In Discord: Server settings → Integrations → Webhooks → New Webhook → pick the channel → Copy Webhook URL.");
                    let url = prompt_secret("Paste the webhook URL (hidden): ")?;
                    c.discord = Some(discord_connect(&url).await?);
                    println!("Connected: a test message was posted to the channel.");
                }
                "mac" | "desktop" => {
                    send_desktop("✅ mt5 alerts are on", "Desktop notifications work.", "mt5").await?;
                    c.mac = Some(Mac { on: true });
                    println!("On. If no banner appeared, allow notifications for Script Editor in System Settings → Notifications.");
                }
                other => bail!("unknown channel {other:?}: telegram, discord or mac"),
            }
            save(&c)?;
        }
        AlertCmd::On { items } | AlertCmd::Off { items } if items.is_empty() => bail!("name channels and/or events: {} / {}", CHANNELS.join(" "), EVENTS.iter().map(|e| e.0).collect::<Vec<_>>().join(" ")),
        a @ (AlertCmd::On { .. } | AlertCmd::Off { .. }) => {
            let (on, items) = match a {
                AlertCmd::On { items } => (true, items),
                AlertCmd::Off { items } => (false, items),
                _ => unreachable!(),
            };
            for it in &items {
                let it = if it == "desktop" { "mac" } else { it.as_str() };
                if CHANNELS.contains(&it) {
                    if !c.set_channel(it, on) {
                        bail!("{it} is not set up yet: mt5 alert setup {it}");
                    }
                } else if it == "all" {
                    for (k, ..) in EVENTS {
                        c.set_event(k, on);
                    }
                } else if EVENTS.iter().any(|e| e.0 == it) {
                    c.set_event(it, on);
                } else {
                    bail!("unknown {it:?}: channels {} · events {} · all", CHANNELS.join(" "), EVENTS.iter().map(|e| e.0).collect::<Vec<_>>().join(" "));
                }
            }
            save(&c)?;
            print_status(&c);
        }
        AlertCmd::Set { key, value } => {
            match key.as_str() {
                "disconnect" => c.disconnect_after_s = parse_secs(&value)?.max(10),
                // e.g. "Pi at home": which computer a message came from
                "device" => c.device = Some(value.trim().chars().take(40).collect()).filter(|d: &String| !d.is_empty()),
                k => bail!("unknown setting {k:?} (disconnect, device)"),
            }
            save(&c)?;
            print_status(&c);
        }
        AlertCmd::Test { message } => {
            if !c.any_channel_on() {
                bail!("no channel is on: mt5 alert setup telegram (or discord, mac)");
            }
            let body = message.unwrap_or_else(|| "Test message: alerts work.".into());
            let mut failed = false;
            for (ch, r) in send_all(&c, "🔔 mt5 test", &body, "mt5").await {
                match r {
                    Ok(()) => println!("  ✓ {ch}"),
                    Err(e) => {
                        failed = true;
                        println!("  ✗ {e:#}");
                    }
                }
            }
            return Ok(if failed { 1 } else { 0 });
        }
        AlertCmd::Remove { channel } => {
            match channel.as_str() {
                "telegram" => c.telegram = None,
                "discord" => c.discord = None,
                "mac" | "desktop" => c.mac = None,
                other => bail!("unknown channel {other:?}"),
            }
            save(&c)?;
            println!("{channel} removed");
        }
    }
    Ok(0)
}


// ------------------------------------------------------------------ trade events

use mt5_client::{Deal, Position};

fn px(v: f64, digits: u32) -> String {
    if digits > 0 && digits < 10 { format!("{v:.*}", digits as usize) } else { format!("{v}") }
}

/// How a position was closed: the server's deal comment ("[sl 3650.20]", "[tp …]", "[so …]"),
/// else whether the price is at the stop or the target the position had.
fn close_kind(comment: &str, prev: Option<&Position>, price: f64) -> &'static str {
    let c = comment.trim_start().to_ascii_lowercase();
    if c.starts_with("[sl") {
        return "sl";
    }
    if c.starts_with("[tp") {
        return "tp";
    }
    if c.starts_with("[so") {
        return "stopout";
    }
    if let Some(p) = prev {
        let near = |lvl: f64| lvl > 0.0 && (price - lvl).abs() <= ((p.price_open - lvl).abs() * 0.15).max(price.abs() * 1e-5);
        if near(p.sl) {
            return "sl";
        }
        if near(p.tp) {
            return "tp";
        }
    }
    "close"
}

/// Who opened a position, from its order comment (EAs put their name there).
fn by(comment: &str) -> String {
    let c = comment.trim();
    if c.is_empty() || c.starts_with('[') {
        String::new()
    } else {
        format!(" · by {c}")
    }
}

/// Alert for an opening deal.
pub fn opened(label: &str, d: &Deal, p: &Position, note: Option<String>) {
    let dg = p.digits;
    let lvl = |v: f64| if v > 0.0 { px(v, dg) } else { "—".into() };
    notify(
        label,
        "open",
        format!("🟢 Opened {} {} {}", p.side, d.volume, d.symbol),
        format!("at {} · SL {} · TP {} · #{}{}{}", px(d.price, dg), lvl(p.sl), lvl(p.tp), p.ticket, by(&p.comment), note.map(|n| format!("\n📝 {n}")).unwrap_or_default()),
    );
}

/// Alert for a closing deal; `prev` is the position as it was before (its SL/TP and side).
pub fn closed(label: &str, d: &Deal, prev: Option<&Position>, ccy: &str, offline: bool) {
    let kind = close_kind(&d.comment, prev, d.price);
    let dg = prev.map_or(0, |p| p.digits);
    // the closing deal is the opposite side of the position
    let side = prev.map(|p| p.side).unwrap_or(if d.side == "SELL" { "BUY" } else if d.side == "BUY" { "SELL" } else { d.side });
    let head = match kind {
        "sl" => "🛑 Stop loss hit".to_string(),
        "tp" => "🎯 Take profit hit".to_string(),
        "stopout" => "⚠️ Stop out".to_string(),
        _ => format!("{} Closed", if d.profit >= 0.0 { "✅" } else { "🔻" }),
    };
    let open = prev.map(|p| format!(" (open {})", px(p.price_open, dg))).unwrap_or_default();
    notify(
        label,
        kind,
        format!("{head} — {} {}", d.symbol, if offline { "(while offline)" } else { "" }).trim_end().to_string(),
        format!("{side} {} closed at {}{open} · P/L {:+.2} {ccy} · #{}{}", d.volume, px(d.price, dg), d.profit, d.position_id, by(prev.map_or("", |p| p.comment.as_str()))),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pos(side: &'static str, open: f64, sl: f64, tp: f64) -> Position {
        Position { ticket: 1, symbol: "XAUUSDc".into(), side, volume: 0.01, price_open: open, price_current: open, sl, tp, profit: 0.0, time_open: 0, time_update: 0, comment: String::new(), contract_size: 100.0, digits: 3 }
    }

    #[test]
    fn close_kinds() {
        assert_eq!(close_kind("[sl 3640.000]", None, 3640.0), "sl");
        assert_eq!(close_kind("[tp 3700.000]", None, 3700.0), "tp");
        assert_eq!(close_kind("[so 45.20%/...]", None, 3600.0), "stopout");
        let p = pos("BUY", 3650.0, 3640.0, 3700.0);
        assert_eq!(close_kind("", Some(&p), 3639.6), "sl"); // slipped a little
        assert_eq!(close_kind("", Some(&p), 3700.2), "tp");
        assert_eq!(close_kind("", Some(&p), 3660.0), "close");
        assert_eq!(close_kind("", None, 3660.0), "close");
    }

    #[test]
    fn ea_events() {
        assert_eq!(ea_event("BUY 0.01 XAUUSDc at 3650 SL 3640 (risk 10 = 1.5 ATR) — order #5"), Some("ea"));
        assert_eq!(ea_event("DRY RUN: would BUY 0.01 XAUUSDc at 3650"), Some("ea"));
        assert_eq!(ea_event("trailing #5: SL 3640 → 3655"), Some("trail"));
        assert_eq!(ea_event("trailing #5 to 3655 rejected: INVALID_STOPS "), Some("ea_error"));
        assert_eq!(ea_event("SELL rejected: NO_MONEY "), Some("ea_error"));
        assert_eq!(ea_event("paused: connection lost; retrying"), Some("ea_error"));
        assert_eq!(ea_event("bar 2026-12-01 07:00 closed 3650.26: no signal"), None);
        assert_eq!(ea_event("waiting for the next H1 bar"), None);
        assert_eq!(ea_event("closed #5 at 3660 — profit +10.00"), None); // the deal alert says it
    }

    #[test]
    fn events_toggle_and_defaults() {
        let mut c = Config::default();
        assert!(c.event_on("sl") && !c.event_on("trail"));
        c.set_event("trail", true);
        c.set_event("sl", false);
        assert!(c.event_on("trail") && !c.event_on("sl"));
        c.set_event("sl", true);
        assert!(!c.events.contains_key("sl")); // back to default: not stored
        assert!(!c.set_channel("telegram", true)); // not set up
        assert!(c.set_channel("mac", true) && c.any_channel_on());
        assert_eq!(parse_secs("3m").unwrap(), 180);
        assert_eq!(parse_secs("90s").unwrap(), 90);
    }
}

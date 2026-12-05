//! Background session, the way the MT5 terminal works: log in once, stay connected (keepalive,
//! reconnect on drop), and serve later commands over a Unix socket.
//!
//! One daemon per account: `~/.config/mt5-rust/run/<login>@<server>.sock` (directory 0700,
//! socket 0600, so only this user can drive it). The password is needed only to start it.
//!
//! Wire format: the client sends one JSON line `{"op":"exec","argv":[..],"live":bool}` (or
//! `status` / `stop`), the daemon answers with JSON lines and ends with `{"__exit":code}`.

use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Parser;
use mt5_client::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::RwLock;

use crate::{creds, exec, is_trade, login_session, now, Cli, Creds, Ctx, DaemonCmd, Out};

#[derive(Serialize, Deserialize)]
struct Req {
    op: String,
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    live: bool,
}

fn run_dir() -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/tmp"));
    std::env::var_os("MT5_RUN_DIR").map(PathBuf::from).unwrap_or_else(|| home.join(".config/mt5-rust/run"))
}

fn key(server: &str, login: u64) -> String {
    let s: String = server.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' }).collect();
    format!("{login}@{s}")
}

fn sock_path(c: &Creds) -> PathBuf {
    run_dir().join(format!("{}.sock", key(&c.server, c.login)))
}

fn lock_path_of(sock: &std::path::Path) -> PathBuf {
    sock.with_extension("lock")
}

/// Hold `<key>.lock` for the life of the daemon: the one way to know a session owns this account
/// (two daemons would both resume the account's EAs and trade twice).
fn take_lock(sock: &std::path::Path) -> Result<Option<std::fs::File>> {
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(lock_path_of(sock))?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}

fn log_path(c: &Creds) -> PathBuf {
    run_dir().join(format!("{}.log", key(&c.server, c.login)))
}

fn ensure_run_dir() -> Result<()> {
    let d = run_dir();
    std::fs::create_dir_all(&d)?;
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// argv to replay inside the daemon, without secrets or local-only flags.
fn forward_argv() -> Vec<String> {
    let mut out = vec![];
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--password" | "--env-file" => {
                it.next();
            }
            x if x.starts_with("--password=") || x.starts_with("--env-file=") => {}
            // the session runs in another directory: hand it script files by full path
            x if x.ends_with(".eas") && std::path::Path::new(x).is_relative() && std::path::Path::new(x).exists() => {
                out.push(std::fs::canonicalize(x).map(|p| p.to_string_lossy().into_owned()).unwrap_or(a))
            }
            _ => out.push(a),
        }
    }
    out
}

// ------------------------------------------------------------------ client side

/// Run the command through this account's daemon, starting it first if needed.
pub async fn forward(cli: &Cli) -> Result<i32> {
    let c = creds(cli)?;
    let stream = match UnixStream::connect(sock_path(&c)).await {
        Ok(s) => s,
        Err(_) => {
            start_background(&c).await?;
            UnixStream::connect(sock_path(&c)).await.context("daemon started but its socket is not answering")?
        }
    };
    call(stream, &Req { op: "exec".into(), argv: forward_argv(), live: cli.live }, Out::stdout(cli)).await
}

async fn connect_or_start(c: &Creds) -> Result<UnixStream> {
    match UnixStream::connect(sock_path(c)).await {
        Ok(s) => Ok(s),
        Err(_) => {
            start_background(c).await?;
            UnixStream::connect(sock_path(c)).await.context("daemon started but its socket is not answering")
        }
    }
}

/// Make sure this account's session is up (starting it if needed).
pub async fn ensure(c: &Creds) -> Result<()> {
    connect_or_start(c).await.map(drop)
}

/// Run one command in the session (`argv` as typed after `mt5`) and collect its JSON values.
/// An `{"error":..}` reply becomes `Err`.
pub async fn run_json(c: &Creds, argv: Vec<String>, live: bool) -> Result<(Vec<Value>, i32)> {
    let s = connect_or_start(c).await?;
    let (r, mut w) = s.into_split();
    w.write_all(format!("{}\n", serde_json::to_string(&Req { op: "exec".into(), argv, live })?).as_bytes()).await?;
    let mut lines = BufReader::new(r).lines();
    let mut vals = vec![];
    while let Some(line) = lines.next_line().await? {
        let v: Value = serde_json::from_str(&line)?;
        if let Some(code) = v.get("__exit").and_then(Value::as_i64) {
            if let Some(e) = vals.iter().find_map(|v: &Value| v.get("error").and_then(Value::as_str)) {
                bail!("{e}");
            }
            return Ok((vals, code as i32));
        }
        vals.push(v);
    }
    bail!("session closed the connection")
}

/// Start a streaming command (`ticks`, `watch`) in the session; values arrive on the channel until
/// the returned task is aborted or the session ends.
pub async fn open_stream(c: &Creds, argv: Vec<String>, tx: tokio::sync::mpsc::UnboundedSender<Value>) -> Result<tokio::task::JoinHandle<()>> {
    let s = connect_or_start(c).await?;
    let (r, mut w) = s.into_split();
    w.write_all(format!("{}\n", serde_json::to_string(&Req { op: "exec".into(), argv, live: false })?).as_bytes()).await?;
    Ok(tokio::spawn(async move {
        let _w = w; // closing it tells the session to stop the stream
        let mut lines = BufReader::new(r).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            match serde_json::from_str::<Value>(&line) {
                Ok(v) if v.get("__exit").is_some() => break,
                Ok(v) => {
                    if tx.send(v).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    }))
}

/// Every running session: (server, login, pid).
pub async fn sessions() -> Vec<(String, u64, u32)> {
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(run_dir()) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "sock") {
                if let Some(v) = status_at(&p).await {
                    if let (Some(s), Some(l), Some(pid)) = (v["server"].as_str(), v["login"].as_u64(), v["pid"].as_u64()) {
                        out.push((s.to_string(), l, pid as u32));
                    }
                }
            }
        }
    }
    out
}

/// Is a session running for this account?
pub async fn running(c: &Creds) -> bool {
    UnixStream::connect(sock_path(c)).await.is_ok()
}

/// Stop this account's session if one is running.
/// Stop the account's session and wait (up to 15 s) until it has let go of the account, so a
/// command right after starts a fresh session instead of finding the old one on its way out.
pub async fn stop(c: &Creds) -> bool {
    let stopped = ask(c, "stop").await.is_some();
    if stopped {
        let sock = sock_path(c);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while tokio::time::Instant::now() < deadline {
            if matches!(take_lock(&sock), Ok(Some(_))) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    stopped
}

async fn call(stream: UnixStream, req: &Req, mut out: Out) -> Result<i32> {
    let (r, mut w) = stream.into_split();
    w.write_all(format!("{}\n", serde_json::to_string(req)?).as_bytes()).await?;
    // keep `w` open: the daemon ends a stream when this side closes
    let mut lines = BufReader::new(r).lines();
    while let Some(line) = lines.next_line().await? {
        let v: Value = serde_json::from_str(&line).context("bad reply from daemon")?;
        if let Some(code) = v.get("__exit").and_then(Value::as_i64) {
            return Ok(code as i32);
        }
        if out.emit(&v).await.is_err() {
            return Ok(0); // our stdout closed (e.g. `| head`)
        }
    }
    drop(w);
    bail!("daemon closed the connection (see {})", run_dir().display())
}

async fn ask(c: &Creds, op: &str) -> Option<Value> {
    let s = UnixStream::connect(sock_path(c)).await.ok()?;
    let (r, mut w) = s.into_split();
    w.write_all(format!("{}\n", serde_json::to_string(&Req { op: op.into(), argv: vec![], live: false }).ok()?).as_bytes()).await.ok()?;
    let mut lines = BufReader::new(r).lines();
    let first = lines.next_line().await.ok()??;
    serde_json::from_str(&first).ok()
}

async fn start_background(c: &Creds) -> Result<()> {
    let pw = crate::password_now(c);
    let pw = pw.as_deref().with_context(|| std::env::var("MT5_KEYCHAIN_ERROR").unwrap_or_else(|_| format!("no session running for {} and no MT5_PASSWORD to start one", key(&c.server, c.login))))?;
    ensure_run_dir()?;
    // keep one old log; a daemon that runs for weeks must not grow it without bound
    if std::fs::metadata(log_path(c)).is_ok_and(|m| m.len() > 5 << 20) {
        let _ = std::fs::rename(log_path(c), log_path(c).with_extension("log.1"));
    }
    let log = std::fs::OpenOptions::new().create(true).append(true).mode(0o600).open(log_path(c))?;
    let mut cmd = std::process::Command::new(crate::exe()?);
    cmd.args(["daemon", "run"])
        .env("MT5_SERVER", &c.server)
        .env("MT5_LOGIN", c.login.to_string())
        .env("MT5_PASSWORD", pw) // env, not argv: not visible in `ps`
        .env_remove("MT5_ALLOW_LIVE")
        .env_remove("MT5_NO_DAEMON")
        .env_remove("MT5_ACCOUNT") // would make the child load another saved account over these
        .current_dir("/") // no project .env, and do not pin the caller's volume
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(log)
        .process_group(0); // own process group: Ctrl-C in this shell does not reach it
    let mut child = cmd.spawn().context("could not start the background session")?;
    let mut respawns = 0;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(150)).await;
        if UnixStream::connect(sock_path(c)).await.is_ok() {
            return Ok(());
        }
        if let Some(status) = child.try_wait()? {
            let tail = std::fs::read_to_string(log_path(c)).unwrap_or_default();
            if !status.success() && tail.lines().rev().take(8).any(|l| l.contains("already running for")) {
                // ours stepped aside for a session holding the account: wait for it — unless that
                // one was on its way out (stopping) and the account is free again: start ours
                if respawns < 5 && matches!(take_lock(&sock_path(c)), Ok(Some(_))) {
                    respawns += 1;
                    child = cmd.spawn().context("could not start the background session")?;
                }
                continue;
            }
            let last: Vec<&str> = tail.lines().rev().take(3).collect();
            bail!("background session exited ({status}): {}", last.into_iter().rev().collect::<Vec<_>>().join(" | "));
        }
    }
    bail!("background session did not come up in 40s (log: {})", log_path(c).display())
}

pub async fn command(cli: &Cli, action: DaemonCmd) -> Result<i32> {
    let mut out = Out::stdout(cli);
    if let DaemonCmd::List = action {
        let mut all = vec![];
        if let Ok(rd) = std::fs::read_dir(run_dir()) {
            for e in rd.flatten() {
                let p = e.path();
                if p.extension().is_some_and(|x| x == "sock") {
                    match status_at(&p).await {
                        Some(v) => all.push(v),
                        // only a socket nobody holds the lock for is stale; a busy daemon is not
                        None => match take_lock(&p) {
                            Ok(Some(_lock)) => {
                                let _ = std::fs::remove_file(&p);
                            }
                            _ => all.push(json!({ "socket": p, "running": true, "error": "not answering" })),
                        },
                    }
                }
            }
        }
        out.emit(&Value::Array(all)).await?;
        return Ok(0);
    }
    let c = creds(cli)?;
    match action {
        DaemonCmd::Run => serve(c).await,
        DaemonCmd::Start => {
            if ask(&c, "status").await.is_none() {
                start_background(&c).await?;
            }
            out.emit(&ask(&c, "status").await.context("daemon not answering")?).await?;
            Ok(0)
        }
        DaemonCmd::Status => {
            out.emit(&ask(&c, "status").await.unwrap_or_else(|| json!({ "running": false, "socket": sock_path(&c) }))).await?;
            Ok(0)
        }
        DaemonCmd::Stop => {
            out.emit(&ask(&c, "stop").await.unwrap_or_else(|| json!({ "running": false }))).await?;
            Ok(0)
        }
        DaemonCmd::Restart => {
            let v = restart(&c).await?;
            out.emit(&v).await?;
            Ok(0)
        }
        DaemonCmd::List => unreachable!(),
    }
}

/// Restart a running session on the current program file without logging in from scratch
/// (it keeps its password). Errors if there is none, or it is too old to know how.
pub async fn restart(c: &Creds) -> Result<Value> {
    let before = ask(c, "status").await.context("no session running")?;
    let old_uptime = before["uptime_s"].as_i64().unwrap_or(0);
    let v = ask(c, "restart").await.context("session not answering")?;
    if v["restarting"].as_bool() != Some(true) {
        bail!("this session's version cannot restart itself: {}", v["error"].as_str().unwrap_or("unknown"));
    }
    for _ in 0..400 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        if let Some(s) = ask(c, "status").await {
            // the same pid comes back (exec): a fresh uptime tells the new start
            if s["uptime_s"].as_i64().unwrap_or(i64::MAX) < old_uptime.max(1) {
                return Ok(s);
            }
        }
    }
    bail!("the session did not come back within a minute (log: {})", log_path(c).display())
}

async fn status_at(p: &std::path::Path) -> Option<Value> {
    let s = UnixStream::connect(p).await.ok()?;
    let (r, mut w) = s.into_split();
    w.write_all(b"{\"op\":\"status\"}\n").await.ok()?;
    let line = BufReader::new(r).lines().next_line().await.ok()??;
    serde_json::from_str(&line).ok()
}

// ------------------------------------------------------------------ daemon side

struct State {
    creds: Creds,
    password: String,
    client: RwLock<Option<Arc<Client>>>,
    trade_lock: Arc<tokio::sync::Mutex<()>>,
    started: i64,
    reconnects: AtomicU32,
    /// Set when the server rejects the password: never retried, so a bad password cannot lock the account.
    fatal: StdMutex<Option<String>>,
    /// last failed login: when, why, and whether the server rejected the login itself
    last_fail: StdMutex<Option<(std::time::Instant, String, bool)>>,
    /// this password has logged in before: a later rejection is most likely the broker's
    /// maintenance (Exness rejects every login for a while on weekends), so it is retried slowly
    ever_ok: std::sync::atomic::AtomicBool,
    rejected_since: StdMutex<Option<std::time::Instant>>,
    ea: std::sync::OnceLock<Arc<crate::ea::Host>>,
    guards: std::sync::OnceLock<Arc<crate::guard::Guards>>,
}

/// After a password that worked is rejected: wait this long between tries (few enough that the
/// broker never locks the account), and give up after this long.
const REJECTED_RETRY: Duration = Duration::from_secs(300);
const REJECTED_GIVE_UP: Duration = Duration::from_secs(48 * 3600);

impl State {
    /// The live session, reconnecting if the old one dropped.
    async fn client(&self) -> Result<Arc<Client>> {
        if let Some(c) = self.client.read().await.as_ref().filter(|c| !c.is_closed()) {
            return Ok(c.clone());
        }
        if let Some(f) = self.fatal.lock().unwrap().clone() {
            bail!("{f}");
        }
        // a login just failed: answer at once instead of every caller (TUI polls each second)
        // queueing up for another full login; the watcher keeps retrying with backoff
        if let Some((at, e, rejected)) = self.last_fail.lock().unwrap().as_ref() {
            if *rejected && at.elapsed() < REJECTED_RETRY {
                let next = REJECTED_RETRY.saturating_sub(at.elapsed()).as_secs();
                bail!("the server is rejecting the login ({e}); next try in {next}s");
            }
            if at.elapsed() < Duration::from_secs(4) {
                bail!("reconnecting to the server ({e})");
            }
        }
        let mut slot = self.client.write().await;
        if let Some(c) = slot.as_ref().filter(|c| !c.is_closed()) {
            return Ok(c.clone());
        }
        match login_session(&self.creds.server, self.creds.login, &self.password).await {
            Ok(c) => {
                if slot.is_some() {
                    self.reconnects.fetch_add(1, Ordering::SeqCst);
                    tracing::info!("reconnected to {}", c.host());
                } else {
                    let a = c.cached_account();
                    tracing::info!(host = c.host(), demo = a.as_ref().map(|a| a.is_demo), "logged in");
                }
                *slot = Some(c.clone());
                *self.last_fail.lock().unwrap() = None;
                *self.rejected_since.lock().unwrap() = None;
                self.ever_ok.store(true, Ordering::SeqCst);
                Ok(c)
            }
            Err(e) => {
                let rejected = matches!(e.downcast_ref::<mt5_client::Error>(), Some(mt5_client::Error::LoginFailed(_)));
                *self.last_fail.lock().unwrap() = Some((std::time::Instant::now(), format!("{e:#}"), rejected));
                if rejected {
                    let since = *self.rejected_since.lock().unwrap().get_or_insert_with(std::time::Instant::now);
                    if !self.ever_ok.load(Ordering::SeqCst) {
                        let msg = format!("login rejected by the server ({e:#}); not retrying. Fix the password, then `mt5 daemon stop` and run again");
                        *self.fatal.lock().unwrap() = Some(msg);
                    } else if since.elapsed() >= REJECTED_GIVE_UP {
                        let msg = format!("the server has rejected the login for {} ({e:#}); stopped retrying. If the password changed: `mt5 daemon stop` and run again", fmt_dur(since.elapsed()));
                        *self.fatal.lock().unwrap() = Some(msg);
                    }
                }
                Err(e)
            }
        }
    }

    async fn status(&self) -> Value {
        // never wait behind a login in progress: status must answer at once
        let (c, logging_in) = match self.client.try_read() {
            Ok(g) => (g.clone(), false),
            Err(_) => (None, true),
        };
        json!({
            "logging_in": logging_in,
            "running": true,
            "pid": std::process::id(),
            "server": self.creds.server,
            "login": self.creds.login,
            "host": c.as_ref().map(|c| c.host().to_string()),
            "connected": c.as_ref().is_some_and(|c| !c.is_closed()),
            "uptime_s": now() - self.started,
            "reconnects": self.reconnects.load(Ordering::SeqCst),
            "account": c.as_ref().and_then(|c| c.cached_account()),
            "error": self.fatal.lock().unwrap().clone(),
        })
    }
}

async fn serve(c: Creds) -> Result<i32> {
    let password = c.password.clone().context("MT5_PASSWORD is required to start the session")?;
    ensure_run_dir()?;
    let path = sock_path(&c);
    // before logging in: concurrent starts must not each log in (or each fail a bad password)
    let Some(_lock) = take_lock(&path)? else {
        bail!("already running for {} ({})", key(&c.server, c.login), path.display());
    };
    let _ = std::fs::remove_file(&path); // left by a session that died; we hold the lock
    let st = Arc::new(State { creds: c, password, client: RwLock::new(None), trade_lock: Default::default(), started: now(), reconnects: AtomicU32::new(0), fatal: StdMutex::new(None), last_fail: StdMutex::new(None), ever_ok: Default::default(), rejected_since: StdMutex::new(None), ea: Default::default(), guards: Default::default() });
    st.client().await?; // fail fast on a bad login, before anyone can connect
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    tracing::info!("serving on {}", path.display());
    {
        let s2 = st.clone();
        let get: crate::ea::ClientFn = Arc::new(move || {
            let s = s2.clone();
            Box::pin(async move { s.client().await })
        });
        let host = crate::ea::Host::new(&key(&st.creds.server, st.creds.login), get.clone(), st.trade_lock.clone());
        host.resume();
        let _ = st.ea.set(host);
        let _ = st.guards.set(crate::guard::Guards::new(&key(&st.creds.server, st.creds.login), get, st.trade_lock.clone()));
    }

    let label = crate::alerts::account_label(&st.creds.server, st.creds.login);
    let trades = tokio::spawn(trade_alerts(st.clone(), label.clone()));
    let prices = tokio::spawn(price_alerts(st.clone(), label.clone()));
    // reconnect in the background so the session is warm when the next command arrives
    let watcher = {
        let st = st.clone();
        tokio::spawn(async move {
            let mut backoff = 5u64;
            // offline since, and whether "disconnected" went out
            let mut down_since: Option<std::time::Instant> = None;
            let mut told = false;
            let mut told_fatal = false;
            let mut told_rejected = false;
            loop {
                tokio::time::sleep(Duration::from_secs(backoff)).await;
                let down = st.client.read().await.as_ref().map_or(true, |c| c.is_closed());
                if !down {
                    if let Some(at) = down_since.take() {
                        if told {
                            crate::alerts::notify(&label, "disconnect", "🔌 Back online".into(), format!("reconnected after {}", fmt_dur(at.elapsed())));
                        }
                    }
                    told = false;
                    told_rejected = false;
                    backoff = 5;
                    continue;
                }
                let since = *down_since.get_or_insert_with(std::time::Instant::now);
                if let Some(f) = st.fatal.lock().unwrap().clone() {
                    if !told_fatal {
                        crate::alerts::notify(&label, "disconnect", "⛔ Session stopped trading".into(), f);
                        told_fatal = true;
                    }
                    backoff = 5;
                    continue;
                }
                if !told && since.elapsed().as_secs() >= crate::alerts::load().disconnect_after_s {
                    crate::alerts::notify(&label, "disconnect", "🔌 Connection lost".into(), format!("offline for {}; reconnecting…", fmt_dur(since.elapsed())));
                    told = true;
                }
                tracing::warn!("connection lost, reconnecting");
                match st.client().await {
                    Ok(_) => backoff = 5,
                    Err(e) => {
                        tracing::warn!("reconnect failed: {e:#}");
                        backoff = (backoff * 2).min(60);
                        let rejected = st.rejected_since.lock().unwrap().is_some();
                        if rejected && !told_rejected && st.fatal.lock().unwrap().is_none() {
                            crate::alerts::notify(&label, "disconnect", "🔐 Login rejected, retrying".into(), format!(
                                "the server refused the login that worked before (often broker maintenance); trying again every {} min for up to {} h. EAs wait meanwhile",
                                REJECTED_RETRY.as_secs() / 60, REJECTED_GIVE_UP.as_secs() / 3600));
                            told_rejected = true;
                        }
                    }
                }
            }
        })
    };

    use tokio::signal::unix::{signal, SignalKind};
    let (mut term, mut int, mut hup) = (signal(SignalKind::terminate())?, signal(SignalKind::interrupt())?, signal(SignalKind::hangup())?);
    // true: start again on the program file as it is now (after an update), keeping the login
    let (stop_tx, mut stop_rx) = tokio::sync::mpsc::channel::<bool>(1);
    let mut restart = false;
    loop {
        tokio::select! {
            a = listener.accept() => match a {
                Ok((s, _)) => { tokio::spawn(handle(st.clone(), s, stop_tx.clone())); }
                Err(e) => {
                    tracing::warn!("accept: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await; // e.g. out of fds: do not spin
                }
            },
            _ = term.recv() => break,
            _ = int.recv() => break,
            _ = hup.recv() => {} // survive the terminal that started us closing
            r = stop_rx.recv() => {
                restart = r.unwrap_or(false);
                break;
            }
        }
    }
    watcher.abort();
    trades.abort();
    prices.abort();
    let _ = std::fs::remove_file(&path); // no new commands from here on
    // let an order that is being sent (CLI or EA) finish before the process exits
    let held = tokio::time::timeout(Duration::from_secs(40), st.trade_lock.lock()).await;
    if held.is_err() {
        tracing::warn!("stopping with a trade still in progress");
    }
    if let Some(h) = st.ea.get() {
        h.shutdown(); // while we hold the trade lock: no EA is mid-order
    }
    drop(held);
    if let Some(c) = st.client.read().await.clone() {
        c.logout().await;
    }
    tracing::info!("stopped");
    if restart {
        // the same process (and its password, in the environment) on the new program: no
        // Keychain read and no password prompt after an update
        drop(_lock);
        use std::os::unix::process::CommandExt;
        let exe = crate::exe()?;
        tracing::info!("restarting on {}", exe.display());
        let e = std::process::Command::new(exe).args(["daemon", "run"]).exec();
        tracing::error!("restart failed: {e}");
    }
    Ok(0)
}

fn fmt_dur(d: Duration) -> String {
    let s = d.as_secs();
    if s < 120 { format!("{s}s") } else if s < 7200 { format!("{} min", s / 60) } else { format!("{:.1} h", s as f64 / 3600.0) }
}

/// Follow the account's deals and send open / close / SL / TP / stop-out alerts. After a
/// reconnect, positions that vanished while offline are looked up in history.
/// Alerts armed on chart lines (✎ Draw → 🔔 Alert) by this account: watch the price of their
/// symbols and notify once when it crosses one, then disarm it (like TradingView's "once").
async fn price_alerts(st: Arc<State>, label: String) {
    use std::collections::HashMap;
    let me = format!("{}@{}", st.creds.login, st.creds.server);
    // last bid per symbol: a cross needs a price on each side of the line
    let mut last: HashMap<String, f64> = HashMap::new();
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let Ok(all) = crate::draw::load_all() else { continue };
        let mine: Vec<(String, crate::draw::Drawing)> = all.into_iter().flat_map(|(sym, v)| v.into_iter().filter(|d| d.alert.as_deref() == Some(me.as_str())).map(move |d| (sym.clone(), d))).collect();
        last.retain(|s, _| mine.iter().any(|(m, _)| m == s));
        if mine.is_empty() {
            continue;
        }
        let Some(c) = st.client.read().await.clone().filter(|c| !c.is_closed()) else {
            last.clear(); // after a gap, start over instead of comparing with a stale price
            continue;
        };
        let mut syms: Vec<&String> = mine.iter().map(|(s, _)| s).collect();
        syms.dedup();
        for sym in syms {
            // subscribes on first use, then answers from the latest tick
            let Ok(q) = c.quote(sym, Duration::from_secs(5)).await else { continue };
            let Some(prev) = last.insert(sym.clone(), q.bid) else { continue };
            for (_, d) in mine.iter().filter(|(s, _)| s == sym) {
                let Some(level) = d.level_at(q.time_ms / 1000) else { continue };
                let up = prev < level && q.bid >= level;
                if !(up || (prev > level && q.bid <= level)) {
                    continue;
                }
                let dg = c.symbol(sym).await.map_or(5, |s| s.digits) as usize;
                let what = if d.tool == crate::draw::Tool::HLine { "line" } else { "trend line" };
                crate::alerts::notify(
                    &label,
                    "price",
                    format!("🔔 {sym} {} {level:.dg$}", if up { "crossed up through" } else { "crossed down through" }),
                    format!("bid {:.dg$} (was {prev:.dg$}) · {what} alert, now off", q.bid),
                );
                tracing::info!("price alert: {sym} crossed {level} (bid {} was {prev})", q.bid);
                // once: disarm it (the chart shows it as a plain line again)
                let d = d.clone();
                let _ = crate::draw::update(sym, |v| {
                    if let Some(x) = v.iter_mut().find(|x| **x == d) {
                        x.alert = None;
                    }
                });
            }
        }
    }
}

async fn trade_alerts(st: Arc<State>, label: String) {
    use mt5_client::proto::{cmd, records};
    use std::collections::{HashMap, HashSet, VecDeque};
    let mut known: HashMap<i64, mt5_client::Position> = HashMap::new();
    let mut seen: (HashSet<i64>, VecDeque<i64>) = Default::default();
    let mut first = true;
    loop {
        let Some(c) = st.client.read().await.clone().filter(|c| !c.is_closed()) else {
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        };
        let mut rx = c.raw_pushes(); // before the snapshot: nothing in between is missed
        let ccy = c.cached_account().map(|a| a.currency).unwrap_or_default();
        match c.positions_and_orders().await {
            Ok((pos, _)) => {
                let cur: HashMap<i64, mt5_client::Position> = pos.into_iter().map(|p| (p.ticket, p)).collect();
                let gone: Vec<mt5_client::Position> = known.values().filter(|p| !cur.contains_key(&p.ticket)).cloned().collect();
                if !first && !gone.is_empty() {
                    let t = now();
                    if let Ok((deals, _)) = c.history(t - 3 * 86400, t + 86400).await {
                        for p in &gone {
                            for d in deals.iter().filter(|d| d.position_id == p.ticket && matches!(d.entry, 1 | 3)) {
                                if seen.0.insert(d.ticket) {
                                    seen.1.push_back(d.ticket);
                                    crate::alerts::closed(&label, d, Some(p), &ccy, true);
                                }
                            }
                        }
                    }
                }
                known = cur;
                first = false;
            }
            Err(e) => {
                tracing::warn!("alerts: positions: {e:#}");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        }
        loop {
            let f = match tokio::time::timeout(Duration::from_secs(20), rx.recv()).await {
                Ok(Ok(f)) => f,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(_)) => break,
                Err(_) if c.is_closed() => break,
                Err(_) => continue,
            };
            if f.cmd != cmd::TRADE_TRANSACTION {
                continue;
            }
            let Ok(txs) = records::transactions(&f.payload) else { continue };
            for t in txs {
                let records::Transaction::Deal { deal, position, .. } = t else { continue };
                let Some(d) = deal.filter(|d| d.ticket != 0 && !d.symbol.is_empty()) else {
                    // SL/TP modified (no deal): remember the new levels
                    if position.ticket != 0 && position.volume > 0.0 {
                        known.insert(position.ticket, position);
                    }
                    continue;
                };
                if !seen.0.insert(d.ticket) {
                    continue;
                }
                seen.1.push_back(d.ticket);
                if seen.1.len() > 500 {
                    if let Some(old) = seen.1.pop_front() {
                        seen.0.remove(&old);
                    }
                }
                if d.entry == 0 {
                    // the note is saved right after the order's answer: give it a moment
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let note = crate::agent::note_of(&crate::agent::acct_key(&c), position.ticket).or_else(|| crate::agent::note_of(&crate::agent::acct_key(&c), d.order));
                    crate::alerts::opened(&label, &d, &position, note);
                    known.insert(position.ticket, position);
                } else {
                    let prev = known.get(&d.position_id).cloned();
                    crate::alerts::closed(&label, &d, prev.as_ref(), &ccy, false);
                    if position.volume > 0.0 && position.ticket != 0 {
                        known.insert(position.ticket, position); // partly closed
                    } else {
                        known.remove(&d.position_id);
                    }
                }
            }
        }
    }
}

async fn handle(st: Arc<State>, s: UnixStream, stop: tokio::sync::mpsc::Sender<bool>) {
    let (r, w) = s.into_split();
    let mut lines = BufReader::new(r).lines();
    let mut out = Out::Sock(w);
    let Ok(Some(line)) = lines.next_line().await else { return };
    let code = match serde_json::from_str::<Req>(&line) {
        Err(e) => fail(&mut out, anyhow::anyhow!("bad request: {e}")).await,
        Ok(req) => match req.op.as_str() {
            "status" => {
                let _ = out.emit(&st.status().await).await;
                0
            }
            "stop" => {
                let _ = out.emit(&json!({ "running": false, "stopped": true })).await;
                let _ = stop.send(false).await;
                0
            }
            "restart" => {
                let _ = out.emit(&json!({ "restarting": true, "pid": std::process::id() })).await;
                let _ = stop.send(true).await;
                0
            }
            "exec" => {
                match Cli::try_parse_from(std::iter::once("mt5".to_string()).chain(req.argv)) {
                    Err(e) => fail(&mut out, anyhow::anyhow!("{}", e.to_string().trim())).await,
                    Ok(cli) => match st.client().await {
                        Err(e) => fail(&mut out, e).await,
                        Ok(client) => {
                            let ctx = Ctx { client, live: req.live, trade_lock: st.trade_lock.clone(), ea: st.ea.get().cloned(), guards: st.guards.get().cloned() };
                            let Some(cmd) = cli.cmd.as_ref() else {
                                let _ = out.emit(&json!({ "error": "no command" })).await;
                                let _ = out.emit(&json!({ "__exit": 1 })).await;
                                return;
                            };
                            let res = if is_trade(cmd) {
                                // never abandon an order half-way because the caller hung up
                                exec(cmd, &ctx, &mut out).await
                            } else {
                                tokio::select! {
                                    r = exec(cmd, &ctx, &mut out) => r,
                                    _ = async { while let Ok(Some(_)) = lines.next_line().await {} } => return, // caller hung up
                                }
                            };
                            match res {
                                Ok(c) => c,
                                Err(e) => fail(&mut out, e).await,
                            }
                        }
                    },
                }
            }
            op => fail(&mut out, anyhow::anyhow!("unknown op {op}")).await,
        },
    };
    let _ = out.emit(&json!({ "__exit": code })).await;
}

async fn fail(out: &mut Out, e: anyhow::Error) -> i32 {
    let _ = out.emit(&json!({ "error": format!("{e:#}") })).await;
    1
}

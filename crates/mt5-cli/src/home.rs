//! `mt5` with no command: the add-account wizard on first use, otherwise the trading screen of
//! the last used account. The screen can switch accounts or start the wizard again.

use std::io::{BufRead, IsTerminal, Write};

use anyhow::{bail, Context, Result};
use clap::CommandFactory;
use mt5_client::discovery;

use crate::{accounts, tui, Cli, Out};

pub async fn run(cli: &Cli, symbol: Option<String>, tf: Option<String>, watch: Vec<String>) -> Result<i32> {
    if std::env::var_os("MT5_TUI_SNAPSHOT").is_none() && (!std::io::stdin().is_terminal() || !std::io::stdout().is_terminal()) {
        // scripts and agents: no screen to draw on
        Cli::command().print_help()?;
        return Ok(0);
    }
    let mut next = cli.account.clone().or_else(accounts::current).or_else(|| accounts::list().first().map(|a| a.name.clone()));
    if next.is_none() {
        println!("Welcome to mt5. No account yet — let's add one.\n");
        next = Some(wizard().await?);
    }
    let mut symbol = symbol;
    // in the background while the screen is open; reported after it closes
    let check = if std::env::var_os("MT5_TUI_SNAPSHOT").is_none() { crate::update::spawn_check() } else { None };
    while let Some(name) = next.take() {
        let creds = accounts::creds(&name)?;
        accounts::set_current(&name)?;
        // the trading screen is for a person at the keyboard: real accounts trade without --live;
        // orders go out at once (only close-all/winners/losers ask) and every result is verified
        match tui::run(creds, name.clone(), true, symbol.clone(), tf.clone(), watch.clone()).await {
            Ok(tui::Exit::Quit) => {
                crate::update::exit_notice(check).await;
                return Ok(0);
            }
            Ok(tui::Exit::Switch(n)) => next = Some(n),
            Ok(tui::Exit::Add) => match wizard().await {
                Ok(n) => next = Some(n),
                Err(e) => {
                    eprintln!("{e:#}\n");
                    next = Some(name);
                }
            },
            Err(e) => {
                let msg = format!("{e:#}");
                eprintln!("\n{name}: {msg}");
                if msg.contains("rejected") || msg.contains("password") {
                    eprintln!("If the password changed: mt5 accounts relogin {name}");
                }
                if accounts::list().len() > 1 {
                    eprintln!("Other accounts: mt5 accounts, then mt5 -a <name>");
                }
                return Ok(1);
            }
        }
        symbol = None; // a new account picks its own default symbol
    }
    Ok(0)
}

fn ask(prompt: &str) -> Result<String> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut s = String::new();
    if std::io::stdin().lock().read_line(&mut s)? == 0 {
        bail!("cancelled");
    }
    Ok(s.trim().to_string())
}

/// Interactive: server (search), account number, name, password. Returns the saved name.
pub async fn wizard() -> Result<String> {
    println!("Add a MetaTrader 5 account  (empty answer = cancel)\n");
    let all = discovery::list_servers(None).await.unwrap_or_default();
    let server = loop {
        let q = ask("Server — exact name (e.g. Exness-MT5Real8), words to search (\"exness real\"), or the broker's WebTrader link:\n> ")?;
        if q.is_empty() {
            bail!("cancelled");
        }
        if q.contains('.') {
            match discovery::learn(&q).await {
                Ok(ep) => {
                    println!("  found {} ({})", ep.trade_server_real, ep.broker);
                    break ep.trade_server_real;
                }
                Err(e) => {
                    println!("  {e:#}");
                    continue;
                }
            }
        }
        if let Some(exact) = all.iter().find(|s| s.eq_ignore_ascii_case(&q)) {
            break exact.clone();
        }
        let words: Vec<String> = q.to_lowercase().split_whitespace().map(String::from).collect();
        let hits: Vec<&String> = all.iter().filter(|s| {
            let l = s.to_lowercase();
            words.iter().all(|w| l.contains(w.as_str()))
        }).collect();
        match hits.len() {
            0 if all.is_empty() => break q, // directory unreachable: trust the input
            0 => println!("  no server matches {q:?}; try fewer words"),
            1 => {
                if ask(&format!("  {}? [Y/n] ", hits[0]))?.to_lowercase().starts_with('n') {
                    continue;
                }
                break hits[0].clone();
            }
            n => {
                for (i, h) in hits.iter().take(30).enumerate() {
                    println!("  {:>2}. {h}", i + 1);
                }
                if n > 30 {
                    println!("  … {} more, type more words to narrow it down", n - 30);
                }
                let pick = ask("  number (or new search): ")?;
                if let Ok(i) = pick.parse::<usize>() {
                    if let Some(h) = hits.get(i.wrapping_sub(1)) {
                        break (*h).clone();
                    }
                }
            }
        }
    };
    print!("  checking {server} … ");
    std::io::stdout().flush()?;
    match discovery::resolve_server(&server).await {
        Ok(ep) => println!("ok ({})", ep.host),
        Err(_) => {
            println!("its web terminal is not known yet.");
            loop {
                let link = ask("  Paste the broker's MT5 WebTrader link (from their website): ")?;
                if link.is_empty() {
                    bail!("cancelled");
                }
                match discovery::learn(&link).await {
                    Ok(ep) => {
                        println!("  ok ({})", ep.host);
                        break;
                    }
                    Err(e) => println!("  {e:#}"),
                }
            }
        }
    }
    let login: u64 = loop {
        let s = ask("Account number: ")?;
        if s.is_empty() {
            bail!("cancelled");
        }
        match s.parse() {
            Ok(n) => break n,
            Err(_) => println!("  digits only"),
        }
    };
    let base = server.split('-').next().unwrap_or("mt5").to_lowercase().chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>();
    let base = if base.is_empty() { "mt5".to_string() } else { base };
    let mut default = base.clone();
    let mut i = 2;
    while accounts::path(&default).exists() {
        default = format!("{base}-{i}");
        i += 1;
    }
    let name = loop {
        let n = ask(&format!("Name for this account [{default}]: "))?;
        let n = if n.is_empty() { default.clone() } else { n };
        match accounts::valid_name(&n) {
            Ok(()) if accounts::path(&n).exists() => println!("  {n} already exists"),
            Ok(()) => break n,
            Err(e) => println!("  {e}"),
        }
    };
    let mut out = Out::Stdout { pretty: false, human: Some(Box::new(crate::Cmd::Login { name: name.clone(), password_stdin: false })) };
    crate::login(&name, &server, login, false, &mut out).await.context("account not saved")?;
    accounts::set_current(&name)?;
    println!();
    Ok(name)
}

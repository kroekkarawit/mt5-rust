//! Human-readable rendering of command output. Used only when stdout is a terminal and `--json`
//! was not given; scripts and AI agents (piped stdout) always get the JSON.

use serde_json::Value;

use crate::Cmd;

const RESET: &str = "\x1b[0m";
const GREEN: &str = "\x1b[32m";
const RED: &str = "\x1b[31m";
const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";

#[derive(Clone, Copy)]
enum Tone {
    Plain,
    Pnl,
    Dim,
    Bold,
}

struct Cell(String, Tone);

fn c(s: impl ToString) -> Cell {
    Cell(s.to_string(), Tone::Plain)
}

fn paint(text: &str, tone: Tone, raw: &str) -> String {
    match tone {
        Tone::Plain => text.to_string(),
        Tone::Dim => format!("{DIM}{text}{RESET}"),
        Tone::Bold => format!("{BOLD}{text}{RESET}"),
        Tone::Pnl => {
            let v: f64 = raw.trim().trim_start_matches('+').parse().unwrap_or(0.0);
            if v > 0.0 {
                format!("{GREEN}{text}{RESET}")
            } else if v < 0.0 {
                format!("{RED}{text}{RESET}")
            } else {
                text.to_string()
            }
        }
    }
}

fn table(headers: &[&str], rows: Vec<Vec<Cell>>) -> String {
    if rows.is_empty() {
        return format!("{DIM}(none){RESET}");
    }
    let n = headers.len();
    let mut w: Vec<usize> = headers.iter().map(|h| h.chars().count()).collect();
    for r in &rows {
        for (i, cell) in r.iter().enumerate().take(n) {
            w[i] = w[i].max(cell.0.chars().count());
        }
    }
    let numeric = |s: &str| !s.is_empty() && s.trim_start_matches(['+', '-']).replace([',', '.'], "").chars().all(|c| c.is_ascii_digit());
    let mut out = String::new();
    let head: Vec<String> = headers.iter().enumerate().map(|(i, h)| format!("{:<1$}", h, w[i])).collect();
    out.push_str(&format!("{DIM}{}{RESET}\n", head.join("  ").trim_end()));
    for r in rows {
        let line: Vec<String> = r
            .iter()
            .enumerate()
            .take(n)
            .map(|(i, cell)| {
                let last = i + 1 == n;
                let padded = if numeric(&cell.0) { format!("{:>1$}", cell.0, w[i]) } else if last { cell.0.clone() } else { format!("{:<1$}", cell.0, w[i]) };
                paint(&padded, cell.1, &cell.0)
            })
            .collect();
        out.push_str(line.join("  ").trim_end());
        out.push('\n');
    }
    out.trim_end().to_string()
}

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}
fn f(v: &Value, k: &str) -> f64 {
    v.get(k).and_then(Value::as_f64).unwrap_or(0.0)
}
fn i(v: &Value, k: &str) -> i64 {
    v.get(k).and_then(Value::as_i64).unwrap_or(0)
}
fn money(x: f64) -> String {
    let x = if x.abs() < 0.005 { 0.0 } else { x }; // no "-0.00"
    format!("{x:.2}")
}
fn pnl(x: f64) -> Cell {
    Cell(if x >= 0.005 { format!("+{x:.2}") } else { money(x) }, Tone::Pnl)
}
fn price(x: f64, digits: i64) -> String {
    if x == 0.0 {
        "-".into()
    } else if digits > 0 {
        format!("{x:.0$}", digits as usize)
    } else {
        format!("{x}")
    }
}

/// `YYYY-MM-DD HH:MM` from unix seconds (no time zone shift: MT5 times are server clock).
pub fn fmt_time(t: i64) -> String {
    if t <= 0 {
        return "-".into();
    }
    let (days, secs) = (t.div_euclid(86400), t.rem_euclid(86400));
    let (y, m, d) = civil(days);
    format!("{y:04}-{m:02}-{d:02} {:02}:{:02}", secs / 3600, secs % 3600 / 60)
}

fn civil(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `2026-11-30`, `2026-11-30 14:00` or unix seconds → unix seconds.
pub fn parse_time(x: &str) -> Option<i64> {
    let x = x.trim();
    if let Ok(n) = x.parse::<i64>() {
        return Some(n);
    }
    let (date, time) = x.split_once([' ', 'T']).unwrap_or((x, "00:00"));
    let p: Vec<i64> = date.split('-').map(|s| s.parse().ok()).collect::<Option<_>>()?;
    let t: Vec<i64> = time.split(':').map(|s| s.parse().ok()).collect::<Option<_>>()?;
    let (y, m, d) = (*p.first()?, *p.get(1)?, *p.get(2)?);
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let (yy, mm) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = yy.div_euclid(400);
    let yoe = yy - era * 400;
    let doy = (153 * mm + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + t.first().copied().unwrap_or(0) * 3600 + t.get(1).copied().unwrap_or(0) * 60 + t.get(2).copied().unwrap_or(0))
}

fn kv(pairs: &[(&str, String)]) -> String {
    let w = pairs.iter().map(|(k, _)| k.len()).max().unwrap_or(0);
    pairs.iter().map(|(k, v)| format!("{DIM}{k:<w$}{RESET}  {v}")).collect::<Vec<_>>().join("\n")
}

fn positions(list: &[Value]) -> String {
    let rows = list
        .iter()
        .map(|p| {
            let d = i(p, "digits");
            vec![
                c(i(p, "ticket")),
                Cell(s(p, "symbol").into(), Tone::Bold),
                c(s(p, "side")),
                c(f(p, "volume")),
                c(price(f(p, "price_open"), d)),
                c(price(f(p, "price_current"), d)),
                c(price(f(p, "sl"), d)),
                c(price(f(p, "tp"), d)),
                pnl(f(p, "profit")),
                Cell(fmt_time(i(p, "time_open")), Tone::Dim),
            ]
        })
        .collect();
    let total: f64 = list.iter().map(|p| f(p, "profit")).sum();
    let mut t = table(&["TICKET", "SYMBOL", "SIDE", "LOTS", "OPEN", "NOW", "SL", "TP", "PROFIT", "OPENED"], rows);
    if list.len() > 1 {
        t.push_str(&format!("\n{DIM}{} positions, total{RESET} {}", list.len(), paint(&money(total), Tone::Pnl, &money(total))));
    }
    t
}

fn orders(list: &[Value]) -> String {
    let rows = list
        .iter()
        .map(|o| {
            let d = i(o, "digits");
            vec![c(i(o, "ticket")), Cell(s(o, "symbol").into(), Tone::Bold), c(s(o, "order_type")), c(f(o, "volume_current")), c(price(f(o, "price"), d)), c(price(f(o, "sl"), d)), c(price(f(o, "tp"), d)), Cell(fmt_time(i(o, "time_setup")), Tone::Dim)]
        })
        .collect();
    table(&["TICKET", "SYMBOL", "TYPE", "LOTS", "PRICE", "SL", "TP", "PLACED"], rows)
}

fn account(a: &Value) -> Vec<(&'static str, String)> {
    vec![
        ("server", s(a, "server").into()),
        ("company", s(a, "company").into()),
        ("type", if a.get("is_demo").and_then(Value::as_bool).unwrap_or(false) { format!("{GREEN}DEMO{RESET}") } else { format!("{RED}REAL{RESET}") }),
        ("balance", format!("{} {}", money(f(a, "balance")), s(a, "currency"))),
        ("credit", money(f(a, "credit"))),
        ("leverage", if i(a, "leverage") >= 1_000_000_000 { "unlimited".into() } else { format!("1:{}", i(a, "leverage")) }),
    ]
}

fn trade_line(o: &Value) -> String {
    let ok = o.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let mark = if ok { format!("{GREEN}✓{RESET}") } else { format!("{RED}✗{RESET}") };
    let mut line = format!("{mark} {} ({})", s(o, "retcode_name"), i(o, "retcode"));
    if i(o, "deal") != 0 {
        line.push_str(&format!("  deal {}", i(o, "deal")));
    }
    if i(o, "order") != 0 {
        line.push_str(&format!("  order {}", i(o, "order")));
    }
    if f(o, "volume") > 0.0 {
        line.push_str(&format!("  {} lots", f(o, "volume")));
    }
    if f(o, "price") > 0.0 {
        line.push_str(&format!(" @ {}", f(o, "price")));
    }
    if !s(o, "comment").is_empty() {
        line.push_str(&format!("  {DIM}{}{RESET}", s(o, "comment")));
    }
    line
}

/// Text for a terminal, or `None` to print the JSON as is.
pub fn render(cmd: &Cmd, v: &Value) -> Option<String> {
    if let Some(e) = v.get("error").and_then(Value::as_str) {
        return Some(format!("{RED}error:{RESET} {e}"));
    }
    Some(match cmd {
        Cmd::Account => kv(&account(v)),
        Cmd::Summary => {
            let a = v.get("account")?;
            let mut pairs = account(a);
            pairs.push(("equity", money(f(v, "equity"))));
            let fl = f(v, "floating_profit");
            pairs.push(("floating", paint(&money(fl), Tone::Pnl, &money(fl))));
            let pos = v.get("positions")?.as_array()?;
            let ord = v.get("orders")?.as_array()?;
            let mut out = kv(&pairs);
            out.push_str(&format!("\n\n{BOLD}Positions{RESET}\n{}", positions(pos)));
            if !ord.is_empty() {
                out.push_str(&format!("\n\n{BOLD}Pending orders{RESET}\n{}", orders(ord)));
            }
            out
        }
        Cmd::Ea { action } => ea(action, v)?,
        Cmd::Positions => positions(v.as_array()?),
        Cmd::Position { .. } => {
            let p = v;
            let d = i(p, "digits");
            kv(&[
                ("ticket", i(p, "ticket").to_string()),
                ("symbol", s(p, "symbol").into()),
                ("side", s(p, "side").into()),
                ("lots", f(p, "volume").to_string()),
                ("open", format!("{}  {DIM}{}{RESET}", price(f(p, "price_open"), d), fmt_time(i(p, "time_open")))),
                ("now", price(f(p, "price_current"), d)),
                ("sl", price(f(p, "sl"), d)),
                ("tp", price(f(p, "tp"), d)),
                ("profit", paint(&money(f(p, "profit")), Tone::Pnl, &money(f(p, "profit")))),
                ("comment", s(p, "comment").into()),
            ])
        }
        Cmd::Orders => orders(v.as_array()?),
        Cmd::History { .. } => {
            let deals = v.get("deals")?.as_array()?;
            let rows = deals
                .iter()
                .map(|d| {
                    let entry = match i(d, "entry") {
                        0 => "in",
                        1 => "out",
                        2 => "inout",
                        3 => "out_by",
                        _ => "",
                    };
                    let trade = !s(d, "symbol").is_empty();
                    vec![
                        Cell(fmt_time(i(d, "time")), Tone::Dim),
                        c(i(d, "ticket")),
                        Cell(s(d, "symbol").into(), Tone::Bold),
                        c(s(d, "side")),
                        c(if trade { entry } else { "" }),
                        c(if trade { f(d, "volume").to_string() } else { String::new() }),
                        c(if trade { f(d, "price").to_string() } else { String::new() }),
                        pnl(f(d, "profit")),
                        Cell(s(d, "comment").into(), Tone::Dim),
                    ]
                })
                .collect();
            let mut out = table(&["TIME", "DEAL", "SYMBOL", "TYPE", "ENTRY", "LOTS", "PRICE", "PROFIT", "COMMENT"], rows);
            if let Some(sm) = v.get("summary") {
                out.push_str(&format!(
                    "\n{DIM}trades{RESET} {}  {DIM}won{RESET} {}  {DIM}lost{RESET} {}  {DIM}profit{RESET} {}  {DIM}deposits/withdrawals{RESET} {}",
                    i(sm, "trades"),
                    i(sm, "won"),
                    i(sm, "lost"),
                    paint(&money(f(sm, "trade_profit")), Tone::Pnl, &money(f(sm, "trade_profit"))),
                    money(f(sm, "balance_ops"))
                ));
            }
            out
        }
        Cmd::Quote { .. } => format!("{BOLD}{}{RESET}  bid {}  ask {}  {DIM}spread {}{RESET}", s(v, "symbol"), f(v, "bid"), f(v, "ask"), f(v, "spread")),
        Cmd::Ticks { .. } | Cmd::Watch { .. } => match s(v, "event") {
            "tick" => format!("{DIM}{}{RESET}  {BOLD}{}{RESET}  {}  {}  {DIM}{}{RESET}", fmt_time(i(v, "time_ms") / 1000), s(v, "symbol"), f(v, "bid"), f(v, "ask"), f(v, "spread")),
            _ => return None,
        },
        Cmd::Bars { .. } => {
            let rows = v.as_array()?.iter().map(|b| vec![Cell(fmt_time(i(b, "time")), Tone::Dim), c(f(b, "open")), c(f(b, "high")), c(f(b, "low")), c(f(b, "close")), c(i(b, "tick_volume"))]).collect();
            table(&["TIME", "OPEN", "HIGH", "LOW", "CLOSE", "VOLUME"], rows)
        }
        Cmd::Symbols { .. } => {
            let rows = v.as_array()?.iter().map(|x| vec![Cell(s(x, "name").into(), Tone::Bold), c(i(x, "digits")), Cell(s(x, "path").into(), Tone::Dim)]).collect();
            table(&["SYMBOL", "DIGITS", "PATH"], rows)
        }
        Cmd::Login { .. } => {
            let a = v.get("account")?;
            let mut out = format!("{GREEN}✓{RESET} saved {BOLD}{}{RESET}{}\n{}", s(v, "saved"), if v.get("default").and_then(Value::as_bool).unwrap_or(false) { " (default)" } else { "" }, kv(&account(a)));
            if let Some(w) = v.get("warning").and_then(Value::as_str) {
                out.push_str(&format!("\n{RED}warning:{RESET} {w}"));
            }
            out
        }
        Cmd::Accounts { action: Some(a) } if !matches!(a, crate::AccountsCmd::List) && !matches!(a, crate::AccountsCmd::Relogin { .. }) => {
            let ok = v.get("ok").and_then(Value::as_bool).unwrap_or(false);
            format!("{} {}", if ok { format!("{GREEN}✓{RESET}") } else { format!("{DIM}·{RESET}") }, s(v, "message"))
        }
        Cmd::Accounts { action: Some(crate::AccountsCmd::Relogin { .. }) } => return render(&Cmd::Login { name: String::new(), password_stdin: false }, v),
        Cmd::Accounts { .. } => {
            let rows = v
                .as_array()?
                .iter()
                .map(|a| {
                    let cur = a.get("current").and_then(Value::as_bool).unwrap_or(false);
                    let on = a.get("session").and_then(Value::as_bool).unwrap_or(false);
                    vec![Cell(format!("{}{}", if cur { "* " } else { "  " }, s(a, "name")), if cur { Tone::Bold } else { Tone::Plain }), c(s(a, "server")), c(i(a, "login")), Cell(if on { "connected".into() } else { "-".into() }, if on { Tone::Plain } else { Tone::Dim })]
                })
                .collect();
            table(&["  NAME", "SERVER", "LOGIN", "SESSION"], rows)
        }
        Cmd::Buy(_) | Cmd::Sell(_) | Cmd::Modify { .. } | Cmd::BuyLimit(_) | Cmd::SellLimit(_) | Cmd::BuyStop(_) | Cmd::SellStop(_) | Cmd::Pending { .. } => trade_line(v),
        Cmd::Close { .. } | Cmd::Cancel { .. } => match v.as_array() {
            Some(list) if list.is_empty() => format!("{DIM}nothing matched{RESET}"),
            Some(list) => list.iter().map(|x| format!("#{}  {}", i(x, "ticket"), trade_line(x.get("result").unwrap_or(&Value::Null)))).collect::<Vec<_>>().join("\n"),
            None => trade_line(v),
        },
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn times() {
        assert_eq!(fmt_time(1796051413), "2026-11-30 15:10");
        assert_eq!(parse_time("2026-11-30 15:10"), Some(1796051400));
        assert_eq!(parse_time("2024-02-29"), Some(1709164800));
        assert_eq!(parse_time("1700000000"), Some(1700000000));
        assert_eq!(parse_time("2026-13-01"), None);
    }
}

fn flat(v: &Value) -> Vec<(&str, String)> {
    v.as_object()
        .map(|o| {
            o.iter()
                .filter(|(_, x)| !x.is_array() && !x.is_object() && !x.is_null())
                .map(|(k, x)| (k.as_str(), x.as_str().map(String::from).unwrap_or_else(|| x.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

fn ea(action: &crate::ea::EaCmd, v: &Value) -> Option<String> {
    use crate::ea::EaCmd;
    Some(match action {
        EaCmd::Logs { .. } => v.get("log")?.as_str()?.to_string(),
        EaCmd::List => {
            let list = v.as_array()?;
            if list.is_empty() {
                return Some("no EA yet — mt5 ea start threecandle --symbol XAUUSD --lots 0.01 [--dry-run]".into());
            }
            let rows = list
                .iter()
                .map(|e| {
                    let (set, st, live) = (&e["settings"], &e["state"], &e["live"]);
                    let mode = if set["dry_run"].as_bool() == Some(true) { "dry run" } else if set["live"].as_bool() == Some(true) { "REAL" } else { "demo" };
                    let status = if e["running"].as_bool() == Some(true) {
                        if st["locked"].as_bool() == Some(true) { "running, daily lock".to_string() } else { "running".to_string() }
                    } else {
                        "stopped".to_string()
                    };
                    vec![
                        c(s(e, "id")),
                        c(status),
                        c(mode),
                        c(s(set, "symbol")),
                        c(f(set, "lots")),
                        c(st["ticket"].as_i64().map(|t| format!("#{t}")).unwrap_or_else(|| "-".into())),
                        c(format!("{} ({} won)", i(st, "trades"), i(st, "wins"))),
                        pnl(f(st, "profit")),
                        c(live.get("last_decision").and_then(Value::as_str).unwrap_or("-")),
                    ]
                })
                .collect();
            table(&["id", "status", "mode", "symbol", "lots", "trade", "trades", "profit", "last decision"], rows)
        }
        _ => {
            let mut out = kv(&flat(v));
            if let Some(list) = v.get("list").and_then(Value::as_array) {
                let rows = list
                    .iter()
                    .map(|t| vec![c(s(t, "open")), c(s(t, "side")), c(f(t, "entry")), c(f(t, "sl")), c(s(t, "close")), c(f(t, "exit")), c(format!("{:+.2}", f(t, "r"))), pnl(f(t, "profit_per_0_01_lot")), c(s(t, "why"))])
                    .collect();
                out.push_str("\n\n");
                out.push_str(&table(&["open", "side", "entry", "sl", "close", "exit", "R", "per 0.01 lot", "exit by"], rows));
            }
            if let Some(list) = v.get("stopped").and_then(Value::as_array) {
                out = list.iter().map(|x| format!("stopped {}{}", s(x, "id"), x["open_ticket"].as_i64().map(|t| format!(" — trade #{t} stays open with its SL")).unwrap_or_default())).collect::<Vec<_>>().join("\n");
            }
            out
        }
    })
}

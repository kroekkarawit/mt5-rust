//! `mt5 mcp`: a Model Context Protocol server on stdin/stdout. Each tool runs the matching `mt5`
//! command for the account the server was started with (fixed at start: `mt5 use` later does
//! not move it), so an agent gets typed tools instead of shell lines and help pages.
//!
//! Orders on a real account need the server started with `--live`. Closing or cancelling
//! everything at once is not offered as a tool; the equity-floor guard covers the emergency.

use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::{accounts, Cli};

const PROTOCOL: &str = "2025-06-18";

fn tools() -> Vec<Value> {
    let s = |d: &str| json!({ "type": "string", "description": d });
    let n = |d: &str| json!({ "type": "number", "description": d });
    let i = |d: &str| json!({ "type": "integer", "description": d });
    let b = |d: &str| json!({ "type": "boolean", "description": d });
    let tool = |name: &str, desc: &str, props: Value, req: &[&str]| json!({ "name": name, "description": desc, "inputSchema": { "type": "object", "properties": props, "required": req } });
    vec![
        tool("snapshot", "Everything for one decision: account (login, equity), positions with R and distances to SL/TP, pending orders, quote, last bars, indicators per timeframe, open sessions, high-impact news in the next 4 hours.", json!({ "symbol": s("e.g. XAUUSD"), "tf": s("timeframes, comma separated (default M5,H1)"), "bars": i("bars of the first timeframe (default 4)") }), &["symbol"]),
        tool("account", "Balance, equity, floating P/L, open positions and pending orders. Includes the login: check it is the account you mean.", json!({}), &[]),
        tool("quote", "Current bid/ask/spread.", json!({ "symbol": s("symbol") }), &["symbol"]),
        tool("symbol_info", "Contract size, volume min/max/step, tick size, tick and point value in the account currency, profit currency, trade mode.", json!({ "symbol": s("symbol") }), &["symbol"]),
        tool("bars", "OHLC bars, compact ({cols, rows}); times are the server clock.", json!({ "symbol": s("symbol"), "tf": s("M1..MN1 (default H1)"), "count": i("default 100") }), &["symbol"]),
        tool("analyze", "One line per timeframe: close, EMA 9/21/50/200, RSI 14, ATR 14, 20-bar high/low, trend.", json!({ "symbol": s("symbol"), "tf": s("comma separated (default M5,M15,H1)") }), &["symbol"]),
        tool("calc_lots", "Lots for a risk (risk: '1%' of equity or an amount) with a stop loss, or the risk of given lots. Sends nothing.", json!({ "symbol": s("symbol"), "side": s("buy or sell"), "sl": n("stop loss price"), "entry": n("pending entry price (default: market)"), "tp": n("take profit price"), "risk": s("'1%' or '50'"), "lots": n("volume") }), &["symbol", "side", "sl"]),
        tool("place_order", "Market or pending order. Size by lots or by risk (needs sl). check=true validates without sending. client_id makes a retry safe (no double order). note is kept with the ticket.", json!({
            "symbol": s("symbol"),
            "type": { "type": "string", "enum": ["buy", "sell", "buy_limit", "sell_limit", "buy_stop", "sell_stop"] },
            "lots": n("volume (or give risk)"), "risk": s("'1%' of equity or an amount in the account currency"),
            "price": n("pending price (pending types only)"), "sl": n("stop loss price"), "tp": n("take profit price"),
            "comment": s("order comment (31 chars)"), "note": s("why: kept locally with the ticket"), "client_id": s("your unique id for this order"), "check": b("only validate, send nothing")
        }), &["symbol", "type"]),
        tool("modify_position", "Change SL and/or TP of an open position (0 removes). Returns the position after.", json!({ "ticket": i("position"), "sl": n("stop loss"), "tp": n("take profit") }), &["ticket"]),
        tool("modify_order", "Move a pending order's price and/or SL/TP in one request. Returns the order after.", json!({ "ticket": i("order"), "price": n("new price"), "sl": n("stop loss"), "tp": n("take profit") }), &["ticket"]),
        tool("close_position", "Close a position, or part of it with lots.", json!({ "ticket": i("position"), "lots": n("volume to close (default all)") }), &["ticket"]),
        tool("cancel_order", "Delete a pending order.", json!({ "ticket": i("order") }), &["ticket"]),
        tool("guard_add", "A safety rule the background session enforces even after you stop: oco (a, b), breakeven (ticket, at_r or at_price, offset), trail (ticket, distance, start_r or start_price), equity_floor (amount; closes everything at or below it).", json!({
            "type": { "type": "string", "enum": ["oco", "breakeven", "trail", "equity_floor"] },
            "a": i("oco: first order"), "b": i("oco: second order"), "ticket": i("position (breakeven, trail)"),
            "at_r": n("breakeven: trigger in R"), "at_price": n("breakeven: trigger price"), "offset": n("breakeven: stop beyond entry by this much"),
            "distance": n("trail: price distance"), "start_r": n("trail: start after R"), "start_price": n("trail: start at price"),
            "amount": n("equity_floor: equity level"), "keep_positions": b("equity_floor: only cancel orders"), "keep_orders": b("equity_floor: only close positions")
        }), &["type"]),
        tool("guard_list", "Guard rules in force and their recent actions.", json!({}), &[]),
        tool("guard_remove", "Remove a guard rule by id (or 'all').", json!({ "id": s("e.g. g3") }), &["id"]),
        tool("wait", "Block until the first condition happens, then return one event. Conditions: candle:M5, price>X, price<X, position-opened, position-closed[:ticket], order-gone[:ticket], equity<X, equity>X.", json!({ "symbol": s("needed for price and candle conditions"), "until": { "type": "array", "items": { "type": "string" } }, "timeout": i("seconds (default 300)") }), &["until"]),
        tool("history_trades", "Closed trades (entry → exit, P/L, R, reason, note).", json!({ "days": i("default 7") }), &[]),
        tool("stats", "Win rate, expectancy, profit factor, average R, max drawdown, by comment.", json!({ "days": i("default 30") }), &[]),
        tool("calendar", "Economic calendar this week (ForexFactory).", json!({ "impact": s("high | medium | low (default high)"), "hours": n("hours ahead (default 24)"), "currency": s("comma separated, e.g. USD,EUR") }), &[]),
        tool("server_time", "UTC, the server clock and its offset, open sessions.", json!({ "symbol": s("symbol whose ticks give the server clock") }), &[]),
        tool("note", "Keep a note with a ticket (empty removes).", json!({ "ticket": i("ticket"), "text": s("note") }), &["ticket", "text"]),
    ]
}

/// Tool call → mt5 arguments.
fn argv(name: &str, a: &Map<String, Value>) -> Result<Vec<String>> {
    let str_of = |k: &str| -> Option<String> {
        a.get(k).and_then(|v| match v {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        })
    };
    let need = |k: &str| str_of(k).with_context(|| format!("{name}: {k} is required"));
    let flag = |v: &mut Vec<String>, k: &str, opt: &str| {
        if let Some(x) = str_of(k) {
            v.push(opt.into());
            v.push(x);
        }
    };
    let on = |k: &str| a.get(k).and_then(Value::as_bool).unwrap_or(false);
    let mut v: Vec<String> = vec![];
    match name {
        "snapshot" => {
            v = vec!["snapshot".into(), need("symbol")?];
            flag(&mut v, "tf", "--tf");
            flag(&mut v, "bars", "--bars");
        }
        "account" => v.push("summary".into()),
        "quote" => v = vec!["quote".into(), need("symbol")?],
        "symbol_info" => v = vec!["symbol".into(), need("symbol")?],
        "bars" => {
            v = vec!["bars".into(), need("symbol")?, "--format".into(), "compact".into(), "--iso".into()];
            flag(&mut v, "tf", "--tf");
            flag(&mut v, "count", "--count");
        }
        "analyze" => {
            v = vec!["analyze".into(), need("symbol")?];
            flag(&mut v, "tf", "--tf");
        }
        "calc_lots" => {
            v = vec!["calc".into(), need("symbol")?, "--side".into(), need("side")?];
            for (k, o) in [("sl", "--sl"), ("entry", "--entry"), ("tp", "--tp"), ("risk", "--risk"), ("lots", "--lots")] {
                flag(&mut v, k, o);
            }
        }
        "place_order" => {
            let t = need("type")?;
            let sym = need("symbol")?;
            match t.as_str() {
                "buy" | "sell" => {
                    v = vec![t.clone(), sym];
                    if let Some(l) = str_of("lots") {
                        v.push(l);
                    }
                }
                "buy_limit" | "sell_limit" | "buy_stop" | "sell_stop" => {
                    v = vec![t.replace('_', "-"), sym];
                    if let Some(l) = str_of("lots") {
                        v.push(l);
                    }
                    v.push(need("price")?);
                }
                x => bail!("unknown order type {x}"),
            }
            for (k, o) in [("risk", "--risk"), ("sl", "--sl"), ("tp", "--tp"), ("comment", "--comment"), ("note", "--note"), ("client_id", "--client-id")] {
                flag(&mut v, k, o);
            }
            if on("check") {
                v.push("--check".into());
            }
        }
        "modify_position" => {
            v = vec!["modify".into(), need("ticket")?];
            flag(&mut v, "sl", "--sl");
            flag(&mut v, "tp", "--tp");
        }
        "modify_order" => {
            v = vec!["modify-order".into(), need("ticket")?];
            flag(&mut v, "price", "--price");
            flag(&mut v, "sl", "--sl");
            flag(&mut v, "tp", "--tp");
        }
        "close_position" => {
            v = vec!["close".into(), need("ticket")?];
            flag(&mut v, "lots", "--lots");
        }
        "cancel_order" => v = vec!["cancel".into(), need("ticket")?],
        "guard_add" => {
            let t = need("type")?;
            match t.as_str() {
                "oco" => v = vec!["guard".into(), "oco".into(), need("a")?, need("b")?],
                "breakeven" => {
                    v = vec!["guard".into(), "breakeven".into(), need("ticket")?];
                    flag(&mut v, "at_r", "--at-r");
                    flag(&mut v, "at_price", "--at-price");
                    flag(&mut v, "offset", "--offset");
                }
                "trail" => {
                    v = vec!["guard".into(), "trail".into(), need("ticket")?, "--distance".into(), need("distance")?];
                    flag(&mut v, "start_r", "--start-r");
                    flag(&mut v, "start_price", "--start-price");
                }
                "equity_floor" => {
                    v = vec!["guard".into(), "equity-floor".into(), need("amount")?];
                    if on("keep_positions") {
                        v.push("--keep-positions".into());
                    }
                    if on("keep_orders") {
                        v.push("--keep-orders".into());
                    }
                }
                x => bail!("unknown guard type {x}"),
            }
        }
        "guard_list" => v = vec!["guard".into(), "list".into()],
        "guard_remove" => v = vec!["guard".into(), "remove".into(), need("id")?],
        "wait" => {
            v.push("wait".into());
            if let Some(s) = str_of("symbol") {
                v.push(s);
            }
            let until: Vec<String> = match a.get("until") {
                Some(Value::Array(x)) => x.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
                Some(Value::String(x)) => vec![x.clone()],
                _ => vec![],
            };
            if until.is_empty() {
                bail!("wait: until is required");
            }
            for u in until {
                v.push("--until".into());
                v.push(u);
            }
            flag(&mut v, "timeout", "--timeout");
        }
        "history_trades" => {
            v = vec!["history".into(), "--trades".into()];
            flag(&mut v, "days", "--days");
        }
        "stats" => {
            v = vec!["stats".into()];
            flag(&mut v, "days", "--days");
        }
        "calendar" => {
            v = vec!["calendar".into()];
            flag(&mut v, "impact", "--impact");
            flag(&mut v, "hours", "--hours");
            flag(&mut v, "currency", "--currency");
        }
        "server_time" => {
            v = vec!["time".into()];
            if let Some(s) = str_of("symbol") {
                v.push(s);
            }
        }
        "note" => v = vec!["note".into(), need("ticket")?, str_of("text").unwrap_or_default()],
        x => bail!("unknown tool {x}"),
    }
    Ok(v)
}

async fn call(account: &str, live: bool, name: &str, args: &Map<String, Value>) -> Value {
    let v = match argv(name, args) {
        Ok(v) => v,
        Err(e) => return json!({ "content": [{ "type": "text", "text": json!({ "error": format!("{e:#}") }).to_string() }], "isError": true }),
    };
    let exe = match crate::exe() {
        Ok(e) => e,
        Err(e) => return json!({ "content": [{ "type": "text", "text": format!("{{\"error\":\"{e}\"}}") }], "isError": true }),
    };
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("-a").arg(account).arg("--json");
    if live {
        cmd.arg("--live");
    }
    cmd.args(&v).env("MT5_NO_UPDATE_CHECK", "1").env_remove("MT5_ACCOUNT").stdin(std::process::Stdio::null());
    match cmd.output().await {
        Ok(o) => {
            let mut text = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if text.is_empty() {
                text = String::from_utf8_lossy(&o.stderr).trim().to_string();
            }
            json!({ "content": [{ "type": "text", "text": text }], "isError": !o.status.success() })
        }
        Err(e) => json!({ "content": [{ "type": "text", "text": json!({ "error": e.to_string() }).to_string() }], "isError": true }),
    }
}

pub async fn serve(cli: &Cli) -> Result<i32> {
    // the account is fixed now: a later `mt5 use` must not move a running agent to another one
    let account = cli.account.clone().or_else(accounts::current).context("no account: `mt5 -a <name> mcp`")?;
    accounts::valid_name(&account)?;
    let live = cli.live;
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(&line) else {
            let e = json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "parse error" } });
            stdout.write_all(format!("{e}\n").as_bytes()).await?;
            stdout.flush().await?;
            continue;
        };
        let id = req.get("id").cloned();
        let method = req["method"].as_str().unwrap_or("");
        let result = match method {
            "initialize" => {
                let v = req["params"]["protocolVersion"].as_str().unwrap_or(PROTOCOL).to_string();
                Some(Ok(json!({
                    "protocolVersion": v,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "mt5", "version": crate::update::version() },
                    "instructions": format!("MetaTrader 5 account {account}{}. Prices and bar times are the broker's server clock. Start with `snapshot`. Size with risk + sl. Put safety rules in guards (they survive you). Use `wait` instead of polling.", if live { " (orders allowed on a real account)" } else { "" }),
                })))
            }
            "ping" => Some(Ok(json!({}))),
            "tools/list" => Some(Ok(json!({ "tools": tools() }))),
            "tools/call" => {
                let name = req["params"]["name"].as_str().unwrap_or("").to_string();
                let args = req["params"]["arguments"].as_object().cloned().unwrap_or_default();
                Some(Ok(call(&account, live, &name, &args).await))
            }
            m if m.starts_with("notifications/") => None,
            m => Some(Err(format!("method not found: {m}"))),
        };
        let (Some(id), Some(res)) = (id, result) else { continue };
        let msg = match res {
            Ok(r) => json!({ "jsonrpc": "2.0", "id": id, "result": r }),
            Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": e } }),
        };
        stdout.write_all(format!("{msg}\n").as_bytes()).await?;
        stdout.flush().await?;
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn order_args() {
        let v = argv("place_order", &m(json!({ "symbol": "XAUUSD", "type": "buy_limit", "price": 3712.0, "risk": "1%", "sl": 3702, "client_id": "a1" }))).unwrap();
        assert_eq!(v, ["buy-limit", "XAUUSD", "3712.0", "--risk", "1%", "--sl", "3702", "--client-id", "a1"]);
        let v = argv("place_order", &m(json!({ "symbol": "XAUUSD", "type": "sell", "lots": 0.01, "check": true }))).unwrap();
        assert_eq!(v, ["sell", "XAUUSD", "0.01", "--check"]);
        assert!(argv("place_order", &m(json!({ "symbol": "X", "type": "buy_stop" }))).is_err());
        let v = argv("wait", &m(json!({ "symbol": "XAUUSD", "until": ["candle:M5", "price>3722"] }))).unwrap();
        assert_eq!(v, ["wait", "XAUUSD", "--until", "candle:M5", "--until", "price>3722"]);
        assert_eq!(tools().len(), 21);
    }
}

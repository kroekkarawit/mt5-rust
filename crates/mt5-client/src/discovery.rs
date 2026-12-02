//! Map a trade server name (e.g. `Exness-MT5Trial8`, `XMGlobal-MT5 5`) to the broker's web-terminal host.
//!
//! Since the 2023 WebTerminal, every broker serves its own terminal on its own domain and each host
//! announces its server in `window.__terminal_params` on `GET /terminal`. MetaQuotes publishes the
//! server *names* (about 2,800) but not the hosts, so lookup goes:
//!
//! 1. user registry `~/.config/mt5-rust/hosts.json` (every verified hit is saved here)
//! 2. built-in exact entries and per-broker host patterns (`brokers.json` in this crate: the list
//!    people add their brokers to, since MetaQuotes publishes no hosts to take them from)
//! 3. generic guesses
//!
//! Anything not found can be added once by giving the broker's web-terminal link to [`learn`]
//! (`mt5 probe https://broker.example/terminal`).

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Serialize;

use crate::{Error, Result};

#[derive(Debug, Clone, Serialize)]
pub struct Endpoint {
    /// `host` or `host:port`
    pub host: String,
    pub trade_server_demo: String,
    pub trade_server_real: String,
    pub build: u32,
    pub broker: String,
}

/// The built-in broker list (`brokers.json`).
#[derive(serde::Deserialize)]
struct Brokers {
    /// broker prefix (part before the first `-`) → host pattern. `{code}` = lower-cased rest of
    /// the name with spaces removed, `{code_dash}` = the same with a dash before its number,
    /// `{n}` = trailing number of the name
    patterns: Vec<Pattern>,
    /// exact server → host
    servers: BTreeMap<String, String>,
}

#[derive(serde::Deserialize)]
struct Pattern {
    broker: String,
    host: String,
}

fn brokers() -> &'static Brokers {
    static B: std::sync::OnceLock<Brokers> = std::sync::OnceLock::new();
    // checked by a test, so a bad edit fails the build's tests rather than a user's login
    B.get_or_init(|| serde_json::from_str(include_str!("../brokers.json")).expect("brokers.json"))
}

/// Built-in candidates for `server` (exact entry first, then the broker's patterns).
fn builtin(server: &str) -> Vec<String> {
    let b = brokers();
    let mut out: Vec<String> = b.servers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(server)).map(|(_, v)| v.clone()).collect();
    if let Some((broker, code)) = server.split_once('-') {
        let c = code.to_lowercase().replace(' ', "");
        // "Live12" -> "live-12", "Demo4" -> "demo-4"
        let split = c.find(|ch: char| ch.is_ascii_digit()).map(|i| format!("{}-{}", &c[..i], &c[i..])).unwrap_or_else(|| c.clone());
        let n: String = code.trim().chars().rev().take_while(|ch| ch.is_ascii_digit()).collect::<Vec<_>>().into_iter().rev().collect();
        for p in b.patterns.iter().filter(|p| p.broker.eq_ignore_ascii_case(broker)) {
            if p.host.contains("{n}") {
                if !n.is_empty() {
                    out.push(p.host.replace("{n}", &n));
                }
                continue;
            }
            out.push(p.host.replace("{code_dash}", &split).replace("{code}", &c));
            out.push(p.host.replace("{code_dash}", &c).replace("{code}", &c));
        }
    }
    out
}

/// Whether the built-in list already leads to `host` for `server` (if not, it is worth sharing).
pub fn is_builtin(server: &str, host: &str) -> bool {
    builtin(server).iter().any(|h| h.eq_ignore_ascii_case(host))
}

/// A prefilled "Add a broker" issue for a server → host that `mt5 probe` verified.
pub fn share_url(server: &str, host: &str, broker: &str) -> String {
    let enc = |s: &str| s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect::<String>();
    format!(
        "https://github.com/kroekkarawit/mt5-rust/issues/new?template=broker.yml&title={}&server={}&host={}&broker={}",
        enc(&format!("Add broker: {server}")),
        enc(server),
        enc(host),
        enc(broker)
    )
}

pub const SERVER_DIRECTORY: &str = "https://metatraderweb.app/trade/servers?version=5&all=1";

fn registry_path() -> Option<PathBuf> {
    std::env::var_os("MT5_HOSTS_FILE").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/mt5-rust/hosts.json")))
}

pub fn load_registry() -> BTreeMap<String, String> {
    registry_path().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// Save `names` → `ep.host`. Only names the caller asked for or confirmed: a page can claim to
/// serve any server, and the registry is consulted first on every later login.
fn remember(ep: &Endpoint, names: &[&str]) {
    let Some(path) = registry_path() else { return };
    let mut reg = load_registry();
    for s in names {
        if !s.is_empty() {
            reg.insert(s.to_string(), ep.host.clone());
        }
    }
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(s) = serde_json::to_string_pretty(&reg) {
        // write-then-rename: a CLI and a daemon writing at once must not leave a torn file
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, s).is_ok() && std::fs::rename(&tmp, &path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

/// `https://a.b.com:1951/terminal?x=1` → `a.b.com:1951`
pub fn host_from_input(s: &str) -> Option<String> {
    let s = s.trim();
    let rest = s.strip_prefix("https://").or_else(|| s.strip_prefix("wss://")).or_else(|| s.strip_prefix("http://")).unwrap_or(s);
    let host = rest.split(['/', '?', '#']).next()?.to_ascii_lowercase();
    (host.contains('.') && !host.contains(' ')).then_some(host)
}

/// Host without the port (what the login request carries).
pub fn bare_host(host: &str) -> &str {
    host.rsplit_once(':').filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit())).map_or(host, |(h, _)| h)
}

pub fn candidates(server: &str) -> Vec<String> {
    if let Some(h) = host_from_input(server).filter(|_| server.contains('.')) {
        return vec![h];
    }
    let mut out = vec![];
    let reg = load_registry();
    if let Some(h) = reg.iter().find(|(k, _)| k.eq_ignore_ascii_case(server)).map(|(_, v)| v.clone()) {
        out.push(h);
    }
    out.extend(builtin(server));
    if let Some((broker, code)) = server.split_once('-') {
        let c = code.to_lowercase().replace(' ', "");
        let b = broker.to_lowercase();
        out.push(format!("{c}.{b}webterm.com"));
        out.push(format!("{c}.webterminal-{b}.com"));
    }
    let mut seen = std::collections::HashSet::new();
    out.retain(|h| seen.insert(h.clone()));
    out
}

fn http() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder().user_agent("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) mt5-rust").timeout(std::time::Duration::from_secs(12)).build()?)
}

/// Read `__terminal_params` from `https://{host}/terminal`.
pub async fn inspect_host(host: &str) -> Result<Endpoint> {
    let page = http()?.get(format!("https://{host}/terminal")).send().await?.error_for_status()?.text().await?;
    parse_params(host, &page).ok_or_else(|| Error::Other(format!("{host}: not an MT5 web terminal (no __terminal_params)")))
}

pub fn parse_params(host: &str, page: &str) -> Option<Endpoint> {
    let start = page.find("__terminal_params")?;
    let rest = &page[start..];
    let open = rest.find('{')?;
    let (mut depth, mut end, mut in_str, mut esc) = (0i32, None, false, false);
    for (i, ch) in rest[open..].char_indices() {
        if in_str {
            match (esc, ch) {
                (true, _) => esc = false,
                (false, '\\') => esc = true,
                (false, '"') => in_str = false,
                _ => {}
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(open + i + 1);
                    break;
                }
            }
            _ => {}
        }
    }
    let v: serde_json::Value = serde_json::from_str(&rest[open..end?]).ok()?;
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default().to_string();
    Some(Endpoint {
        host: host.to_string(),
        trade_server_demo: s("trade_server_demo"),
        trade_server_real: s("trade_server_real"),
        build: v.get("build").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
        broker: v.pointer("/broker/name").and_then(|x| x.as_str()).unwrap_or_default().to_string(),
    })
}

/// Verify a web-terminal link/host and remember which servers it serves.
pub async fn learn(url_or_host: &str) -> Result<Endpoint> {
    let host = host_from_input(url_or_host).ok_or_else(|| Error::Other(format!("not a host or URL: {url_or_host}")))?;
    let ep = inspect_host(&host).await?;
    // the user pointed at this host themselves: trust what it says it serves
    remember(&ep, &[&ep.trade_server_demo, &ep.trade_server_real]);
    Ok(ep)
}

/// First verified candidate host announcing `server` (a host/URL is accepted as-is after verification).
pub async fn resolve_server(server: &str) -> Result<Endpoint> {
    if server.contains('.') {
        return learn(server).await;
    }
    let mut tried = vec![];
    // a host that answered at all (a page, or an HTTP error status): the network is up
    let mut answered = false;
    let remembered = load_registry().into_iter().find(|(k, _)| k.eq_ignore_ascii_case(server)).map(|(_, v)| v);
    for host in candidates(server) {
        match inspect_host(&host).await {
            Ok(ep) if ep.trade_server_demo.eq_ignore_ascii_case(server) || ep.trade_server_real.eq_ignore_ascii_case(server) => {
                remember(&ep, &[server]);
                return Ok(ep);
            }
            Ok(ep) => {
                answered = true;
                tried.push(format!("{host} (serves {})", ep.trade_server_real));
            }
            Err(e) => {
                answered |= matches!(&e, Error::Http(h) if h.is_status()) || matches!(&e, Error::Other(_));
                tried.push(format!("{host} ({})", short(&e)));
            }
        }
    }
    // nothing answered and this server worked before: the internet (or the broker) is down, not
    // the address; asking for a probe would send the user after the wrong thing
    if let (false, Some(host)) = (answered, remembered) {
        return Err(Error::Other(format!(
            "cannot reach {server}'s web terminal at {host}: no internet, or the broker is down; it reconnects by itself"
        )));
    }
    Err(Error::Other(format!(
        "no web terminal found for {server:?}. Open the broker's MT5 WebTerminal link from their website and run `mt5 probe <that URL>` once; it will be remembered. Tried: {}",
        if tried.is_empty() { "nothing".into() } else { tried.join("; ") }
    )))
}

fn short(e: &Error) -> String {
    let s = e.to_string();
    if s.contains("dns error") || s.contains("failed to lookup") {
        "no such host".into()
    } else {
        s.chars().take(80).collect()
    }
}

/// Server names from the MetaQuotes directory, optionally filtered (case-insensitive substring).
pub async fn list_servers(filter: Option<&str>) -> Result<Vec<String>> {
    let v: serde_json::Value = http()?.get(SERVER_DIRECTORY).send().await?.error_for_status()?.json().await?;
    let f = filter.map(str::to_lowercase);
    Ok(v.get("mt5")
        .and_then(|a| a.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).filter(|s| f.as_ref().map_or(true, |f| s.to_lowercase().contains(f))).map(String::from).collect())
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn candidate_hosts() {
        std::env::set_var("MT5_HOSTS_FILE", "/nonexistent/hosts.json");
        assert_eq!(candidates("Exness-MT5Trial8")[0], "mt5trial8.exwebterm.com");
        assert!(candidates("HFMarketsGlobal-Live12").contains(&"live-12.webterminal-hfm.com:1951".to_string()));
        assert_eq!(candidates("MetaQuotes-Demo")[0], "web.metatrader.app");
        assert_eq!(candidates("XMGlobal-MT5 8")[0], "mt5-8.xm-bz.com");
        assert_eq!(candidates("https://x.broker.com/terminal?a=1"), vec!["x.broker.com"]);
    }
    #[test]
    fn broker_list() {
        // every entry parses and every pattern uses known placeholders on a real-looking host
        let b = brokers();
        assert!(!b.patterns.is_empty());
        for p in &b.patterns {
            let rest = p.host.replace("{code_dash}", "").replace("{code}", "").replace("{n}", "");
            assert!(!rest.contains('{') && !rest.contains('}') && host_from_input(&p.host.replace('{', "").replace('}', "")).is_some(), "bad pattern {}", p.host);
        }
        assert!(is_builtin("Exness-MT5Real44", "mt5real44.exwebterm.com"));
        assert!(!is_builtin("Exness-MT5Real44", "evil.example.com"));
        assert!(share_url("Foo Bar-Live 3", "a.b.com:443", "Foo & Co").contains("server=Foo%20Bar-Live%203&host=a.b.com%3A443&broker=Foo%20%26%20Co"));
    }
    #[test]
    fn hosts() {
        assert_eq!(host_from_input("https://A.b.com:1951/terminal").unwrap(), "a.b.com:1951");
        assert_eq!(bare_host("a.b.com:1951"), "a.b.com");
        assert_eq!(bare_host("a.b.com"), "a.b.com");
        assert!(host_from_input("Exness-MT5Trial8").is_none());
    }
    #[test]
    fn params() {
        let page = r#"<script>window.__terminal_params = { "trade_server_demo":"Exness-MT5Trial8", "trade_server_real":"Exness-MT5Trial8", "build":6230, "broker": { "name":"Exness {x}" } };</script>"#;
        let e = parse_params("h", page).unwrap();
        assert_eq!((e.trade_server_real.as_str(), e.build, e.broker.as_str()), ("Exness-MT5Trial8", 6230, "Exness {x}"));
    }
}

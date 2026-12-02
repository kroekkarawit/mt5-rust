//! Imported EAS scripts (`docs/eas.md`): the checked store, input handling and the backtest.
//!
//! `mt5 ea import my.eas` runs the checklist (`mt5_script::check`) and keeps the file under
//! `~/.config/mt5-rust/scripts/<name>.eas` (0600). An EA started from it records the file's
//! SHA-256, and the runner refuses a file that changed since: what runs is what was checked.

use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use mt5_script::{InputKind, Script};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::accounts;

/// What an EA started from a script remembers about it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ScriptRef {
    pub name: String,
    pub sha256: String,
    /// the user's input values (missing ones take the script's defaults)
    #[serde(default)]
    pub inputs: Map<String, Value>,
}

fn dir() -> PathBuf {
    accounts::base().join("scripts")
}

fn file(name: &str) -> PathBuf {
    dir().join(format!("{name}.eas"))
}

/// A file name from the script's own name: `My EA v2` → `my-ea-v2`.
fn slug(name: &str) -> String {
    let mut s = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            s.push(c.to_ascii_lowercase());
        } else if !s.ends_with('-') && !s.is_empty() {
            s.push('-');
        }
    }
    s.trim_end_matches('-').chars().take(40).collect()
}

/// Read a script file a user points at, refusing anything that cannot be one before reading it.
fn read_source(path: &Path) -> Result<String> {
    let meta = std::fs::metadata(path).with_context(|| format!("{}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a file", path.display());
    }
    if meta.len() as usize > mt5_script::limits::MAX_SOURCE_BYTES {
        bail!("{} is {} bytes; an EAS script is at most {}", path.display(), meta.len(), mt5_script::limits::MAX_SOURCE_BYTES);
    }
    let bytes = std::fs::read(path)?;
    String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("{} is not UTF-8 text (an .eas file is plain text; .ex5 files cannot be imported)", path.display()))
}

/// `mt5 ea check <file>`: the checklist as JSON.
pub fn check(path: &Path) -> Result<(bool, Value)> {
    let src = read_source(path)?;
    let r = mt5_script::check(&src);
    Ok((r.ok, serde_json::to_value(&r)?))
}

/// `mt5 ea import <file>`: check, then keep a private copy. Returns the stored name.
pub fn import(path: &Path, replace: bool) -> Result<Value> {
    let src = read_source(path)?;
    let r = mt5_script::check(&src);
    if !r.ok {
        let failed: Vec<String> = r.items.iter().filter(|i| !i.ok).map(|i| format!("{}: {}", i.name, i.detail)).collect();
        bail!("not imported, the check failed:\n  {}", failed.join("\n  "));
    }
    let meta = r.meta.clone().context("check passed without meta")?;
    let name = slug(&meta.name);
    if name.is_empty() || name == "threecandle" {
        bail!("meta().name {:?} cannot be used; give the script another name", meta.name);
    }
    let dest = file(&name);
    if let Ok(old) = std::fs::read_to_string(&dest) {
        if old != src && !replace {
            bail!("a different script named {name} is already imported; add --replace to swap it (EAs started from the old file stop until restarted)");
        }
    }
    std::fs::create_dir_all(dir())?;
    std::fs::set_permissions(dir(), std::fs::Permissions::from_mode(0o700))?;
    let tmp = dir().join(format!(".{name}.tmp"));
    {
        let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(src.as_bytes())?;
    }
    std::fs::rename(&tmp, &dest)?;
    // the hash of what passed the check: a file edited by hand afterwards is refused by `load`
    std::fs::write(dir().join(format!("{name}.sha256")), &r.sha256)?;
    Ok(json!({ "imported": name, "sha256": r.sha256, "meta": meta, "inputs": r.inputs, "warnings": r.warnings, "start": format!("mt5 ea start {name} --symbol <SYMBOL> --lots 0.01 --dry-run") }))
}

/// Imported scripts.
pub fn list() -> Vec<Value> {
    let mut out = vec![];
    let Ok(rd) = std::fs::read_dir(dir()) else { return out };
    let mut names: Vec<String> = rd.flatten().filter_map(|e| e.file_name().to_str()?.strip_suffix(".eas").map(String::from)).filter(|n| !n.starts_with('.')).collect();
    names.sort();
    for n in names {
        match std::fs::read_to_string(file(&n)).map_err(anyhow::Error::from).and_then(|s| Script::compile(&s).map_err(anyhow::Error::from)) {
            Ok(s) => out.push(json!({ "name": n, "sha256": s.sha256, "meta": s.meta, "inputs": s.inputs })),
            Err(e) => out.push(json!({ "name": n, "error": format!("{e:#}") })),
        }
    }
    out
}

pub fn remove(name: &str) -> Result<()> {
    let _ = std::fs::remove_file(dir().join(format!("{}.sha256", slug(name))));
    std::fs::remove_file(file(&slug(name))).with_context(|| format!("no imported script {name:?} (mt5 ea scripts)"))
}

pub fn exists(name: &str) -> bool {
    file(&slug(name)).is_file()
}

/// Compile an imported script. With `sha`, refuse a file that is not the one the EA was started
/// with (edited or replaced since).
pub fn load(name: &str, sha: Option<&str>) -> Result<Script> {
    let src = std::fs::read_to_string(file(&slug(name))).with_context(|| format!("no imported script {name:?} (mt5 ea import <file>)"))?;
    let s = Script::compile(&src).map_err(|e| anyhow::anyhow!("{name}: {e}"))?;
    let checked = std::fs::read_to_string(dir().join(format!("{}.sha256", slug(name)))).unwrap_or_default();
    if checked.trim() != s.sha256 {
        bail!("script {name} is not the file that passed the check at import (edited since?); import it again: mt5 ea import <file.eas> --replace");
    }
    if let Some(want) = sha {
        if s.sha256 != want {
            bail!("script {name} changed since this EA was started (sha256 {}… ≠ {}…); start the EA again to accept the new file", &s.sha256[..12], &want[..12.min(want.len())]);
        }
    }
    Ok(s)
}

/// A script, by imported name or by `.eas` path (a path is compiled, not imported).
pub fn resolve(what: &str) -> Result<Script> {
    if what.ends_with(".eas") || what.contains('/') {
        let src = read_source(Path::new(what))?;
        return Script::compile(&src).map_err(|e| anyhow::anyhow!("{what}: {e}"));
    }
    load(what, None)
}

/// Rows for `ea inputs` / the settings form.
pub fn input_rows(s: &Script, values: &Map<String, Value>) -> Vec<Value> {
    let defaults = s.default_inputs();
    s.inputs
        .iter()
        .map(|i| {
            let value = values.get(&i.name).or(defaults.get(&i.name)).cloned().unwrap_or(Value::Null);
            let (kind, min, max, options) = match &i.kind {
                InputKind::Int { min, max, .. } => ("int", min.map(|x| x as f64), max.map(|x| x as f64), None),
                InputKind::Float { min, max, .. } => ("float", *min, *max, None),
                InputKind::Bool { .. } => ("bool", None, None, None),
                InputKind::Enum { options, .. } => ("enum", None, None, Some(options.clone())),
            };
            json!({ "key": i.name, "label": i.label, "type": kind, "min": min.unwrap_or(f64::MIN), "max": max.unwrap_or(f64::MAX), "options": options, "help": i.help, "value": value })
        })
        .collect()
}

/// Parse `key=value` for one script input into JSON (range checks happen in `instantiate`).
pub fn parse_input(s: &Script, key: &str, v: &str) -> Result<Option<Value>> {
    let Some(i) = s.inputs.iter().find(|i| i.name == key) else { return Ok(None) };
    let val = match &i.kind {
        InputKind::Int { .. } => json!(v.parse::<i64>().with_context(|| format!("{key}: a whole number, not {v:?}"))?),
        InputKind::Float { .. } => json!(v.parse::<f64>().ok().filter(|x| x.is_finite()).with_context(|| format!("{key}: a number, not {v:?}"))?),
        InputKind::Bool { .. } => json!(match v.to_lowercase().as_str() {
            "true" | "on" | "yes" | "1" => true,
            "false" | "off" | "no" | "0" => false,
            _ => bail!("{key}: on or off, not {v:?}"),
        }),
        InputKind::Enum { options, .. } => {
            if !options.iter().any(|o| o == v) {
                bail!("{key}: one of {}, not {v:?}", options.join(", "));
            }
            json!(v)
        }
    };
    Ok(Some(val))
}

/// Check a full set of input values against the script (ranges, types).
pub fn validate(s: &Script, values: &Map<String, Value>, symbol: &str) -> Result<()> {
    s.instantiate(values, mt5_script::Symbol { name: symbol.into(), digits: 2, point: 0.01 }).map(|_| ()).map_err(|e| anyhow::anyhow!("{e}"))
}

/// The MT5 timeframe id of a script timeframe.
pub fn mt5_tf(tf: mt5_script::Timeframe) -> mt5_client::Timeframe {
    use mt5_script::Timeframe as T;
    mt5_client::Timeframe(match tf {
        T::M1 => 1,
        T::M5 => 5,
        T::M15 => 15,
        T::M30 => 30,
        T::H1 => 0x4001,
        T::H4 => 0x4004,
        T::D1 => 0x4018,
    })
}

pub fn candle(c: &mt5_client::Candle) -> mt5_script::Candle {
    mt5_script::Candle { t: c.time * 1000, o: c.open, h: c.high, l: c.low, c: c.close, v: c.tick_volume as f64 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slug("My EA  v2!"), "my-ea-v2");
        assert_eq!(slug("../../etc/passwd"), "etc-passwd");
        assert_eq!(slug("ทดสอบ"), "");
    }
}

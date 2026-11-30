//! Named accounts: `mt5 login xm --server "XMGlobal-MT5 8" --login 123` saves
//! `~/.config/mt5-rust/accounts/xm.env` (0600); `mt5 use xm` makes it the default; `-a xm` picks it
//! for one command.

use std::collections::BTreeMap;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use serde::Serialize;

pub fn base() -> PathBuf {
    std::env::var_os("MT5_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config/mt5-rust"))
}

fn dir() -> PathBuf {
    base().join("accounts")
}

pub fn path(name: &str) -> PathBuf {
    dir().join(format!("{name}.env"))
}

pub fn valid_name(name: &str) -> Result<()> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        bail!("account name must be letters, digits, - or _ (got {name:?})");
    }
    Ok(())
}

pub fn current() -> Option<String> {
    std::fs::read_to_string(base().join("current")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty() && path(s).exists())
}

pub fn set_current(name: &str) -> Result<()> {
    valid_name(name)?;
    if !path(name).exists() {
        bail!("no account named {name:?}; add it with `mt5 login {name} --server <server> --login <number>`");
    }
    std::fs::write(base().join("current"), name)?;
    Ok(())
}

pub fn read_env(p: &std::path::Path) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    if let Ok(text) = std::fs::read_to_string(p) {
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                m.insert(k.trim().trim_start_matches("export ").trim().to_string(), v.trim().trim_matches('"').trim_matches('\'').to_string());
            }
        }
    }
    m
}

pub fn save(name: &str, server: &str, login: u64, password: &str) -> Result<()> {
    valid_name(name)?;
    std::fs::create_dir_all(dir())?;
    std::fs::set_permissions(dir(), std::fs::Permissions::from_mode(0o700))?;
    let body = format!("MT5_SERVER={server}\nMT5_LOGIN={login}\nMT5_PASSWORD={password}\n");
    let tmp = dir().join(format!(".{name}.tmp"));
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new().create(true).write(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(body.as_bytes())?;
    }
    std::fs::rename(&tmp, path(name))?;
    Ok(())
}

pub fn rename(from: &str, to: &str) -> Result<()> {
    valid_name(from)?;
    valid_name(to)?;
    if !path(from).exists() {
        bail!("no saved account {from:?}");
    }
    if path(to).exists() {
        bail!("an account named {to:?} already exists");
    }
    let was_current = current().as_deref() == Some(from);
    std::fs::rename(path(from), path(to))?;
    if was_current {
        std::fs::write(base().join("current"), to)?;
    }
    Ok(())
}

/// Server, login and password of a saved account.
pub fn creds(name: &str) -> Result<crate::Creds> {
    valid_name(name)?;
    let env = read_env(&path(name));
    Ok(crate::Creds {
        server: env.get("MT5_SERVER").cloned().with_context(|| format!("no saved account {name:?}"))?,
        login: env.get("MT5_LOGIN").and_then(|s| s.parse().ok()).with_context(|| format!("{name}: bad MT5_LOGIN"))?,
        password: env.get("MT5_PASSWORD").cloned().filter(|p| !p.is_empty()),
    })
}

pub fn forget(name: &str) -> Result<()> {
    valid_name(name)?;
    std::fs::remove_file(path(name)).with_context(|| format!("no account named {name:?}"))?;
    if current().is_none() {
        let _ = std::fs::remove_file(base().join("current"));
    }
    Ok(())
}

#[derive(Serialize, Clone)]
pub struct Entry {
    pub name: String,
    pub server: String,
    pub login: u64,
    pub current: bool,
}

pub fn list() -> Vec<Entry> {
    let cur = current();
    let mut out = vec![];
    if let Ok(rd) = std::fs::read_dir(dir()) {
        for e in rd.flatten() {
            let p = e.path();
            let Some(name) = p.file_stem().and_then(|s| s.to_str()).filter(|_| p.extension().is_some_and(|x| x == "env")) else { continue };
            if name.starts_with('.') {
                continue;
            }
            let env = read_env(&p);
            out.push(Entry {
                name: name.to_string(),
                server: env.get("MT5_SERVER").cloned().unwrap_or_default(),
                login: env.get("MT5_LOGIN").and_then(|s| s.parse().ok()).unwrap_or(0),
                current: cur.as_deref() == Some(name),
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

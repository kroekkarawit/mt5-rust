//! Named accounts: `mt5 login xm --server "XMGlobal-MT5 8" --login 123` saves
//! `~/.config/mt5-rust/accounts/xm.env` (0600); `mt5 use xm` makes it the default; `-a xm` picks it
//! for one command.
//!
//! The password goes to the macOS Keychain (item "mt5-rust", account `login@server`, so renaming
//! a saved account moves nothing); the file then says `MT5_PASSWORD_STORE=keychain`. Accounts
//! saved before that are moved into the Keychain the next time they are used. Where there is no
//! Keychain (Linux, a Raspberry Pi) the password stays in the 0600 file.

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

/// The OS password store. Every function is a no-op failure where there is none.
mod keychain {
    pub const SERVICE: &str = "mt5-rust";

    pub fn key(server: &str, login: u64) -> String {
        format!("{login}@{server}")
    }

    #[cfg(target_os = "macos")]
    pub fn set(key: &str, password: &str) -> bool {
        security_framework::passwords::set_generic_password(SERVICE, key, password.as_bytes()).is_ok()
    }

    #[cfg(target_os = "macos")]
    pub fn get(key: &str) -> Option<String> {
        read(key).ok()
    }

    /// The password, or why macOS would not give it.
    #[cfg(target_os = "macos")]
    pub fn read(key: &str) -> Result<String, String> {
        let b = security_framework::passwords::get_generic_password(SERVICE, key).map_err(|e| format!("{} (code {})", e.message().unwrap_or_else(|| "refused".into()), e.code()))?;
        String::from_utf8(b).map_err(|_| "not text".into())
    }

    #[cfg(target_os = "macos")]
    pub fn delete(key: &str) {
        let _ = security_framework::passwords::delete_generic_password(SERVICE, key);
    }

    #[cfg(not(target_os = "macos"))]
    pub fn set(_: &str, _: &str) -> bool {
        false
    }

    #[cfg(not(target_os = "macos"))]
    pub fn get(_: &str) -> Option<String> {
        None
    }

    #[cfg(not(target_os = "macos"))]
    pub fn read(_: &str) -> Result<String, String> {
        Err("no Keychain on this system".into())
    }

    #[cfg(not(target_os = "macos"))]
    pub fn delete(_: &str) {}
}

/// A saved account's settings. A password still in the file is moved into the Keychain first
/// (kept in the file if that fails). A Keychain password is not read here: most commands go to a
/// running session and need none; `keychain_password` reads it when a login is about to happen.
pub fn read_account(name: &str) -> BTreeMap<String, String> {
    let env = read_env(&path(name));
    let (Some(server), Some(login)) = (env.get("MT5_SERVER").cloned(), env.get("MT5_LOGIN").and_then(|s| s.parse::<u64>().ok())) else { return env };
    let key = keychain::key(&server, login);
    if let Some(pw) = env.get("MT5_PASSWORD").filter(|p| !p.is_empty()) {
        // read back before dropping it from the file: never lose the only copy
        if keychain::set(&key, pw) && keychain::get(&key).as_deref() == Some(pw.as_str()) {
            let _ = write_file(name, &server, login, None);
        }
    }
    env
}

/// The password of `login` on `server` from the Keychain, read now (a login is about to
/// happen). On failure the reason is left in MT5_KEYCHAIN_ERROR for the error message.
pub fn keychain_password(server: &str, login: u64) -> Option<String> {
    let saved = list().into_iter().find(|a| a.login == login && a.server == server)?;
    if !read_env(&path(&saved.name)).get("MT5_PASSWORD_STORE").is_some_and(|s| s == "keychain") {
        return None;
    }
    let (name, key) = (saved.name, keychain::key(server, login));
    match keychain::read(&key) {
        Ok(pw) => Some(pw),
        Err(e) => {
            std::env::set_var("MT5_KEYCHAIN_ERROR", format!("the macOS Keychain did not give this program the password of {key}: {e}. Allow it in Keychain Access (item \"{key}\", service mt5-rust → Access Control), or log in again: mt5 login {name} --server \"{server}\" --login {login}"));
            None
        }
    }
}

pub fn save(name: &str, server: &str, login: u64, password: &str) -> Result<()> {
    valid_name(name)?;
    let key = keychain::key(server, login);
    let in_keychain = keychain::set(&key, password) && keychain::get(&key).as_deref() == Some(password);
    write_file(name, server, login, (!in_keychain).then_some(password))
}

/// Write the account file; `password: None` means it is in the Keychain.
fn write_file(name: &str, server: &str, login: u64, password: Option<&str>) -> Result<()> {
    valid_name(name)?;
    std::fs::create_dir_all(dir())?;
    std::fs::set_permissions(dir(), std::fs::Permissions::from_mode(0o700))?;
    let body = match password {
        Some(pw) => format!("MT5_SERVER={server}\nMT5_LOGIN={login}\nMT5_PASSWORD={pw}\n"),
        None => format!("MT5_SERVER={server}\nMT5_LOGIN={login}\nMT5_PASSWORD_STORE=keychain\n"),
    };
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
    let env = read_account(name);
    Ok(crate::Creds {
        server: env.get("MT5_SERVER").cloned().with_context(|| format!("no saved account {name:?}"))?,
        login: env.get("MT5_LOGIN").and_then(|s| s.parse().ok()).with_context(|| format!("{name}: bad MT5_LOGIN"))?,
        password: env.get("MT5_PASSWORD").cloned().filter(|p| !p.is_empty()),
    })
}

pub fn forget(name: &str) -> Result<()> {
    valid_name(name)?;
    let env = read_env(&path(name));
    if let (Some(server), Some(login)) = (env.get("MT5_SERVER"), env.get("MT5_LOGIN").and_then(|s| s.parse::<u64>().ok())) {
        // another saved name for the same account still needs the password
        let shared = list().iter().any(|a| a.name != name && a.login == login && a.server.eq_ignore_ascii_case(server));
        if !shared {
            keychain::delete(&keychain::key(server, login));
        }
    }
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

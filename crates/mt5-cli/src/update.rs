//! `mt5 update` and the "new version available" note printed when the trading screen closes.
//!
//! The binary knows the commit it was built from (build.rs). GitHub's compare API says how many
//! commits `main` (a release download: the latest release) has gained since then. The answer is
//! cached for a few hours, so the check costs one small request now and then, made in the
//! background while the screen is open.
//!
//! Three ways to update, by how this binary was installed:
//! - release download (`install.sh`): fetch the newer release for the same target, check its
//!   SHA-256 against the release's SHA256SUMS, swap the file
//! - built from a clone (README): `git pull` + `cargo install` from it
//! - anything else: `cargo install --git`

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::{accounts, daemon, Creds};

pub const REPO: &str = "kroekkarawit/mt5-rust";
/// Commit this binary was built from ("" if it was built outside a git checkout).
pub const BUILT: &str = env!("MT5_GIT_SHA");
/// Target triple of a release download (None: built from source).
const RELEASE_TARGET: Option<&str> = option_env!("MT5_RELEASE_TARGET");
const RECHECK: Duration = Duration::from_secs(6 * 3600);

/// "0.1.0 (2b3d898)" for `mt5 --version`.
pub fn version() -> &'static str {
    static V: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    V.get_or_init(|| match BUILT.get(..7) {
        Some(s) => format!("{} ({s})", env!("CARGO_PKG_VERSION")),
        None => env!("CARGO_PKG_VERSION").to_string(),
    })
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Status {
    /// unix seconds of the check
    checked: i64,
    /// the build it was checked for
    built: String,
    /// commits on main since that build
    behind: u32,
    latest: String,
    /// first lines of the newest commit messages
    titles: Vec<String>,
}

fn cache_path() -> PathBuf {
    accounts::base().join("update.json")
}

fn cached() -> Option<Status> {
    serde_json::from_str(&std::fs::read_to_string(cache_path()).ok()?).ok()
}

fn store(s: &Status) {
    if let Ok(t) = serde_json::to_string(s) {
        let tmp = cache_path().with_extension("json.tmp");
        if std::fs::write(&tmp, t).is_ok() {
            let _ = std::fs::rename(tmp, cache_path());
        }
    }
}

fn disabled() -> bool {
    BUILT.is_empty() || std::env::var_os("MT5_NO_UPDATE_CHECK").is_some()
}

fn http() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder().user_agent("mt5-rust").timeout(Duration::from_secs(60)).build()?)
}

/// Tag of the newest release.
async fn latest_release() -> Result<String> {
    let r = http()?.get(format!("https://api.github.com/repos/{REPO}/releases/latest")).header("Accept", "application/vnd.github+json").send().await?;
    if !r.status().is_success() {
        bail!("no release found on GitHub ({})", r.status());
    }
    let v: serde_json::Value = r.json().await?;
    v["tag_name"].as_str().map(String::from).context("release without a tag")
}

/// Ask GitHub how far `main` (a release download: the latest release) is ahead of this build.
async fn fetch() -> Result<Status> {
    let http = http()?;
    let to = if RELEASE_TARGET.is_some() { latest_release().await? } else { "main".to_string() };
    let url = format!("https://api.github.com/repos/{REPO}/compare/{BUILT}...{to}");
    let r = http.get(&url).header("Accept", "application/vnd.github+json").send().await?;
    if !r.status().is_success() {
        // e.g. 404: this build's commit was never pushed (a local change)
        bail!("GitHub answered {}", r.status());
    }
    let v: serde_json::Value = r.json().await?;
    let behind = if v["status"] == "ahead" { v["ahead_by"].as_u64().unwrap_or(0) as u32 } else { 0 };
    let commits = v["commits"].as_array().cloned().unwrap_or_default();
    let titles = commits.iter().rev().take(5).filter_map(|c| c.pointer("/commit/message")?.as_str()?.lines().next().map(String::from)).collect();
    let latest = commits.last().and_then(|c| c["sha"].as_str()).unwrap_or(BUILT).to_string();
    Ok(Status { checked: crate::now(), built: BUILT.into(), behind, latest, titles })
}

/// Start a background check unless a recent answer is cached. Never blocks, never fails loudly.
pub fn spawn_check() -> Option<tokio::task::JoinHandle<()>> {
    if disabled() {
        return None;
    }
    if cached().is_some_and(|s| s.built == BUILT && crate::now() - s.checked < RECHECK.as_secs() as i64) {
        return None;
    }
    Some(tokio::spawn(async {
        if let Ok(s) = fetch().await {
            store(&s);
        }
    }))
}

/// After the screen closed: say so if a newer version is out (waits briefly for a check in flight).
pub async fn exit_notice(check: Option<tokio::task::JoinHandle<()>>) {
    if let Some(h) = check {
        let _ = tokio::time::timeout(Duration::from_millis(1500), h).await;
    }
    let Some(s) = cached().filter(|s| s.built == BUILT && s.behind > 0) else { return };
    let (y, b, r) = if std::io::IsTerminal::is_terminal(&std::io::stdout()) { ("\x1b[33m", "\x1b[1m", "\x1b[0m") } else { ("", "", "") };
    println!("{y}A new version of mt5 is available ({} new commit{}):{r}", s.behind, if s.behind == 1 { "" } else { "s" });
    for t in &s.titles {
        println!("  • {t}");
    }
    if s.behind as usize > s.titles.len() {
        println!("  … and {} more", s.behind as usize - s.titles.len());
    }
    println!("Update with: {b}mt5 update{r}");
}

// ------------------------------------------------------------------ mt5 update

/// The clone this binary was built from, if it is a normal checkout (README install), not
/// cargo's own copy under ~/.cargo/git.
fn source_repo() -> Option<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent()?.parent()?.to_path_buf();
    let in_cargo = root.components().any(|c| c.as_os_str() == ".cargo");
    (root.join(".git").exists() && !in_cargo).then_some(root)
}

fn run(cmd: &mut Command, what: &str) -> Result<()> {
    let st = cmd.status().with_context(|| format!("could not run {what}"))?;
    if !st.success() {
        bail!("{what} failed ({st})");
    }
    Ok(())
}

fn git_out(repo: &Path, args: &[&str]) -> Result<String> {
    let o = Command::new("git").arg("-C").arg(repo).args(args).output().context("git is not installed")?;
    if !o.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

pub async fn command(check_only: bool, from_github: bool) -> Result<i32> {
    if check_only {
        if BUILT.is_empty() {
            bail!("this build does not know its commit (built outside git), so it cannot compare");
        }
        let s = fetch().await?;
        store(&s);
        if s.behind == 0 {
            println!("mt5 {} is up to date", version());
        } else {
            exit_notice(None).await;
        }
        return Ok(0);
    }
    if let (Some(target), false) = (RELEASE_TARGET, from_github) {
        let s = fetch().await?;
        store(&s);
        if s.behind == 0 {
            println!("mt5 {} is already the latest release", version());
            return Ok(0);
        }
        let tag = latest_release().await?;
        println!("Downloading mt5 {tag} ({target}) …");
        replace_binary(&tag, target).await?;
        let _ = std::fs::remove_file(cache_path());
        let new = Command::new(crate::exe()?).arg("--version").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        println!("\nUpdated: {} → {}", version(), new.trim_start_matches("mt5 "));
        restart_sessions().await;
        return Ok(0);
    }
    if Command::new("cargo").arg("--version").output().is_err() {
        bail!("`mt5 update` builds with cargo, which is not installed: get Rust from https://rustup.rs, then run it again");
    }
    let repo = source_repo().filter(|_| !from_github);
    match &repo {
        Some(repo) => {
            // the clone it was installed from: pull it, then reinstall from it
            if !git_out(repo, &["status", "--porcelain", "--untracked-files=no"])?.is_empty() {
                bail!("{} has uncommitted changes; commit or stash them first (or `mt5 update --github` to install from GitHub instead)", repo.display());
            }
            let branch = git_out(repo, &["rev-parse", "--abbrev-ref", "HEAD"])?;
            if branch != "main" {
                bail!("{} is on branch {branch}, not main; switch to main first (or `mt5 update --github`)", repo.display());
            }
            println!("Updating {} …", repo.display());
            run(Command::new("git").arg("-C").arg(repo).args(["pull", "--ff-only", "origin", "main"]), "git pull")?;
            let head = git_out(repo, &["rev-parse", "HEAD"])?;
            if head == BUILT {
                println!("mt5 {} is already the latest", version());
                store(&Status { checked: crate::now(), built: BUILT.into(), latest: head, ..Default::default() });
                return Ok(0);
            }
            run(Command::new("cargo").current_dir(repo).args(["install", "--path", "crates/mt5-cli", "--locked", "--force"]), "cargo install")?;
        }
        None => {
            if !BUILT.is_empty() && !from_github {
                if let Ok(s) = fetch().await {
                    if s.behind == 0 {
                        println!("mt5 {} is already the latest", version());
                        store(&s);
                        return Ok(0);
                    }
                }
            }
            println!("Installing the latest mt5 from github.com/{REPO} …");
            run(Command::new("cargo").args(["install", "--git", &format!("https://github.com/{REPO}"), "mt5-cli", "--locked", "--force"]), "cargo install")?;
        }
    }
    let _ = std::fs::remove_file(cache_path());
    let new = Command::new(crate::exe()?).arg("--version").output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
    println!("\nUpdated: {} → {}", version(), new.trim_start_matches("mt5 "));
    restart_sessions().await;
    Ok(0)
}

/// Download release `tag` for `target`, check it against the release's SHA256SUMS and swap it in
/// for the running binary (a rename: running processes keep the old file until they restart).
async fn replace_binary(tag: &str, target: &str) -> Result<()> {
    use sha2::{Digest, Sha256};
    let base = format!("https://github.com/{REPO}/releases/download/{tag}");
    let asset = format!("mt5-{target}.tar.gz");
    let get = |url: String| async move {
        let r = http()?.get(&url).send().await?;
        if !r.status().is_success() {
            bail!("{url}: {}", r.status());
        }
        Ok::<_, anyhow::Error>(r.bytes().await?)
    };
    let sums = String::from_utf8_lossy(&get(format!("{base}/SHA256SUMS")).await?).to_string();
    let want = sums.lines().find_map(|l| l.strip_suffix(asset.as_str()).map(|h| h.trim().to_lowercase())).with_context(|| format!("{asset} is not in the release's SHA256SUMS"))?;
    let data = get(format!("{base}/{asset}")).await?;
    let got = Sha256::digest(&data).iter().map(|b| format!("{b:02x}")).collect::<String>();
    if got != want {
        bail!("checksum mismatch for {asset}: expected {want}, got {got}; nothing was changed");
    }
    let exe = crate::exe()?.canonicalize()?;
    let dir = exe.parent().context("binary without a directory")?;
    let work = dir.join(format!(".mt5-update-{}", std::process::id()));
    std::fs::create_dir_all(&work).with_context(|| format!("cannot write to {}", dir.display()))?;
    let result = (|| {
        std::fs::write(work.join(&asset), &data)?;
        run(Command::new("tar").arg("-xzf").arg(work.join(&asset)).arg("-C").arg(&work), "tar")?;
        let new = work.join("mt5");
        std::fs::set_permissions(&new, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        std::fs::rename(&new, &exe).with_context(|| format!("cannot replace {}", exe.display()))
    })();
    let _ = std::fs::remove_dir_all(&work);
    result
}

/// Background sessions keep running the old binary: restart them (EAs resume by themselves).
async fn restart_sessions() {
    let running = daemon::sessions().await;
    if running.is_empty() {
        return;
    }
    let saved = accounts::list();
    for (server, login, pid) in running {
        let bare = Creds { server: server.clone(), login, password: None };
        let label = format!("{login}@{server}");
        // a session that can restart itself keeps its login: no Keychain prompt
        if daemon::restart(&bare).await.is_ok() {
            println!("  session {label}: restarted on the new version");
            continue;
        }
        if !daemon::stop(&bare).await {
            println!("  session {label}: could not stop it; run `mt5 daemon stop` for it later");
            continue;
        }
        // it finishes an order in flight and logs out first: wait until the process is gone
        for _ in 0..450 {
            if !Command::new("kill").args(["-0", &pid.to_string()]).output().is_ok_and(|o| o.status.success()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // its password is in the saved account; without one the session simply starts on next use
        let creds = saved.iter().find(|a| a.server == server && a.login == login).and_then(|a| accounts::creds(&a.name).ok());
        match creds {
            Some(c) => {
                match daemon::ensure(&c).await {
                    Ok(()) => println!("  session {label}: restarted on the new version"),
                    Err(e) => println!("  session {label}: stopped; restart failed ({e:#}); it starts on the next command"),
                }
            }
            None => println!("  session {label}: stopped; it starts on the next command"),
        }
    }
}

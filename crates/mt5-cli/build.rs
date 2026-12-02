//! Record which commit this binary was built from (for `mt5 update` and `mt5 --version`).
use std::process::Command;

fn main() {
    let git = |args: &[&str]| Command::new("git").args(args).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let sha = git(&["rev-parse", "HEAD"]).unwrap_or_default();
    println!("cargo:rustc-env=MT5_GIT_SHA={sha}");
    // set by the release workflow: this binary is a release download, `mt5 update` replaces it
    // with the newer release for the same target instead of building from source
    println!("cargo:rerun-if-env-changed=MT5_RELEASE_TARGET");
    if let Ok(t) = std::env::var("MT5_RELEASE_TARGET") {
        println!("cargo:rustc-env=MT5_RELEASE_TARGET={t}");
    }
    // rebuild when HEAD moves (a commit, a pull, a checkout)
    if let Some(dir) = git(&["rev-parse", "--absolute-git-dir"]) {
        println!("cargo:rerun-if-changed={dir}/HEAD");
        println!("cargo:rerun-if-changed={dir}/refs/heads");
        println!("cargo:rerun-if-changed={dir}/packed-refs");
    }
}

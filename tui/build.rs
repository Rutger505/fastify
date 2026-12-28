//! Embeds the build's git commit as FASTIFY_TUI_COMMIT / FASTIFY_TUI_COMMIT_SHORT (`fastify --version`, the
//! later update check). `cargo install --git` builds in a real git checkout, so this works there
//! too. No git or no commit: "unknown". Override with env FASTIFY_TUI_COMMIT.
//! Also builds in the log upload key ([`logs_key`]).

use std::path::{Path, PathBuf};
use std::process::Command;

fn git(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).output().ok()?;
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (out.status.success() && !s.is_empty()).then_some(s)
}

/// Writes `$OUT_DIR/logs_key.rs` from the same file as `mobile/app/build.gradle.kts`; a file and not
/// `cargo:rustc-env`, which cargo prints with `-vv`.
fn logs_key() {
    println!("cargo:rerun-if-env-changed=FASTIFY_LOGS_ENV");
    let path = std::env::var_os("FASTIFY_LOGS_ENV")
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config/fastify-logs/env")));
    // A missing file would make cargo rerun this script on every build.
    let text = path.filter(|p| p.is_file()).map(|p| {
        println!("cargo:rerun-if-changed={}", p.display());
        std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("reading {}: {e}", p.display()))
    });
    let get = |key: &str| {
        text.as_deref()?.lines().find_map(|line| {
            let (k, v) = line.trim().trim_start_matches("export ").split_once('=')?;
            let v = v.trim().trim_matches(['"', '\'']);
            (k.trim() == key && !v.is_empty()).then(|| v.to_string())
        })
    };
    let key = get("FASTIFY_LOGS_ACCESS_KEY")
        .zip(get("FASTIFY_LOGS_SECRET_KEY"))
        .map(|(access, secret)| (access, secret, get("FASTIFY_LOGS_BUCKET").unwrap_or_else(|| "fastify-logs".into())));
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("set by cargo")).join("logs_key.rs");
    std::fs::write(&out, format!("pub const KEY: Option<(&str, &str, &str)> = {key:?};\n")).expect("writing logs_key.rs");
}

fn main() {
    logs_key();
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=FASTIFY_TUI_COMMIT");
    let dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("set by cargo"));

    // Rebuild when HEAD moves: HEAD itself, the branch it points at, packed refs.
    if let Some(git_dir) = git(&dir, &["rev-parse", "--absolute-git-dir"]) {
        let git_dir = PathBuf::from(git_dir);
        let common = git(&dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"])
            .map(PathBuf::from)
            .unwrap_or_else(|| git_dir.clone());
        let mut watch = vec![git_dir.join("HEAD"), common.join("packed-refs")];
        if let Some(branch) = git(&dir, &["symbolic-ref", "-q", "HEAD"]) {
            watch.push(common.join(branch));
        }
        // A missing file would make cargo rerun this script on every build.
        for p in watch.iter().filter(|p| p.exists()) {
            println!("cargo:rerun-if-changed={}", p.display());
        }
    }

    let commit = std::env::var("FASTIFY_TUI_COMMIT")
        .ok()
        .or_else(|| git(&dir, &["rev-parse", "HEAD"]))
        .filter(|c| c.len() == 40 && c.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|c| c.to_ascii_lowercase())
        .unwrap_or_else(|| "unknown".into());
    let short = if commit == "unknown" { commit.clone() } else { commit[..7].to_string() };
    println!("cargo:rustc-env=FASTIFY_TUI_COMMIT={commit}");
    println!("cargo:rustc-env=FASTIFY_TUI_COMMIT_SHORT={short}");
}

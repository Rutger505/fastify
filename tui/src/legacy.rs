//! TRANSITIONAL (Dec 2026): this program was called `fastui`, with its own repo, directories and
//! user unit. Remove this module, its calls and the `fastui` alias once every install runs as `fastify`.
//!
//! - [`move_dirs`] (every start): `~/.config/fastui` etc. become `fastify`, with a symlink at the old
//!   place so a still running fastui keeps writing to the same files.
//! - [`hand_over`] (`update-listen`): the last release in the old repo is this binary, installed as
//!   `fastui` and run by `fastui-update.service`. It installs itself as `fastify`, starts
//!   `fastify-update.service` and ends; that one then removes the old unit.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use directories::ProjectDirs;
use tracing::{info, warn};

use crate::paths::Paths;
use crate::update::{Target, current_exe, setup};

const OLD: &str = "fastui";
const OLD_UNIT: &str = "fastui-update.service";

/// Runs before logging starts (the log is in one of these directories): returns the lines to log.
pub fn move_dirs(paths: &Paths) -> Vec<Result<String>> {
    let (Some(old), Some(new)) = (ProjectDirs::from("", "", OLD), ProjectDirs::from("", "", "fastify")) else { return vec![] };
    let mut pairs = vec![
        (old.config_dir(), new.config_dir(), &paths.config_dir),
        (old.data_dir(), new.data_dir(), &paths.data_dir),
        (old.cache_dir(), new.cache_dir(), &paths.cache_dir),
    ];
    if let (Some(o), Some(n)) = (old.state_dir(), new.state_dir()) {
        pairs.push((o, n, &paths.state_dir));
    }
    let mut lines = Vec::new();
    for (old, new, used) in pairs {
        // Overridden (tests, a second account): not ours to move.
        if new != used.as_path() {
            continue;
        }
        match move_dir(old, new) {
            Ok(true) => lines.push(Ok(format!("{} moved to {}", old.display(), new.display()))),
            Ok(false) => {}
            Err(e) => lines.push(Err(e)),
        }
    }
    lines
}

/// Ok(false): nothing to move.
fn move_dir(old: &Path, new: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(old) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("reading {}", old.display())),
    }
    match std::fs::rename(old, new) {
        Ok(()) => {}
        // Another start was first.
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).with_context(|| format!("moving {} to {}", old.display(), new.display())),
    }
    std::os::unix::fs::symlink(new, old).with_context(|| format!("linking {} to {}", old.display(), new.display()))?;
    rename_logs(new)?;
    Ok(true)
}

fn rename_logs(state: &Path) -> Result<()> {
    for (from, to) in [("fastui.log", "fastify.log"), ("fastui.log.1", "fastify.log.1")] {
        match std::fs::rename(state.join(from), state.join(to)) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("renaming {from} in {}", state.display())),
        }
    }
    // The upload marker names the log file it points into.
    let marker = state.join("log_upload.json");
    match std::fs::read_to_string(&marker) {
        Ok(t) => std::fs::write(&marker, t.replace("\"fastui.log", "\"fastify.log")).with_context(|| format!("writing {}", marker.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("reading {}", marker.display())),
    }
}

/// Start of `update-listen`. Ok(true): `fastify-update.service` took over, this process is done.
pub fn hand_over() -> Result<bool> {
    let target = Target::detect()?;
    let exe = current_exe()?;
    if exe.file_name().is_some_and(|n| n == OLD) {
        install_as(&exe, &target.bin)?;
        alias(&exe, &target.bin)?;
    }
    if in_old_unit() {
        info!("running as {OLD_UNIT}: starting {}.service instead", setup::UNIT);
        setup::run(true)?;
        return Ok(true);
    }
    if let Err(e) = remove_old_install(&target.bin) {
        warn!("removing the old fastui install failed, retried at the next start: {e:#}");
    }
    Ok(false)
}

fn in_old_unit() -> bool {
    std::fs::read_to_string("/proc/self/cgroup").is_ok_and(|c| c.contains(&format!("/{OLD_UNIT}")))
}

/// Copies this binary to `bin`, unless one is there already (the workstation installer was first).
fn install_as(exe: &Path, bin: &Path) -> Result<()> {
    if bin.is_file() {
        return Ok(());
    }
    let part = sibling(bin, ".fastify.handover");
    std::fs::copy(exe, &part).with_context(|| format!("copying {} to {}", exe.display(), part.display()))?;
    std::fs::rename(&part, bin).with_context(|| format!("installing {}", bin.display()))?;
    info!(bin = %bin.display(), "installed as fastify");
    Ok(())
}

/// `old` becomes a symlink to `bin`: keybinds and scripts that still say `fastui` keep working.
fn alias(old: &Path, bin: &Path) -> Result<()> {
    match std::fs::symlink_metadata(old) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", old.display())),
    }
    let part = sibling(old, ".fastui.alias");
    let _ = std::fs::remove_file(&part);
    std::os::unix::fs::symlink(bin, &part).with_context(|| format!("linking {} to {}", part.display(), bin.display()))?;
    std::fs::rename(&part, old).with_context(|| format!("replacing {}", old.display()))?;
    info!(alias = %old.display(), "fastui is now an alias of fastify");
    Ok(())
}

fn sibling(path: &Path, name: &str) -> PathBuf {
    path.with_file_name(name)
}

fn remove_old_install(bin: &Path) -> Result<()> {
    let unit = setup::unit_dir()?.join(OLD_UNIT);
    if unit.is_file() {
        setup::systemctl(&["disable", "--now", "--quiet", OLD_UNIT])?;
        std::fs::remove_file(&unit).with_context(|| format!("removing {}", unit.display()))?;
        setup::systemctl(&["daemon-reload"])?;
        info!("{OLD_UNIT} removed");
    }
    alias(&sibling(bin, OLD), bin)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_a_directory_once_and_links_the_old_name() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("fastui"), dir.path().join("fastify"));
        assert!(!move_dir(&old, &new).unwrap());
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("fastui.log"), "a\n").unwrap();
        std::fs::write(old.join("log_upload.json"), r#"{"version":1,"marker":{"file":"fastui.log","offset":2}}"#).unwrap();
        std::fs::write(old.join("queue.json"), "{}").unwrap();
        assert!(move_dir(&old, &new).unwrap());
        assert!(new.join("queue.json").is_file());
        assert!(new.join("fastify.log").is_file() && !new.join("fastui.log").exists());
        assert!(std::fs::read_to_string(new.join("log_upload.json")).unwrap().contains(r#""file":"fastify.log""#));
        // A running fastui still finds its files.
        assert!(old.join("queue.json").is_file());
        assert!(!move_dir(&old, &new).unwrap());
    }

    #[test]
    fn never_overwrites_existing_data() {
        let dir = tempfile::tempdir().unwrap();
        let (old, new) = (dir.path().join("fastui"), dir.path().join("fastify"));
        for d in [&old, &new] {
            std::fs::create_dir(d).unwrap();
            std::fs::write(d.join("queue.json"), d.to_str().unwrap()).unwrap();
        }
        assert!(move_dir(&old, &new).is_err());
        assert_eq!(std::fs::read_to_string(new.join("queue.json")).unwrap(), new.to_str().unwrap());
        assert!(old.join("queue.json").is_file());
    }

    #[test]
    fn old_binary_becomes_an_alias() {
        let dir = tempfile::tempdir().unwrap();
        let (old, bin) = (dir.path().join("fastui"), dir.path().join("fastify"));
        std::fs::write(&old, "binary").unwrap();
        install_as(&old, &bin).unwrap();
        alias(&old, &bin).unwrap();
        assert_eq!(std::fs::read_link(&old).unwrap(), bin);
        assert_eq!(std::fs::read_to_string(&old).unwrap(), "binary");
        alias(&old, &bin).unwrap();
    }
}

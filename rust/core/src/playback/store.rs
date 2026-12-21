//! Small JSON files: atomic writes (tmp + rename), tolerant reads.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use serde::de::DeserializeOwned;

pub fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> io::Result<()> {
    write_atomic(path, &serde_json::to_vec(value)?)
}

/// Unique tmp name per write: concurrent writers of the same path must not share (and rename away) one tmp file.
fn write_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let context = |what: &str, p: &Path, e: io::Error| io::Error::new(e.kind(), format!("{what} {}: {e}", p.display()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| context("creating", dir, e))?;
    }
    let tmp = tmp_path(path);
    let res = std::fs::write(&tmp, data)
        .map_err(|e| context("writing", &tmp, e))
        .and_then(|_| std::fs::rename(&tmp, path).map_err(|e| context("renaming to", path, e)));
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

fn tmp_path(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(format!(".{}-{n}.tmp", std::process::id()));
    path.with_file_name(name)
}

/// None when missing; unreadable/corrupt files are logged and treated as missing.
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let data = match std::fs::read(path) {
        Ok(d) => d,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return None,
        Err(e) => {
            log::warn!("reading {} failed, ignoring it: {e}", path.display());
            return None;
        }
    };
    match serde_json::from_slice(&data) {
        Ok(v) => Some(v),
        Err(e) => {
            log::warn!("{} is corrupt, ignoring it: {e}", path.display());
            None
        }
    }
}

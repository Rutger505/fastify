//! Small JSON files: atomic writes (tmp + rename), tolerant reads.

use std::io;
use std::path::Path;

use serde::Serialize;
use serde::de::DeserializeOwned;

pub fn write_json<T: Serialize + ?Sized>(path: &Path, value: &T) -> io::Result<()> {
    let context = |what: &str, p: &Path, e: io::Error| io::Error::new(e.kind(), format!("{what} {}: {e}", p.display()));
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| context("creating", dir, e))?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec(value)?;
    std::fs::write(&tmp, data).map_err(|e| context("writing", &tmp, e))?;
    std::fs::rename(&tmp, path).map_err(|e| context("renaming to", path, e))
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

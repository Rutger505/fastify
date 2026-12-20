//! The one audio cache: librespot's [Cache] in Android's noBackupFilesDir (not cacheDir: Android
//! clears that on low storage), bounded by a size limit (Settings, default 8 GB) and evicted
//! least-recently-PLAYED first.
//!
//! - librespot's limiter orders files by atime at startup (mtime only when atime is missing) and
//!   bumps a file in memory when it's opened. Android mounts /data noatime, so on disk the order
//!   would be "first cached". [open_played] stamps atime + mtime on every play, so the order
//!   survives restarts.
//! - Files can still vanish behind the cache (app data cleared, crash mid-clear). Missing files are
//!   cache misses (refetched); [check_shrink] logs at startup when files disappeared that LRU
//!   didn't remove.
//! - [migrate_downloads] moves the old pinned downloads (files/downloads/<track>.ogg, same raw
//!   encrypted bytes as cache files) into the cache once.

use std::fs::{self, File, FileTimes};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use librespot_core::FileId;
use librespot_core::cache::Cache;
use serde::{Deserialize, Serialize};

use crate::keystore::KeyStore;

/// LRU never takes the cache further below its limit than about one file, so a cache this far
/// under the limit that lost files was cleared by someone else (Android, a crash mid-clear).
const LRU_SLACK: u64 = 64 * 1024 * 1024;

/// Files + bytes in the audio dir.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Usage {
    pub files: u64,
    pub bytes: u64,
}

impl Usage {
    pub fn mb(&self) -> u64 {
        self.bytes / (1024 * 1024)
    }
}

/// Walks the audio dir (librespot layout: <2 hex>/<38 hex>). A missing dir is empty.
pub(crate) fn scan(dir: &Path) -> Usage {
    let mut u = Usage::default();
    let Ok(entries) = fs::read_dir(dir) else {
        return u;
    };
    for e in entries.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        if ft.is_dir() {
            let sub = scan(&e.path());
            u.files += sub.files;
            u.bytes += sub.bytes;
        } else if ft.is_file() {
            u.files += 1;
            u.bytes += e.metadata().map(|m| m.len()).unwrap_or(0);
        }
    }
    u
}

/// Opens a cached file for playback and marks it played: librespot's limiter in memory (inside
/// `Cache::file`) and atime/mtime on disk, which the limiter reads at the next start.
pub(crate) fn open_played(cache: &Cache, file_id: FileId) -> Option<File> {
    let file = cache.file(file_id)?;
    let now = SystemTime::now();
    if let Err(e) = file.set_times(FileTimes::new().set_accessed(now).set_modified(now)) {
        // Only costs LRU accuracy after a restart.
        log::warn!("audio cache: could not stamp {file_id} as played: {e}");
    }
    Some(file)
}

/// Deletes every file in the audio dir. Returns what was there. Callers rescan the limiter.
pub(crate) fn clear(dir: &Path) -> io::Result<Usage> {
    let before = scan(dir);
    match fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    // librespot recreates the <2 hex> subdirs on save, but the root must exist for its scans.
    fs::create_dir_all(dir)?;
    Ok(before)
}

/// Last known usage, in filesDir (outside the audio dir, so it survives the dir being wiped).
pub(crate) struct Record(PathBuf);

impl Record {
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    pub fn load(&self) -> Option<Usage> {
        serde_json::from_slice(&fs::read(&self.0).ok()?).ok()
    }

    pub fn save(&self, u: Usage) {
        let tmp = self.0.with_extension("tmp");
        let res = serde_json::to_vec(&u)
            .map_err(io::Error::other)
            .and_then(|data| fs::write(&tmp, data))
            .and_then(|_| fs::rename(&tmp, &self.0));
        if let Err(e) = res {
            log::warn!("audio cache: could not save usage record {:?}: {e}", self.0);
        }
    }
}

/// Files that disappeared since `prev` without LRU explaining it: `now` lost files and is well
/// below the limit (LRU only evicts above it, down to about the limit). None when nothing is
/// missing or LRU could have done it.
pub(crate) fn unexplained_loss(prev: Usage, now: Usage, limit: u64) -> Option<u64> {
    let lost = prev.files.checked_sub(now.files).filter(|&n| n > 0)?;
    (now.files == 0 || now.bytes + LRU_SLACK < limit).then_some(lost)
}

/// Startup check, before anything touches the dir: logs when the audio cache was cleared or
/// shrunk outside the app since the last record.
pub(crate) fn check_shrink(record: &Record, now: Usage, limit: u64) {
    let Some(prev) = record.load() else {
        log::debug!("audio cache: no usage record yet, {} files, {} MB", now.files, now.mb());
        return;
    };
    match unexplained_loss(prev, now, limit) {
        Some(lost) => log::info!(
            "audio cache {} outside the app: at least {lost} files gone ({} files, {} MB -> {} files, {} MB); they refetch when played",
            if now.files == 0 { "cleared" } else { "shrunk" },
            prev.files,
            prev.mb(),
            now.files,
            now.mb()
        ),
        None => log::debug!(
            "audio cache: {} files, {} MB (last record {} files, {} MB)",
            now.files,
            now.mb(),
            prev.files,
            prev.mb()
        ),
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Migration {
    /// Moved into the cache.
    pub moved: u64,
    /// Already in the cache (same file id): the download copy is deleted.
    pub duplicate: u64,
    /// No key entry (can't be played or placed), unfinished (.part) or unknown files.
    pub dropped: u64,
}

/// Moves the old pinned downloads (`<track>.ogg`) into the cache, keyed by the file id from the
/// key store, then deletes the dir. One rename per file, so an interrupted run just continues
/// next start. Call before the cache's limiter scans the audio dir, so it counts (and prunes)
/// the moved files. `cache_path` is librespot's `Cache::file_path`.
pub(crate) fn migrate_downloads(
    dir: &Path,
    keys: &KeyStore,
    cache_path: impl Fn(FileId) -> Option<PathBuf>,
) -> io::Result<Migration> {
    let mut m = Migration::default();
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(m),
        Err(e) => return Err(e),
    };
    for e in entries.flatten() {
        let path = e.path();
        let name = e.file_name().to_string_lossy().into_owned();
        let target = name
            .strip_suffix(".ogg")
            .and_then(|track| keys.get(track))
            .and_then(|entry| cache_path(entry.file_id()));
        let Some(target) = target else {
            log::debug!("migration: dropping {name} (no key entry or not a track file)");
            remove(&path, &mut m.dropped);
            continue;
        };
        if target.exists() {
            log::debug!("migration: {name} already cached");
            remove(&path, &mut m.duplicate);
            continue;
        }
        match move_file(&path, &target) {
            Ok(()) => m.moved += 1,
            Err(err) => {
                log::warn!("migration: moving {name} to {target:?} failed: {err}");
                remove(&path, &mut m.dropped);
            }
        }
    }
    fs::remove_dir_all(dir)?;
    Ok(m)
}

fn remove(path: &Path, count: &mut u64) {
    let res = if path.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    };
    match res {
        Ok(()) => *count += 1,
        Err(e) => log::warn!("migration: removing {path:?} failed: {e}"),
    }
}

/// Rename (same filesystem on Android: filesDir and noBackupFilesDir share /data), else copy to a temp
/// name next to the target and rename that, so the cache never sees a half file under a real name.
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    let tmp = to.with_extension("migrating");
    fs::copy(from, &tmp)?;
    fs::rename(&tmp, to)?;
    fs::remove_file(from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keystore::KeyEntry;
    use librespot_core::audio_key::AudioKey;
    use librespot_metadata::audio::AudioFileFormat;
    use std::time::Duration;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "fastify-test-{name}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fid(n: u8) -> FileId {
        FileId([n; 20])
    }

    fn cache(dir: &Path, limit: u64) -> Cache {
        Cache::new(None, None, Some(dir), Some(limit)).unwrap()
    }

    fn put(cache: &Cache, n: u8, size: usize) -> PathBuf {
        cache.save_file(fid(n), &mut &vec![n; size][..]).unwrap()
    }

    fn set_time(path: &Path, secs: u64) {
        let t = SystemTime::UNIX_EPOCH + Duration::from_secs(secs);
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_accessed(t).set_modified(t))
            .unwrap();
    }

    #[test]
    fn eviction_follows_last_play_across_restarts() {
        let tmp = TempDir::new("lru");
        let dir = tmp.0.join("audio");
        let c = cache(&dir, 10_000);
        // Cached in order 1, 2, 3 (a previous run, long ago).
        for (n, t) in [(1, 1_000), (2, 2_000), (3, 3_000)] {
            set_time(&put(&c, n, 100), t);
        }
        drop(c);
        // New process: 1 (the oldest cached) gets played.
        let c = cache(&dir, 10_000);
        assert!(open_played(&c, fid(1)).is_some());
        drop(c);
        // Next start with room for 2 files: 2 is now least recently played, not 1.
        let c = cache(&dir, 250);
        assert!(c.file_path(fid(1)).unwrap().exists());
        assert!(!c.file_path(fid(2)).unwrap().exists());
        assert!(c.file_path(fid(3)).unwrap().exists());
    }

    #[test]
    fn limit_change_prunes_least_recently_played() {
        let tmp = TempDir::new("limit");
        let dir = tmp.0.join("audio");
        for (n, t) in [(1, 1_000), (2, 2_000), (3, 3_000)] {
            set_time(&put(&cache(&dir, 10_000), n, 100), t);
        }
        let c = cache(&dir, 10_000);
        open_played(&c, fid(1)).unwrap();
        c.set_size_limit(150).unwrap();
        assert_eq!(scan(&dir), Usage { files: 1, bytes: 100 });
        assert!(c.file_path(fid(1)).unwrap().exists());
    }

    #[test]
    fn files_deleted_behind_the_cache_are_misses_and_dont_break_saves() {
        let tmp = TempDir::new("gone");
        let dir = tmp.0.join("audio");
        let c = cache(&dir, 250);
        put(&c, 1, 100);
        put(&c, 2, 100);
        // The dir is wiped behind the cache while the app runs.
        fs::remove_dir_all(&dir).unwrap();
        assert!(open_played(&c, fid(1)).is_none());
        // Evicting the vanished files must not fail the save.
        put(&c, 3, 100);
        assert!(open_played(&c, fid(3)).is_some());
        // Rescan forgets them: room for 2 files again, nothing evicted.
        c.set_size_limit(250).unwrap();
        put(&c, 4, 100);
        assert_eq!(scan(&dir).files, 2);
        assert_eq!(clear(&dir).unwrap().files, 2);
        assert_eq!(scan(&dir), Usage::default());
        assert!(dir.is_dir());
    }

    #[test]
    fn loss_is_only_unexplained_well_below_the_limit() {
        let gb = 1024 * 1024 * 1024;
        let u = |files, bytes| Usage { files, bytes };
        assert_eq!(unexplained_loss(u(10, gb), u(10, gb), 8 * gb), None);
        assert_eq!(unexplained_loss(u(10, gb), u(12, gb), 8 * gb), None);
        assert_eq!(unexplained_loss(u(900, 8 * gb), u(0, 0), 8 * gb), Some(900));
        assert_eq!(unexplained_loss(u(900, 8 * gb), u(400, 4 * gb), 8 * gb), Some(500));
        // LRU at the limit: fewer (bigger) files, still full.
        assert_eq!(unexplained_loss(u(900, 8 * gb), u(890, 8 * gb - gb / 100), 8 * gb), None);
    }

    #[test]
    fn migration_moves_keyed_tracks_and_drops_the_rest() {
        let tmp = TempDir::new("migrate");
        let downloads = tmp.0.join("downloads");
        fs::create_dir_all(&downloads).unwrap();
        let keys = KeyStore::open(tmp.0.join("keys")).unwrap();
        let dir = tmp.0.join("audio");
        let plain = Cache::new(None, None, Some(&dir), None).unwrap();
        let key = |n| KeyEntry::new(fid(n), AudioKey([n; 16]), AudioFileFormat::OGG_VORBIS_320);
        keys.put("trackA", &key(1)).unwrap();
        keys.put("trackB", &key(2)).unwrap();
        keys.put("trackC", &key(3)).unwrap();
        fs::write(downloads.join("trackA.ogg"), b"aaaa").unwrap();
        fs::write(downloads.join("trackB.ogg"), b"bbbb").unwrap();
        // Already cached (played before it was pinned).
        plain.save_file(fid(2), &mut &b"bbbb"[..]).unwrap();
        fs::write(downloads.join("trackC.part"), b"cc").unwrap();
        fs::write(downloads.join("noKey.ogg"), b"xx").unwrap();

        let m = migrate_downloads(&downloads, &keys, |f| plain.file_path(f)).unwrap();
        assert_eq!(m, Migration { moved: 1, duplicate: 1, dropped: 2 });
        assert!(!downloads.exists());
        assert_eq!(fs::read(plain.file_path(fid(1)).unwrap()).unwrap(), b"aaaa");
        assert_eq!(scan(&dir), Usage { files: 2, bytes: 8 });
        // The limiter of the real cache counts them.
        let c = cache(&dir, 4);
        assert_eq!(scan(&dir).files, 1);
        drop(c);

        // Second start: nothing left to do.
        let again = migrate_downloads(&downloads, &keys, |f| plain.file_path(f)).unwrap();
        assert_eq!(again, Migration::default());
    }

    #[test]
    fn record_roundtrip_and_missing() {
        let tmp = TempDir::new("record");
        let r = Record::new(tmp.0.join("audio-cache.json"));
        assert_eq!(r.load(), None);
        r.save(Usage { files: 3, bytes: 42 });
        assert_eq!(r.load(), Some(Usage { files: 3, bytes: 42 }));
    }
}

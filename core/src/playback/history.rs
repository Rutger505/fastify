//! Recently played tracks and contexts (newest first, one entry each, capped) and shuffle per
//! context, each in its own JSON file.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::model::{ContextInfo, ContextRef};
use super::store;
use crate::library::TrackInfo;

const MAX: usize = 50;

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

pub trait Entry: Clone + Serialize + DeserializeOwned {
    /// Playing the same thing again moves it to the top.
    fn key(&self) -> String;

    fn is_recordable(&self) -> bool {
        true
    }
}

impl Entry for TrackInfo {
    fn key(&self) -> String {
        self.id.clone()
    }
}

/// A context with when it was last played, as the TUI stores it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentContext {
    pub info: ContextInfo,
    /// Unix ms.
    pub played_at: i64,
}

impl Entry for RecentContext {
    fn key(&self) -> String {
        self.info.context.key()
    }

    fn is_recordable(&self) -> bool {
        !matches!(self.info.context, ContextRef::Search(_))
    }
}

/// A playlist/album/Liked Songs header, as the Android app stores it.
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollectionHeader {
    /// Kotlin's `CollectionKind` name ("PLAYLIST", "ALBUM", "LIKED", "ARTIST_LIKED").
    pub kind: String,
    pub id: String,
    pub title: String,
    pub subtitle: String,
    #[serde(default)]
    pub image_url: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub owner_name: Option<String>,
    #[serde(default)]
    pub creator: Option<String>,
}

#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentCollection {
    pub collection: CollectionHeader,
    /// Unix ms.
    pub played_at: i64,
}

impl Entry for RecentCollection {
    fn key(&self) -> String {
        format!("{}_{}", self.collection.kind.to_lowercase(), self.collection.id)
    }

    /// An artist's liked songs are a filter, not something to go back to.
    fn is_recordable(&self) -> bool {
        self.collection.kind != "ARTIST_LIKED"
    }
}

pub struct Recent<T> {
    file: PathBuf,
    items: Mutex<Vec<T>>,
}

impl<T: Entry> Recent<T> {
    pub fn load(file: PathBuf) -> Self {
        let items = store::read_json(&file).unwrap_or_default();
        Self { file, items: Mutex::new(items) }
    }

    pub fn items(&self) -> Vec<T> {
        lock(&self.items).clone()
    }

    /// Puts `entry` on top and returns the new list.
    pub fn record(&self, entry: T) -> Vec<T> {
        let key = entry.key();
        let mut items = lock(&self.items);
        if !entry.is_recordable() {
            log::debug!("history: {key} isn't kept");
            return items.clone();
        }
        items.retain(|e| e.key() != key);
        items.insert(0, entry);
        items.truncate(MAX);
        self.save(&items, &key);
        items.clone()
    }

    /// Replaces entries with the same key in place (a better header, not a new play) and returns
    /// the new list.
    pub fn update(&self, entries: Vec<T>) -> Vec<T> {
        let mut by_key: HashMap<String, T> = entries.into_iter().map(|e| (e.key(), e)).collect();
        let mut items = lock(&self.items);
        let mut updated = Vec::new();
        for e in items.iter_mut() {
            let key = e.key();
            if let Some(new) = by_key.remove(&key) {
                *e = new;
                updated.push(key);
            }
        }
        if !updated.is_empty() {
            self.save(&items, &updated.join(", "));
        }
        items.clone()
    }

    pub fn clear(&self) {
        let mut items = lock(&self.items);
        items.clear();
        match std::fs::remove_file(&self.file) {
            Ok(()) => log::info!("history: {} cleared", self.file.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => log::warn!("history: removing {} failed: {e}", self.file.display()),
        }
    }

    /// Under the lock: one writer at a time, in record order.
    fn save(&self, items: &[T], what: &str) {
        match store::write_json(&self.file, items) {
            Ok(()) => log::debug!("history: saved {what}"),
            Err(e) => log::warn!("history: saving {what} failed: {e}"),
        }
    }
}

pub type PlayHistory = Recent<TrackInfo>;
pub type ContextHistory = Recent<RecentContext>;

impl Recent<RecentContext> {
    /// Started playback of `info` now.
    pub fn record_now(&self, info: &ContextInfo) {
        self.record(RecentContext { info: info.clone(), played_at: now_ms() });
    }
}

/// `history.json`: tracks that started playing.
#[derive(uniffi::Object)]
pub struct TrackHistoryStore(Recent<TrackInfo>);

#[uniffi::export]
impl TrackHistoryStore {
    #[uniffi::constructor]
    pub fn new(file: String) -> Arc<Self> {
        Arc::new(Self(Recent::load(file.into())))
    }

    pub fn items(&self) -> Vec<TrackInfo> {
        self.0.items()
    }

    pub fn record(&self, track: TrackInfo) -> Vec<TrackInfo> {
        self.0.record(track)
    }

    pub fn clear(&self) {
        self.0.clear();
    }
}

/// `played_contexts.json`: contexts started here, so "recently played" shows them right away
/// (Spotify's recently-played service catches up later, if at all).
#[derive(uniffi::Object)]
pub struct CollectionHistoryStore(Recent<RecentCollection>);

#[uniffi::export]
impl CollectionHistoryStore {
    #[uniffi::constructor]
    pub fn new(file: String) -> Arc<Self> {
        Arc::new(Self(Recent::load(file.into())))
    }

    pub fn items(&self) -> Vec<RecentCollection> {
        self.0.items()
    }

    pub fn record(&self, entry: RecentCollection) -> Vec<RecentCollection> {
        self.0.record(entry)
    }

    /// See [`Recent::update`].
    pub fn update(&self, entries: Vec<RecentCollection>) -> Vec<RecentCollection> {
        self.0.update(entries)
    }

    pub fn clear(&self) {
        self.0.clear();
    }
}

#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct PlayedKey {
    pub key: String,
    /// Unix ms.
    pub played_at: i64,
    /// Playlist owner's username, when known.
    pub owner: Option<String>,
}

/// Key prefix of playlists Spotify generates.
const GENERATED_KEY: &str = "playlist_37i9dQ";

/// The rootlist as [`merge_recently_played`] needs it.
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct LibraryPlaylists {
    pub username: String,
    /// Keys of every playlist in the rootlist.
    pub keys: Vec<String>,
}

/// One entry of the merged list: `index` into the remote or the local one.
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct MergedPlay {
    pub remote: bool,
    pub index: u32,
    pub played_at: i64,
}

/// Spotify's recently played merged with our own, by context, latest play wins; newest first.
/// The remote header is kept (refetched each refresh, so fresher) with the latest time.
/// Spotify keeps deleted playlists playable and in recently played: an own playlist missing from
/// `library` was deleted and is left out, someone else's never had to be in it, nor the ones Spotify generates (some carry the user as
/// owner, like the Liked Songs copy). None = library unknown.
#[uniffi::export]
pub fn merge_recently_played(remote: Vec<PlayedKey>, local: Vec<PlayedKey>, library: Option<LibraryPlaylists>) -> Vec<MergedPlay> {
    let deleted: HashSet<&str> = library.as_ref().map_or_else(HashSet::new, |l| {
        let kept: HashSet<&str> = l.keys.iter().map(String::as_str).collect();
        let own = remote.iter().chain(&local).filter(|p| p.owner.as_ref() == Some(&l.username) && !p.key.starts_with(GENERATED_KEY));
        own.map(|p| p.key.as_str()).filter(|k| !kept.contains(k)).collect()
    });
    if !deleted.is_empty() {
        log::debug!("recently played: left out deleted playlists {deleted:?}");
    }
    let mut slot: HashMap<&str, usize> = HashMap::new();
    let mut out: Vec<MergedPlay> = Vec::new();
    let sides = [(true, &remote), (false, &local)];
    for (remote, i, p) in sides.iter().flat_map(|(r, list)| list.iter().enumerate().map(move |(i, p)| (*r, i, p))) {
        if deleted.contains(p.key.as_str()) {
            continue;
        }
        match slot.get(p.key.as_str()) {
            Some(&s) => out[s].played_at = out[s].played_at.max(p.played_at),
            None => {
                slot.insert(&p.key, out.len());
                out.push(MergedPlay { remote, index: i as u32, played_at: p.played_at });
            }
        }
    }
    out.sort_by_key(|m| std::cmp::Reverse(m.played_at));
    out
}

/// [`merge_recently_played`] on whole entries.
pub fn merge_played(remote: Vec<RecentContext>, local: Vec<RecentContext>, library: Option<LibraryPlaylists>) -> Vec<RecentContext> {
    let keys = |l: &[RecentContext]| l.iter().map(|p| PlayedKey { key: p.key(), played_at: p.played_at, owner: p.info.owner.clone() }).collect();
    merge_recently_played(keys(&remote), keys(&local), library)
        .into_iter()
        .map(|m| {
            let side = if m.remote { &remote } else { &local };
            RecentContext { info: side[m.index as usize].info.clone(), played_at: m.played_at }
        })
        .collect()
}

/// Contexts with shuffle on: each starts in the mode it was last left in, off for new ones. Keys
/// are the client's (Android: context uris, TUI: [`ContextRef::key`]).
#[derive(uniffi::Object)]
pub struct ShuffleStore {
    file: PathBuf,
    on: Mutex<HashSet<String>>,
}

#[uniffi::export]
impl ShuffleStore {
    #[uniffi::constructor]
    pub fn new(file: String) -> Arc<Self> {
        Arc::new(Self::load(file.into()))
    }

    pub fn all(&self) -> Vec<String> {
        lock(&self.on).iter().cloned().collect()
    }

    pub fn set(&self, context_key: &str, on: bool) {
        let mut set = lock(&self.on);
        let changed = if on { set.insert(context_key.to_owned()) } else { set.remove(context_key) };
        if changed {
            self.save(&set);
        }
    }

    /// Adds contexts remembered elsewhere (Android kept them in SharedPreferences). False when
    /// they couldn't be saved.
    pub fn import(&self, context_keys: Vec<String>) -> bool {
        let mut set = lock(&self.on);
        log::info!("shuffle: importing {} contexts", context_keys.len());
        set.extend(context_keys);
        self.save(&set)
    }
}

impl ShuffleStore {
    pub fn load(file: PathBuf) -> Self {
        let on = store::read_json(&file).unwrap_or_default();
        Self { file, on: Mutex::new(on) }
    }

    pub fn get(&self, context_key: &str) -> bool {
        lock(&self.on).contains(context_key)
    }

    fn save(&self, set: &HashSet<String>) -> bool {
        match store::write_json(&self.file, set) {
            Ok(()) => true,
            Err(e) => {
                log::warn!("shuffle: saving {} failed: {e}", self.file.display());
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(id: &str) -> TrackInfo {
        TrackInfo {
            id: id.into(),
            title: id.into(),
            artists: String::new(),
            album: String::new(),
            album_id: None,
            image_url: None,
            duration_ms: 1000,
            artist_refs: vec![],
        }
    }

    fn played(context: ContextRef, title: &str, played_at: i64) -> RecentContext {
        RecentContext { info: ContextInfo { context, title: title.into(), subtitle: String::new(), image_url: None, owner: None }, played_at }
    }

    fn ids(h: &PlayHistory) -> Vec<String> {
        h.items().into_iter().map(|t| t.id).collect()
    }

    #[test]
    fn history_dedups_newest_first_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let h = PlayHistory::load(dir.path().join("history.json"));
        for id in ["a", "b", "a"] {
            h.record(track(id));
        }
        assert_eq!(ids(&h), ["a", "b"]);
        let again = PlayHistory::load(dir.path().join("history.json"));
        assert_eq!(ids(&again), ["a", "b"]);
        again.clear();
        assert!(ids(&again).is_empty());
        assert!(ids(&PlayHistory::load(dir.path().join("history.json"))).is_empty());
    }

    #[test]
    fn history_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let h = PlayHistory::load(dir.path().join("history.json"));
        for i in 0..60 {
            h.record(track(&i.to_string()));
        }
        assert_eq!(h.items().len(), MAX);
        assert_eq!(h.items()[0].id, "59");
    }

    #[test]
    fn reads_track_files_written_by_both_clients_before() {
        let kotlin = r#"[{"id":"a","title":"T","artists":"A","album":"B","imageUrl":null,"durationMs":5},
            {"id":"b","title":"T","artists":"A","album":"B","imageUrl":"u","durationMs":6,"artistRefs":[{"id":"x","name":"X"}],"albumId":"al"}]"#;
        let tui = r#"[{"id":"b","title":"T","artists":"A","album":"B","album_id":"al","image_url":"u","duration_ms":6,"artist_refs":[{"id":"x","name":"X"}]}]"#;
        let k: Vec<TrackInfo> = serde_json::from_str(kotlin).unwrap();
        let f: Vec<TrackInfo> = serde_json::from_str(tui).unwrap();
        assert_eq!((k[0].duration_ms, k[0].artist_refs.len()), (5, 0));
        assert_eq!(k[1], f[0]);
        assert_eq!(f[0].album_id.as_deref(), Some("al"));
    }

    #[test]
    fn android_contexts_keep_their_format_and_header_updates_keep_the_order() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("played_contexts.json");
        std::fs::write(
            &file,
            r#"[{"collection":{"kind":"PLAYLIST","id":"p","title":"P","subtitle":"By u","imageUrl":null,"owner":"u"},"playedAt":9},
                {"collection":{"kind":"LIKED","id":"liked","title":"Liked Songs","subtitle":"","imageUrl":null},"playedAt":8}]"#,
        )
        .unwrap();
        let h = Recent::<RecentCollection>::load(file.clone());
        assert_eq!(h.items().iter().map(Entry::key).collect::<Vec<_>>(), ["playlist_p", "liked_liked"]);
        let mut named = h.items()[0].clone();
        named.collection.owner_name = Some("User".into());
        h.update(vec![named]);
        let back = Recent::<RecentCollection>::load(file).items();
        assert_eq!(back[0].collection.owner_name.as_deref(), Some("User"));
        assert_eq!(back.len(), 2);
        let mut artist = back[0].clone();
        artist.collection.kind = "ARTIST_LIKED".into();
        assert_eq!(h.record(artist).len(), 2);
    }

    #[test]
    fn contexts_skip_search_and_dedup() {
        let dir = tempfile::tempdir().unwrap();
        let c = ContextHistory::load(dir.path().join("played_contexts.json"));
        c.record_now(&played(ContextRef::Search("x".into()), "x", 0).info);
        assert!(c.items().is_empty());
        c.record(played(ContextRef::Album("1".into()), "A", 5));
        c.record(played(ContextRef::Liked, "Liked", 6));
        c.record(played(ContextRef::Album("1".into()), "A", 7));
        assert_eq!(c.items().iter().map(Entry::key).collect::<Vec<_>>(), ["album_1", "liked_liked"]);
    }

    #[test]
    fn merge_keeps_remote_header_with_latest_time() {
        let remote = vec![played(ContextRef::Playlist("p".into()), "remote", 10), played(ContextRef::Album("a".into()), "al", 5)];
        let local = vec![played(ContextRef::Playlist("p".into()), "local", 20), played(ContextRef::Liked, "liked", 7)];
        let m = merge_played(remote, local, None);
        assert_eq!(m.iter().map(|p| (p.info.title.as_str(), p.played_at)).collect::<Vec<_>>(), [("remote", 20), ("liked", 7), ("al", 5)]);
    }

    #[test]
    fn merge_leaves_out_deleted_own_playlists_only() {
        let by = |id: &str, owner: Option<&str>, at| {
            let mut p = played(ContextRef::Playlist(id.into()), id, at);
            p.info.owner = owner.map(Into::into);
            p
        };
        let remote = vec![by("deleted", Some("me"), 9), by("kept", Some("me"), 8), by("theirs", Some("you"), 7), by("37i9dQZF1F5p3rmiWPIYgZ", Some("me"), 3)];
        // Stored before owners were kept: the remote entry knows it.
        let local = vec![by("deleted", None, 10), by("unknown", None, 6), by("deleted-here", Some("me"), 5), played(ContextRef::Liked, "liked", 4)];
        let titles = |library| merge_played(remote.clone(), local.clone(), library).into_iter().map(|p| p.info.title).collect::<Vec<_>>();
        let library = LibraryPlaylists { username: "me".into(), keys: vec!["playlist_kept".into()] };
        assert_eq!(titles(Some(library)), ["kept", "theirs", "unknown", "liked", "37i9dQZF1F5p3rmiWPIYgZ"]);
        assert_eq!(titles(None).len(), 7);
    }

    #[test]
    fn shuffle_store_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("shuffle.json");
        let s = ShuffleStore::load(file.clone());
        s.set("playlist_x", true);
        assert!(ShuffleStore::load(file.clone()).get("playlist_x"));
        s.set("playlist_x", false);
        assert!(!ShuffleStore::load(file.clone()).get("playlist_x"));
        assert!(s.import(vec!["a".into(), "b".into()]));
        assert_eq!(ShuffleStore::load(file).all().len(), 2);
    }
}

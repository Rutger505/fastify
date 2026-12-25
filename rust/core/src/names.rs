//! Display names (profile nickname) by username, for playlist owners. Kept on disk
//! (`<files_dir>/display-names.json`): names rarely change, and fetching every owner again at
//! each start (rootlist and playlist headers, two batches at once) ran into Spotify's 429.
//! Fetches run at most [PARALLEL] at a time; a 429 pauses fetching for [COOLDOWN].

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use librespot_core::Session;
use librespot_core::error::ErrorKind;
use serde::{Deserialize, Serialize};

use crate::playback::store;

const VERSION: u32 = 1;
/// Older entries are fetched again; until then, and when that fails, the old name is used.
const FRESH_MS: u64 = 7 * 24 * 3_600_000;
const PARALLEL: usize = 4;
const STALE_PER_CALL: usize = 4;
const COOLDOWN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    /// Empty: the profile has no name (the username is shown), so it isn't asked again until stale.
    name: String,
    fetched_ms: u64,
}

#[derive(Serialize, Deserialize)]
struct Saved {
    version: u32,
    names: HashMap<String, Entry>,
}

pub struct DisplayNames {
    path: PathBuf,
    names: Mutex<HashMap<String, Entry>>,
    gate: Arc<tokio::sync::Semaphore>,
    cooldown_until: Mutex<Option<Instant>>,
}

enum Outcome {
    Name(String),
    NoName,
    RateLimited,
    /// Skipped: rate limited meanwhile, or another call fetched it while this one waited.
    Skipped,
    Failed(String),
}

impl DisplayNames {
    pub fn new(files_dir: &std::path::Path) -> Arc<Self> {
        let path = files_dir.join("display-names.json");
        let names = match store::read_json::<Saved>(&path) {
            Some(s) if s.version == VERSION => s.names,
            Some(s) => {
                log::debug!("display names: cache v{} != v{VERSION}, starting empty", s.version);
                HashMap::new()
            }
            None => HashMap::new(),
        };
        log::debug!("display names: {} cached", names.len());
        Arc::new(Self {
            path,
            names: Mutex::new(names),
            gate: Arc::new(tokio::sync::Semaphore::new(PARALLEL)),
            cooldown_until: Mutex::new(None),
        })
    }

    fn cooling_down(&self) -> bool {
        self.cooldown_until.lock().unwrap().is_some_and(|t| Instant::now() < t)
    }

    /// Names for `usernames` (missing ones: no name known, callers show the username). Cached
    /// names come right away; missing and stale ones are fetched, within the limits.
    pub async fn resolve<'a>(
        self: &Arc<Self>,
        session: &Session,
        usernames: impl Iterator<Item = &'a str>,
    ) -> HashMap<String, String> {
        let wanted: HashSet<&str> = usernames.filter(|u| !u.is_empty()).collect();
        let (mut out, missing) = plan(&self.names.lock().unwrap(), wanted, now_ms());
        if missing.is_empty() {
            return out;
        }
        if self.cooling_down() {
            log::debug!("display names: rate limited, {} left for a later call", missing.len());
            return out;
        }
        let mut set = tokio::task::JoinSet::new();
        for user in missing {
            let (this, session) = (self.clone(), session.clone());
            set.spawn(async move {
                let outcome = this.fetch(&session, &user).await;
                (user, outcome)
            });
        }
        let (mut fetched, mut skipped, mut limited) = (0, 0, 0);
        let mut failed = Vec::new();
        let mut changed = false;
        while let Some(joined) = set.join_next().await {
            let (user, outcome) = match joined {
                Ok(v) => v,
                Err(e) => {
                    failed.push(format!("task: {e}"));
                    continue;
                }
            };
            let name = match outcome {
                Outcome::Name(name) => {
                    log::debug!("display name {user} -> {name}");
                    fetched += 1;
                    name
                }
                Outcome::NoName => {
                    log::debug!("display name of {user}: profile has no name");
                    fetched += 1;
                    String::new()
                }
                Outcome::RateLimited => {
                    limited += 1;
                    continue;
                }
                Outcome::Skipped => {
                    skipped += 1;
                    if let Some(e) = self.names.lock().unwrap().get(&user)
                        && !e.name.is_empty()
                    {
                        out.insert(user, e.name.clone());
                    }
                    continue;
                }
                Outcome::Failed(e) => {
                    failed.push(format!("{user}: {e}"));
                    continue;
                }
            };
            if !name.is_empty() {
                out.insert(user.clone(), name.clone());
            }
            self.names.lock().unwrap().insert(user, Entry { name, fetched_ms: now_ms() });
            changed = true;
        }
        if changed {
            let saved = Saved { version: VERSION, names: self.names.lock().unwrap().clone() };
            if let Err(e) = store::write_json(&self.path, &saved) {
                log::warn!("display names: saving the cache failed: {e}");
            }
        }
        if fetched > 0 {
            log::info!("display names: fetched {fetched}");
        }
        if skipped > 0 {
            log::debug!("display names: {skipped} skipped (rate limited or fetched meanwhile)");
        }
        if limited > 0 {
            log::warn!(
                "display names: rate limited (429) on {limited}, pausing {} s; usernames shown meanwhile",
                COOLDOWN.as_secs()
            );
        }
        if let Some(first) = failed.first() {
            log::warn!("display names: {} failed, first {first}", failed.len());
        }
        out
    }

    async fn fetch(&self, session: &Session, user: &str) -> Outcome {
        let Ok(_permit) = self.gate.acquire().await else {
            return Outcome::Failed("fetch gate closed".into());
        };
        // While this one waited: a 429, or another call fetched the same user.
        if self.cooling_down() {
            return Outcome::Skipped;
        }
        if self.names.lock().unwrap().get(user).is_some_and(|e| fresh(e, now_ms())) {
            return Outcome::Skipped;
        }
        match session.spclient().get_user_profile(user, Some(0), Some(0)).await {
            Ok(body) => match profile_display_name(&body) {
                Some(name) => Outcome::Name(name),
                None => Outcome::NoName,
            },
            Err(e) if e.kind == ErrorKind::ResourceExhausted => {
                *self.cooldown_until.lock().unwrap() = Some(Instant::now() + COOLDOWN);
                Outcome::RateLimited
            }
            Err(e) => Outcome::Failed(e.to_string()),
        }
    }
}

fn fresh(e: &Entry, now: u64) -> bool {
    now.saturating_sub(e.fetched_ms) < FRESH_MS
}

/// Known names (stale ones too: better than the username until the refresh) and who to fetch:
/// every missing one, but at most [STALE_PER_CALL] stale ones (oldest first), so names fetched
/// together don't all expire and get refetched in one burst.
fn plan(cache: &HashMap<String, Entry>, wanted: HashSet<&str>, now: u64) -> (HashMap<String, String>, Vec<String>) {
    let mut out = HashMap::new();
    let mut missing = Vec::new();
    let mut stale = Vec::new();
    for user in wanted {
        match cache.get(user) {
            Some(e) => {
                if !e.name.is_empty() {
                    out.insert(user.to_owned(), e.name.clone());
                }
                if !fresh(e, now) {
                    stale.push((e.fetched_ms, user.to_owned()));
                }
            }
            None => missing.push(user.to_owned()),
        }
    }
    missing.sort();
    stale.sort();
    missing.extend(stale.into_iter().take(STALE_PER_CALL).map(|(_, u)| u));
    (out, missing)
}

/// `name` from a user-profile-view response; None when missing or empty.
fn profile_display_name(json: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    let name = v.get("name")?.as_str()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_795_467_849_000;

    fn entry(name: &str, age_ms: u64) -> Entry {
        Entry { name: name.into(), fetched_ms: NOW - age_ms }
    }

    #[test]
    fn plans_fetches_for_missing_and_stale_only() {
        let cache: HashMap<String, Entry> = [
            ("fresh".to_string(), entry("Fresh", 1000)),
            ("stale".to_string(), entry("Stale", FRESH_MS + 1)),
            ("nameless".to_string(), entry("", 1000)),
        ]
        .into();
        let wanted: HashSet<&str> = ["fresh", "stale", "nameless", "new"].into();
        let (out, fetch) = plan(&cache, wanted, NOW);
        assert_eq!(out.get("fresh").map(String::as_str), Some("Fresh"));
        assert_eq!(out.get("stale").map(String::as_str), Some("Stale"));
        assert!(!out.contains_key("nameless"));
        assert_eq!(fetch, vec!["new".to_string(), "stale".to_string()]);
    }

    #[test]
    fn refreshes_few_stale_names_per_call() {
        let cache: HashMap<String, Entry> =
            (0..10).map(|i| (format!("u{i}"), entry("x", FRESH_MS + 1000 * (10 - i)))).collect();
        let wanted: HashSet<String> = (0..10).map(|i| format!("u{i}")).chain(["new".to_string()]).collect();
        let (out, fetch) = plan(&cache, wanted.iter().map(String::as_str).collect(), NOW);
        assert_eq!(out.len(), 10);
        assert_eq!(fetch, ["new", "u0", "u1", "u2", "u3"]);
    }

    #[test]
    fn reads_profile_name() {
        let json = br#"{"uri":"spotify:user:rutger.pronk14","name":"Rutger007","followers_count":8}"#;
        assert_eq!(profile_display_name(json).as_deref(), Some("Rutger007"));
        assert_eq!(profile_display_name(br#"{"uri":"spotify:user:x","name":" "}"#), None);
        assert_eq!(profile_display_name(br#"{"uri":"spotify:user:x"}"#), None);
        assert_eq!(profile_display_name(b"not json"), None);
    }

    #[test]
    fn cache_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let names = DisplayNames::new(dir.path());
        names.names.lock().unwrap().insert("u".into(), entry("U", 0));
        let saved = Saved { version: VERSION, names: names.names.lock().unwrap().clone() };
        store::write_json(&names.path, &saved).unwrap();
        let again = DisplayNames::new(dir.path());
        assert_eq!(again.names.lock().unwrap().get("u"), Some(&entry("U", 0)));
    }
}

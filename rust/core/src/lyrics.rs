//! Lyrics, with per-word timing when any provider has it. First word-synced result wins:
//!
//! 1. Spotify color-lyrics `SYLLABLE_SYNCED` (rare; parsed defensively).
//! 2. LRCLIB search (`hasWordSync`, `lyricsfile` is YAML). `/api/get` mostly returns a record
//!    without word sync, so always search and match title/artist/duration ourselves.
//! 3. Musixmatch richsync (unofficial desktop API, anonymous token cached on disk), by ISRC
//!    then Spotify id. Fragile: captcha/401 is a provider failure with a cooldown, never a loop.
//! 4. Spotify `LINE_SYNCED`, 5. Spotify unsynced.
//!
//! Cache-first: one JSON file per track under `<files_dir>/lyrics/` (see [`Store`]), "none"
//! included. Entries from an older `CACHE_VERSION` (e.g. line-only) are refetched; provisional
//! (a provider failed) and non-word results are refreshed after a while, word sync is kept.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use http_body_util::Full;
use librespot_core::Session;
use librespot_protocol::extension_kind::ExtensionKind;
use librespot_protocol::metadata;
use protobuf::Message;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

use crate::CoreError;
use crate::library::{extended, parse_id};

#[derive(uniffi::Record, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LyricWord {
    /// Concatenating a line's words gives its text: separating spaces stay at the end of a word.
    pub text: String,
    pub start_ms: u64,
    /// Exclusive. Derived from the next word's start when the provider has none.
    pub end_ms: u64,
}

#[derive(uniffi::Record, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LyricLine {
    pub start_ms: u64,
    /// The line's text.
    pub words: String,
    /// None when the provider doesn't send one (Spotify line sync).
    pub end_ms: Option<u64>,
    /// Per-word (Spotify: per-syllable) timing. Empty unless `Lyrics::sync` is `Word`; even then
    /// a line can be empty (e.g. a provider's instrumental marker).
    pub word_timings: Vec<LyricWord>,
}

#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LyricsSync {
    Unsynced,
    Line,
    Word,
}

#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LyricsSource {
    Spotify,
    Lrclib,
    Musixmatch,
}

#[derive(uniffi::Record, Clone, Debug, Serialize, Deserialize)]
pub struct Lyrics {
    /// True when line `start_ms` is meaningful (`sync` is Line or Word).
    pub synced: bool,
    pub lines: Vec<LyricLine>,
    /// Display name of who provided the lyrics ("Lyrics provided by …").
    pub provider: String,
    pub sync: LyricsSync,
    /// Which provider in the chain answered.
    pub source: LyricsSource,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LyricsLookup {
    /// None: no provider has lyrics for the track.
    pub lyrics: Option<Lyrics>,
    /// A word-sync provider failed (network, captcha, …) instead of answering, so a later
    /// lookup may find better lyrics. Cached, but refreshed sooner.
    pub provisional: bool,
}

/// Long-lived provider state (Musixmatch token), owned by `FastifyCore`.
pub struct Providers {
    mxm: Musixmatch,
}

impl Providers {
    /// `files_dir`: persistent app storage (the Musixmatch token lives there).
    pub fn new(files_dir: &std::path::Path) -> Self {
        Self {
            mxm: Musixmatch {
                path: files_dir.join("musixmatch.json"),
                state: Mutex::new(None),
            },
        }
    }
}

/// Outcome of one word-sync provider.
enum Outcome {
    Found(Vec<LyricLine>),
    /// Answered, but nothing usable (no match, no word sync).
    Missing(String),
    /// Couldn't answer (network, HTTP error, captcha, parse error).
    Failed(String),
}

pub async fn lyrics(session: &Session, providers: &Providers, track_id: &str) -> Result<LyricsLookup, CoreError> {
    let id = parse_id(track_id)?.to_base62().map_err(CoreError::from)?;
    let (spotify, meta) = tokio::join!(spotify_lyrics(session, &id), track_meta(session, &id));
    let mut provisional = false;
    let mut trail: Vec<String> = Vec::new();

    // 1. Spotify syllable sync.
    match &spotify {
        Ok(Some(s)) => {
            trail.push(format!("spotify {}", s.sync_type));
            if let Some(lines) = &s.word_lines {
                return Ok(done(&id, &trail, provisional, Lyrics {
                    synced: true,
                    lines: lines.clone(),
                    provider: s.provider.clone(),
                    sync: LyricsSync::Word,
                    source: LyricsSource::Spotify,
                }));
            }
            if s.sync_type == "SYLLABLE_SYNCED" {
                log::debug!("lyrics {id}: spotify SYLLABLE_SYNCED but syllables unusable, trying others");
            }
        }
        Ok(None) => trail.push("spotify none".into()),
        Err(e) => {
            log::warn!("lyrics {id}: spotify color-lyrics failed: {e}");
            trail.push("spotify failed".into());
        }
    }

    let meta = match meta {
        Ok(m) => Some(m),
        Err(e) => {
            log::warn!("lyrics {id}: track metadata failed, skipping lrclib: {e}");
            provisional = true;
            None
        }
    };

    // 2. LRCLIB.
    if let Some(m) = &meta {
        match lrclib(&id, m).await {
            Outcome::Found(lines) => {
                trail.push("lrclib word".into());
                return Ok(done(&id, &trail, provisional, Lyrics {
                    synced: true,
                    lines,
                    provider: "LRCLIB".into(),
                    sync: LyricsSync::Word,
                    source: LyricsSource::Lrclib,
                }));
            }
            Outcome::Missing(why) => {
                log::debug!("lyrics {id}: lrclib: {why}");
                trail.push("lrclib none".into());
            }
            Outcome::Failed(why) => {
                log::warn!("lyrics {id}: lrclib failed: {why}");
                trail.push("lrclib failed".into());
                provisional = true;
            }
        }
    }

    // 3. Musixmatch richsync.
    match providers.mxm.richsync(&id, meta.as_ref()).await {
        Outcome::Found(lines) => {
            trail.push("musixmatch word".into());
            return Ok(done(&id, &trail, provisional, Lyrics {
                synced: true,
                lines,
                provider: "Musixmatch".into(),
                sync: LyricsSync::Word,
                source: LyricsSource::Musixmatch,
            }));
        }
        Outcome::Missing(why) => {
            log::debug!("lyrics {id}: musixmatch: {why}");
            trail.push("musixmatch none".into());
        }
        Outcome::Failed(why) => {
            log::warn!("lyrics {id}: musixmatch failed: {why}");
            trail.push("musixmatch failed".into());
            provisional = true;
        }
    }

    // 4./5. Spotify line sync or plain text.
    match spotify {
        Ok(Some(s)) => {
            let sync = if s.sync_type == "LINE_SYNCED" || s.sync_type == "SYLLABLE_SYNCED" {
                LyricsSync::Line
            } else {
                LyricsSync::Unsynced
            };
            Ok(done(&id, &trail, provisional, Lyrics {
                synced: sync != LyricsSync::Unsynced,
                lines: s.lines,
                provider: s.provider,
                sync,
                source: LyricsSource::Spotify,
            }))
        }
        Ok(None) => {
            log::info!("lyrics {id}: none ({}){}", trail.join(", "), if provisional { ", provisional" } else { "" });
            Ok(LyricsLookup { lyrics: None, provisional })
        }
        // Nothing better found and Spotify itself failed: surface its error.
        Err(e) => Err(e),
    }
}

fn done(id: &str, trail: &[String], provisional: bool, l: Lyrics) -> LyricsLookup {
    log::info!(
        "lyrics {id}: {:?} {:?}, {} lines ({}){}",
        l.source,
        l.sync,
        l.lines.len(),
        trail.join(", "),
        if provisional { ", provisional" } else { "" }
    );
    LyricsLookup { lyrics: Some(l), provisional }
}

// ---- cache ----

/// Bump when the cached shape or provider chain changes: older entries get refetched
/// (v1 = the app's own line-only cache, never in this store).
const CACHE_VERSION: u32 = 2;
const REFRESH_PROVISIONAL_MS: u64 = 24 * 60 * 60 * 1000;
/// "None", line sync and unsynced: LRCLIB/Musixmatch may gain word sync later.
const REFRESH_NOT_WORD_MS: u64 = 30 * 24 * 60 * 60 * 1000;

#[derive(Serialize, Deserialize)]
struct Entry {
    version: u32,
    fetched_ms: u64,
    lookup: LyricsLookup,
}

/// One `<id>.json` per track under `<files_dir>/lyrics/`.
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(files_dir: &std::path::Path) -> Self {
        Self { dir: files_dir.join("lyrics") }
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn read(&self, id: &str) -> Option<Entry> {
        let bytes = match std::fs::read(self.path(id)) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => {
                log::warn!("lyrics {id}: reading cache entry failed: {e}");
                return None;
            }
        };
        // Parse the version alone first: an old entry may not match today's shape.
        #[derive(Deserialize)]
        struct Version {
            #[serde(default)]
            version: u32,
        }
        match serde_json::from_slice::<Version>(&bytes) {
            Ok(v) if v.version != CACHE_VERSION => {
                log::debug!("lyrics {id}: cache entry v{} != v{CACHE_VERSION}, refetching", v.version);
                return None;
            }
            Ok(_) => {}
            Err(e) => {
                log::warn!("lyrics {id}: corrupt cache entry, refetching: {e}");
                return None;
            }
        }
        serde_json::from_slice(&bytes)
            .map_err(|e| log::warn!("lyrics {id}: corrupt cache entry, refetching: {e}"))
            .ok()
    }

    fn write(&self, id: &str, lookup: &LyricsLookup) {
        let entry = Entry { version: CACHE_VERSION, fetched_ms: now_ms(), lookup: lookup.clone() };
        let path = self.path(id);
        let tmp = path.with_extension("json.tmp");
        let res = std::fs::create_dir_all(&self.dir)
            .and_then(|_| std::fs::write(&tmp, serde_json::to_vec(&entry).unwrap_or_default()))
            .and_then(|_| std::fs::rename(&tmp, &path));
        if let Err(e) = res {
            log::warn!("lyrics {id}: writing cache entry failed: {e}");
        }
    }
}

/// None: keep forever.
fn refresh_after(l: &LyricsLookup) -> Option<u64> {
    // Word sync is the best any provider has, even when another one failed on the way.
    if l.lyrics.as_ref().is_some_and(|l| l.sync == LyricsSync::Word) {
        None
    } else if l.provisional {
        Some(REFRESH_PROVISIONAL_MS)
    } else {
        Some(REFRESH_NOT_WORD_MS)
    }
}

/// Cache-first lookup. `session` is only awaited on a miss or refresh; when a refresh fails,
/// the stale entry is served.
pub async fn cached<F, Fut>(store: &Store, providers: &Providers, track_id: &str, session: F) -> Result<Option<Lyrics>, CoreError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Session, CoreError>>,
{
    let id = parse_id(track_id)?.to_base62().map_err(CoreError::from)?;
    let stale = match store.read(&id) {
        Some(e) => {
            let age = now_ms().saturating_sub(e.fetched_ms);
            match refresh_after(&e.lookup) {
                Some(limit) if age >= limit => {
                    log::debug!("lyrics {id}: cache entry {} h old, refreshing", age / 3_600_000);
                    Some(e.lookup)
                }
                _ => {
                    log::debug!("lyrics {id}: cache hit");
                    return Ok(e.lookup.lyrics);
                }
            }
        }
        None => None,
    };
    let fetched = match session().await {
        Ok(s) => lyrics(&s, providers, &id).await,
        Err(e) => Err(e),
    };
    match fetched {
        Ok(l) => {
            store.write(&id, &l);
            Ok(l.lyrics)
        }
        Err(e) => match stale {
            Some(l) => {
                log::warn!("lyrics {id}: refresh failed, serving cached entry: {e}");
                Ok(l.lyrics)
            }
            None => Err(e),
        },
    }
}

// ---- track metadata ----

#[derive(Debug, Clone)]
pub(crate) struct TrackMeta {
    pub title: String,
    pub artists: Vec<String>,
    pub duration_ms: u64,
    pub isrc: Option<String>,
}

async fn track_meta(session: &Session, id: &str) -> Result<TrackMeta, CoreError> {
    let uri = format!("spotify:track:{id}");
    let data = extended(session, std::slice::from_ref(&uri), ExtensionKind::TRACK_V4).await?;
    let bytes = data.get(&uri).ok_or_else(|| CoreError::NotFound { msg: format!("no metadata for {uri}") })?;
    let t = metadata::Track::parse_from_bytes(bytes).map_err(CoreError::other)?;
    Ok(TrackMeta {
        title: t.name().to_owned(),
        artists: t.artist.iter().map(|a| a.name().to_owned()).collect(),
        duration_ms: t.duration().max(0) as u64,
        isrc: t
            .external_id
            .iter()
            .find(|e| e.type_().eq_ignore_ascii_case("isrc") && !e.id().is_empty())
            .map(|e| e.id().to_owned()),
    })
}

// ---- shared helpers ----

fn user_agent() -> String {
    format!("Fastify/{} (https://github.com/Rutger505/fastify)", env!("CARGO_PKG_VERSION"))
}

/// GET with our User-Agent and a timeout. Never log `url` itself (Musixmatch token).
async fn http_get(url: &str) -> Result<(StatusCode, Bytes), String> {
    let req = Request::get(url)
        .header(header::USER_AGENT, user_agent())
        .header(header::ACCEPT, "application/json")
        .body(Full::new(Bytes::new()))
        .map_err(|e| e.to_string())?;
    match tokio::time::timeout(Duration::from_secs(15), crate::pathfinder::send(req)).await {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("timeout after 15 s".into()),
    }
}

fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// (text, start, explicit end) per word → words with ends: explicit end, else the next word's
/// start, else the line end, else start + 500 ms. Ends never precede starts.
fn fill_ends(raw: Vec<(String, u64, Option<u64>)>, line_end: Option<u64>) -> Vec<LyricWord> {
    let starts: Vec<u64> = raw.iter().map(|w| w.1).collect();
    raw.into_iter()
        .enumerate()
        .map(|(i, (text, start, end))| {
            let end = end
                .or_else(|| starts.get(i + 1).copied())
                .or(line_end)
                .filter(|e| *e > start)
                .unwrap_or(start + 500);
            LyricWord { text, start_ms: start, end_ms: end }
        })
        .collect()
}

fn ms(v: f64) -> u64 {
    if v.is_finite() && v > 0.0 { v.round() as u64 } else { 0 }
}

/// `null` → default: LRCLIB/Musixmatch send null for unknown fields (e.g. `"duration": null`),
/// which must not fail a whole response.
fn nullable<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Option::unwrap_or_default)
}

// ---- 1. Spotify color-lyrics ----

struct SpotifyLyrics {
    sync_type: String,
    lines: Vec<LyricLine>,
    provider: String,
    /// Set when SYLLABLE_SYNCED and every syllable parsed.
    word_lines: Option<Vec<LyricLine>>,
}

#[derive(Deserialize)]
struct ColorResponse {
    lyrics: ColorBody,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ColorBody {
    #[serde(default, deserialize_with = "nullable")]
    sync_type: String,
    #[serde(default, deserialize_with = "nullable")]
    lines: Vec<ColorLine>,
    #[serde(default, deserialize_with = "nullable")]
    provider_display_name: String,
    #[serde(default, deserialize_with = "nullable")]
    provider: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ColorLine {
    #[serde(default)]
    start_time_ms: Value,
    #[serde(default)]
    end_time_ms: Value,
    #[serde(default)]
    words: String,
    #[serde(default)]
    syllables: Vec<Value>,
}

/// Spotify sends numbers as strings ("12345"); accept both.
fn num(v: &Value) -> Option<u64> {
    match v {
        Value::String(s) => s.trim().parse::<f64>().ok().map(ms),
        Value::Number(n) => n.as_f64().map(ms),
        _ => None,
    }
}

/// Ok(None) when Spotify has no lyrics for the track (404 / empty body).
async fn spotify_lyrics(session: &Session, id: &str) -> Result<Option<SpotifyLyrics>, CoreError> {
    let path = format!("/color-lyrics/v2/track/{id}?format=json&vocalRemoval=false&market=from_token");
    let mut headers = HeaderMap::new();
    headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert("app-platform", HeaderValue::from_static("WebPlayer"));
    let body = match session.spclient().request(&Method::GET, &path, Some(headers), None).await {
        Ok(b) => b,
        Err(e) if e.kind == librespot_core::error::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if body.is_empty() {
        return Ok(None);
    }
    parse_spotify(&body).map(Some)
}

fn parse_spotify(body: &[u8]) -> Result<SpotifyLyrics, CoreError> {
    let l = serde_json::from_slice::<ColorResponse>(body).map_err(CoreError::other)?.lyrics;
    let word_lines = if l.sync_type == "SYLLABLE_SYNCED" { spotify_syllables(&l.lines) } else { None };
    let lines = l
        .lines
        .into_iter()
        .map(|line| LyricLine {
            start_ms: num(&line.start_time_ms).unwrap_or(0),
            end_ms: num(&line.end_time_ms).filter(|e| *e > 0),
            words: line.words,
            word_timings: Vec::new(),
        })
        .collect();
    Ok(SpotifyLyrics {
        sync_type: l.sync_type,
        lines,
        provider: if l.provider_display_name.is_empty() { l.provider } else { l.provider_display_name },
        word_lines,
    })
}

/// Syllables of a SYLLABLE_SYNCED response. The shape is undocumented and unseen: a syllable
/// needs a start (`startTimeMs`) and either its text (`text`/`words`/`chars`) or a char count
/// (`numChars`/`charCount`/`length`) into the line; anything else rejects the whole response.
fn spotify_syllables(lines: &[ColorLine]) -> Option<Vec<LyricLine>> {
    let mut out = Vec::with_capacity(lines.len());
    let mut any = false;
    for line in lines {
        let start = num(&line.start_time_ms).unwrap_or(0);
        let end = num(&line.end_time_ms).filter(|e| *e > 0);
        let chars: Vec<char> = line.words.chars().collect();
        let mut pos = 0usize;
        let mut raw = Vec::with_capacity(line.syllables.len());
        for syl in &line.syllables {
            let s_start = num(syl.get("startTimeMs")?)?;
            let s_end = syl.get("endTimeMs").and_then(num).filter(|e| *e > 0);
            let text = ["text", "words", "chars"]
                .iter()
                .find_map(|k| syl.get(*k).and_then(Value::as_str).map(str::to_owned));
            let text = match text {
                Some(t) => t,
                None => {
                    let n = ["numChars", "charCount", "length"].iter().find_map(|k| syl.get(*k).and_then(Value::as_u64))? as usize;
                    let t: String = chars.get(pos..pos + n)?.iter().collect();
                    pos += n;
                    t
                }
            };
            raw.push((text, s_start, s_end));
        }
        // Spaces between syllables-by-count belong to the preceding syllable.
        if pos > 0 && pos < chars.len() && raw.last().is_some() {
            let rest: String = chars[pos..].iter().collect();
            if rest.trim().is_empty() {
                raw.last_mut()?.0.push_str(&rest);
            } else {
                return None;
            }
        }
        any |= !raw.is_empty();
        out.push(LyricLine { start_ms: start, end_ms: end, words: line.words.clone(), word_timings: fill_ends(raw, end) });
    }
    any.then_some(out)
}

// ---- 2. LRCLIB ----

const LRCLIB_SEARCH: &str = "https://lrclib.net/api/search";
const LRCLIB_MAX_DURATION_DIFF_MS: u64 = 2_000;

#[derive(Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct LrclibHit {
    id: u64,
    #[serde(default, deserialize_with = "nullable")]
    track_name: String,
    #[serde(default, deserialize_with = "nullable")]
    artist_name: String,
    #[serde(default, deserialize_with = "nullable")]
    duration: f64,
    #[serde(default, deserialize_with = "nullable")]
    instrumental: bool,
    #[serde(default, deserialize_with = "nullable")]
    has_word_sync: bool,
    #[serde(default, deserialize_with = "nullable")]
    lyricsfile: Option<String>,
}

#[derive(Deserialize)]
struct LyricsFile {
    #[serde(default, deserialize_with = "nullable")]
    lines: Vec<LfLine>,
}

#[derive(Deserialize)]
struct LfLine {
    #[serde(default)]
    text: Option<String>,
    start_ms: Option<f64>,
    end_ms: Option<f64>,
    #[serde(default, deserialize_with = "nullable")]
    words: Vec<LfWord>,
}

#[derive(Deserialize)]
struct LfWord {
    #[serde(default)]
    text: Option<String>,
    start_ms: Option<f64>,
    end_ms: Option<f64>,
}

async fn lrclib(id: &str, m: &TrackMeta) -> Outcome {
    let Some(artist) = m.artists.first() else { return Outcome::Missing("track has no artist".into()) };
    let title = title_parts(&m.title).base;
    let url = format!("{LRCLIB_SEARCH}?track_name={}&artist_name={}", enc(&title), enc(artist));
    let mut hits = match lrclib_search(&url).await {
        Ok(h) => h,
        Err(e) => return Outcome::Failed(e),
    };
    if hits.is_empty() {
        log::debug!("lyrics {id}: lrclib field search empty, trying q=");
        let url = format!("{LRCLIB_SEARCH}?q={}", enc(&format!("{title} {artist}")));
        hits = match lrclib_search(&url).await {
            Ok(h) => h,
            Err(e) => return Outcome::Failed(e),
        };
    }
    let total = hits.len();
    let word_synced = hits.iter().filter(|h| h.has_word_sync).count();
    let Some(best) = pick_lrclib(hits, m) else {
        return Outcome::Missing(format!("no match among {total} results ({word_synced} word-synced)"));
    };
    log::debug!(
        "lyrics {id}: lrclib picked record {} (duration {:.0} s vs {} ms), {total} results, {word_synced} word-synced",
        best.id,
        best.duration,
        m.duration_ms
    );
    match parse_lyricsfile(best.lyricsfile.as_deref().unwrap_or_default()) {
        Ok(lines) => Outcome::Found(lines),
        Err(e) => Outcome::Failed(format!("record {}: unparseable lyricsfile: {e}", best.id)),
    }
}

async fn lrclib_search(url: &str) -> Result<Vec<LrclibHit>, String> {
    let (status, body) = http_get(url).await?;
    if !status.is_success() {
        return Err(format!("search HTTP {status}: {}", crate::applog::body_snippet(&body)));
    }
    serde_json::from_slice(&body).map_err(|e| format!("search response: {e}"))
}

/// Word-synced, non-instrumental hits matching title/artists/duration; closest duration, then
/// newest record.
fn pick_lrclib(hits: Vec<LrclibHit>, m: &TrackMeta) -> Option<LrclibHit> {
    hits.into_iter()
        .filter(|h| h.has_word_sync && !h.instrumental && h.lyricsfile.as_deref().is_some_and(|f| !f.is_empty()))
        .filter(|h| ms(h.duration * 1000.0).abs_diff(m.duration_ms) <= LRCLIB_MAX_DURATION_DIFF_MS)
        .filter(|h| same_song(&m.title, &m.artists, &h.track_name, &h.artist_name))
        .min_by_key(|h| (ms(h.duration * 1000.0).abs_diff(m.duration_ms), u64::MAX - h.id))
}

fn parse_lyricsfile(yaml: &str) -> Result<Vec<LyricLine>, String> {
    let file: LyricsFile = serde_norway::from_str(yaml).map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(file.lines.len());
    let mut timed = 0;
    for line in file.lines {
        let text = line.text.unwrap_or_default();
        if text.trim().is_empty() {
            continue;
        }
        let start = line.start_ms.map(ms).or_else(|| line.words.first().and_then(|w| w.start_ms).map(ms)).unwrap_or(0);
        let end = line.end_ms.map(ms).filter(|e| *e > start);
        let raw: Vec<_> = line
            .words
            .into_iter()
            .filter_map(|w| Some((w.text.unwrap_or_default(), ms(w.start_ms?), w.end_ms.map(ms))))
            .filter(|w| !w.0.is_empty())
            .collect();
        timed += usize::from(!raw.is_empty());
        out.push(LyricLine { start_ms: start, end_ms: end, words: text, word_timings: fill_ends(raw, end) });
    }
    if timed == 0 {
        return Err("no word timings".into());
    }
    Ok(out)
}

/// Title split into its base (no "- Remastered 2011", "(feat. X)", "(Live)"), version tags that
/// change the recording (live, remix, …) and featured names.
#[derive(Debug, PartialEq)]
struct TitleParts {
    base: String,
    tags: Vec<&'static str>,
    featured: Vec<String>,
}

const VERSION_TAGS: &[&str] = &[
    "live", "remix", "acoustic", "instrumental", "karaoke", "demo", "unplugged", "slowed", "sped", "nightcore", "cover",
    "reprise", "orchestral",
];
const CONNECTORS: &[&str] = &["feat", "ft", "featuring", "with", "and", "x", "vs", "the"];

fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

fn title_parts(title: &str) -> TitleParts {
    let lower = title.to_lowercase();
    let cut = [" - ", " (", " [", " feat. ", " ft. "]
        .iter()
        .filter_map(|p| lower.find(p))
        .min()
        .unwrap_or(title.len());
    let base = title[..cut].trim().to_owned();
    let rest = &lower[cut..];
    let rest_words = words(rest);
    let tags = VERSION_TAGS.iter().copied().filter(|t| rest_words.iter().any(|w| w == t)).collect();
    // Names after feat/ft/featuring/with inside the suffix.
    let mut featured = Vec::new();
    for marker in ["feat.", "feat ", "ft.", "featuring ", "(with ", "[with "] {
        if let Some(i) = rest.find(marker) {
            let names = &rest[i + marker.len()..];
            let names = names.split([')', ']']).next().unwrap_or_default();
            featured.extend(words(names).into_iter().filter(|w| !CONNECTORS.contains(&w.as_str())));
        }
    }
    TitleParts { base, tags, featured }
}

fn norm(s: &str) -> String {
    s.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Same recording as far as names tell: equal base title and version tags, the primary
/// artist credited, and the same featured artists on both sides (a "feat." variant has an
/// extra verse, so a mismatch either way is rejected).
fn same_song(sp_title: &str, sp_artists: &[String], lr_title: &str, lr_artist: &str) -> bool {
    let (sp, lr) = (title_parts(sp_title), title_parts(lr_title));
    if norm(&sp.base) != norm(&lr.base) || sp.tags != lr.tags {
        return false;
    }
    let Some(primary) = sp_artists.first() else { return false };
    if !norm(lr_artist).contains(&norm(primary)) {
        return false;
    }
    let sp_words: Vec<String> = sp_artists.iter().flat_map(|a| words(a)).chain(sp.featured.iter().cloned()).collect();
    let primary_words = words(primary);
    // Names LRCLIB credits that Spotify doesn't.
    let lr_extra = words(lr_artist)
        .into_iter()
        .chain(lr.featured.iter().cloned())
        .any(|w| !CONNECTORS.contains(&w.as_str()) && !sp_words.contains(&w));
    if lr_extra {
        return false;
    }
    // Spotify's other artists (or title features) must show up on the LRCLIB side too.
    let lr_words: Vec<String> = words(lr_artist).into_iter().chain(lr.featured).collect();
    sp_artists
        .iter()
        .skip(1)
        .flat_map(|a| words(a))
        .chain(sp.featured)
        .filter(|w| !CONNECTORS.contains(&w.as_str()) && !primary_words.contains(w))
        .all(|w| lr_words.contains(&w))
}

// ---- 3. Musixmatch richsync ----

const MXM_BASE: &str = "https://apic.musixmatch.com/ws/1.1/";
const MXM_APP_ID: &str = "mac-ios-v2.0";
/// After a captcha or a broken token endpoint, leave Musixmatch alone this long.
const MXM_COOLDOWN_MS: u64 = 60 * 60 * 1000;
const MXM_MAX_LENGTH_DIFF_S: u64 = 3;

#[derive(Serialize, Deserialize, Default, Clone)]
struct MxmState {
    #[serde(default)]
    token: Option<String>,
    #[serde(default)]
    blocked_until_ms: u64,
}

struct Musixmatch {
    path: PathBuf,
    /// Loaded from `path` on first use. Held across a whole lookup: one Musixmatch exchange at a
    /// time, so a bad token is renewed once, not by every concurrent lookup.
    state: Mutex<Option<MxmState>>,
}

/// Musixmatch's own status from `message.header`.
struct MxmHeader {
    status: u64,
    hint: String,
}

fn mxm_header(body: &Value) -> MxmHeader {
    let h = &body["message"]["header"];
    MxmHeader {
        status: h["status_code"].as_u64().unwrap_or(0),
        hint: h["hint"].as_str().unwrap_or_default().to_owned(),
    }
}

enum MxmCall {
    Ok(Value),
    NotFound,
    /// Token rejected, renewable (hint "renew" or none).
    Unauthorized,
    Captcha,
    Err(String),
}

impl Musixmatch {
    async fn richsync(&self, id: &str, meta: Option<&TrackMeta>) -> Outcome {
        let mut guard = self.state.lock().await;
        let state = guard.get_or_insert_with(|| self.load());
        let now = now_ms();
        if state.blocked_until_ms > now {
            return Outcome::Failed(format!("cooling down after captcha, {} s left", (state.blocked_until_ms - now) / 1000));
        }
        let mut queries = Vec::new();
        if let Some(isrc) = meta.and_then(|m| m.isrc.as_deref()) {
            queries.push(("isrc", format!("track_isrc={}", enc(isrc))));
        }
        queries.push(("spotify id", format!("track_spotify_id={id}")));
        let mut renewed = false;
        let mut qi = 0;
        while qi < queries.len() {
            let token = match &state.token {
                Some(t) => t.clone(),
                None => match self.fetch_token().await {
                    Ok(t) => {
                        log::debug!("lyrics: musixmatch token fetched");
                        state.token = Some(t.clone());
                        self.save(state);
                        t
                    }
                    Err(MxmCall::Captcha) => return self.block(state, "token.get"),
                    Err(MxmCall::Err(e)) => return Outcome::Failed(format!("token.get: {e}")),
                    Err(_) => return Outcome::Failed("token.get: unexpected status".into()),
                },
            };
            let (by, query) = &queries[qi];
            let url = format!("{MXM_BASE}track.richsync.get?{query}&app_id={MXM_APP_ID}&usertoken={token}&format=json");
            match mxm_call(&url).await {
                MxmCall::Ok(v) => {
                    let rs = &v["message"]["body"]["richsync"];
                    let length = rs["richsync_length"].as_u64();
                    if let (Some(len), Some(m)) = (length, meta) {
                        let diff = len.abs_diff(m.duration_ms / 1000);
                        if diff > MXM_MAX_LENGTH_DIFF_S {
                            log::debug!("lyrics {id}: musixmatch richsync by {by} is {len} s vs track {} ms, skipping", m.duration_ms);
                            qi += 1;
                            continue;
                        }
                    }
                    let Some(body) = rs["richsync_body"].as_str() else {
                        return Outcome::Failed(format!("by {by}: no richsync_body"));
                    };
                    return match parse_richsync(body) {
                        Ok(lines) => {
                            log::debug!("lyrics {id}: musixmatch richsync by {by}");
                            Outcome::Found(lines)
                        }
                        Err(e) => Outcome::Failed(format!("by {by}: unparseable richsync: {e}")),
                    };
                }
                MxmCall::NotFound => {
                    log::debug!("lyrics {id}: musixmatch no richsync by {by}");
                    qi += 1;
                }
                MxmCall::Unauthorized if !renewed => {
                    log::debug!("lyrics {id}: musixmatch token rejected, renewing once");
                    renewed = true;
                    state.token = None;
                    self.save(state);
                }
                MxmCall::Unauthorized => return Outcome::Failed("track.richsync.get: 401 with a fresh token".into()),
                MxmCall::Captcha => return self.block(state, "track.richsync.get"),
                MxmCall::Err(e) => return Outcome::Failed(format!("track.richsync.get by {by}: {e}")),
            }
        }
        Outcome::Missing("no richsync".into())
    }

    fn block(&self, state: &mut MxmState, what: &str) -> Outcome {
        state.token = None;
        state.blocked_until_ms = now_ms() + MXM_COOLDOWN_MS;
        self.save(state);
        Outcome::Failed(format!("{what}: captcha, pausing musixmatch for {} min", MXM_COOLDOWN_MS / 60_000))
    }

    async fn fetch_token(&self) -> Result<String, MxmCall> {
        let url = format!("{MXM_BASE}token.get?app_id={MXM_APP_ID}");
        match mxm_call(&url).await {
            MxmCall::Ok(v) => {
                let t = v["message"]["body"]["user_token"].as_str().unwrap_or_default();
                // A throttled client gets a dummy token of zeros (seen on apic-desktop) or
                // "UpgradeOnly…": treat both like a captcha.
                if t.is_empty() || t.chars().all(|c| c == '0') || t.starts_with("UpgradeOnly") {
                    Err(MxmCall::Captcha)
                } else {
                    Ok(t.to_owned())
                }
            }
            MxmCall::NotFound => Err(MxmCall::Err("404".into())),
            other => Err(other),
        }
    }

    fn load(&self) -> MxmState {
        match std::fs::read(&self.path) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                log::warn!("lyrics: {} unreadable, starting over: {e}", self.path.display());
                MxmState::default()
            }),
            Err(_) => MxmState::default(),
        }
    }

    fn save(&self, state: &MxmState) {
        let tmp = self.path.with_extension("json.tmp");
        let res = serde_json::to_vec(state)
            .map_err(|e| e.to_string())
            .and_then(|b| std::fs::write(&tmp, b).map_err(|e| e.to_string()))
            .and_then(|_| std::fs::rename(&tmp, &self.path).map_err(|e| e.to_string()));
        if let Err(e) = res {
            log::warn!("lyrics: saving {} failed: {e}", self.path.display());
        }
    }
}

async fn mxm_call(url: &str) -> MxmCall {
    let (status, body) = match http_get(url).await {
        Ok(r) => r,
        Err(e) => return MxmCall::Err(e),
    };
    if !status.is_success() {
        return MxmCall::Err(format!("HTTP {status}: {}", crate::applog::body_snippet(&body)));
    }
    let v: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => return MxmCall::Err(format!("response: {e}")),
    };
    let h = mxm_header(&v);
    match h.status {
        200 => MxmCall::Ok(v),
        404 => MxmCall::NotFound,
        401 if h.hint == "captcha" => MxmCall::Captcha,
        401 => MxmCall::Unauthorized,
        s => MxmCall::Err(format!("status {s}{}", if h.hint.is_empty() { String::new() } else { format!(" ({})", h.hint) })),
    }
}

#[derive(Deserialize)]
struct RsLine {
    #[serde(default, deserialize_with = "nullable")]
    ts: f64,
    #[serde(default, deserialize_with = "nullable")]
    te: f64,
    #[serde(default, deserialize_with = "nullable")]
    l: Vec<RsToken>,
    #[serde(default, deserialize_with = "nullable")]
    x: String,
}

#[derive(Deserialize)]
struct RsToken {
    #[serde(default, deserialize_with = "nullable")]
    c: String,
    #[serde(default, deserialize_with = "nullable")]
    o: f64,
}

/// richsync_body: lines with `ts`/`te` (s) and tokens `c` at offset `o` (s from `ts`). Spaces
/// are separate tokens: appended to the word before them, their offset ends that word.
fn parse_richsync(body: &str) -> Result<Vec<LyricLine>, String> {
    let lines: Vec<RsLine> = serde_json::from_str(body).map_err(|e| e.to_string())?;
    let out: Vec<LyricLine> = lines
        .into_iter()
        .filter(|l| !l.x.trim().is_empty())
        .map(|l| {
            let start = ms(l.ts * 1000.0);
            let end = Some(ms(l.te * 1000.0)).filter(|e| *e > start);
            let mut raw: Vec<(String, u64, Option<u64>)> = Vec::new();
            for t in l.l {
                let at = ms((l.ts + t.o) * 1000.0);
                if t.c.trim().is_empty() {
                    if let Some(prev) = raw.last_mut() {
                        prev.0.push_str(&t.c);
                        prev.2.get_or_insert(at);
                    }
                } else {
                    raw.push((t.c, at, None));
                }
            }
            LyricLine { start_ms: start, end_ms: end, words: l.x, word_timings: fill_ends(raw, end) }
        })
        .collect();
    if out.iter().all(|l| l.word_timings.is_empty()) {
        return Err("no word timings".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(title: &str, artists: &[&str], duration_ms: u64) -> TrackMeta {
        TrackMeta { title: title.into(), artists: artists.iter().map(|a| a.to_string()).collect(), duration_ms, isrc: None }
    }

    #[test]
    fn lyricsfile_words_and_ends() {
        let yaml = r#"version: '1.0'
metadata:
  title: Blinding Lights
  duration_ms: 200000
lines:
- text: ''
  start_ms: 1000
  end_ms: 2000
- text: I've been tryna call
  start_ms: 27100
  end_ms: 28198
  words:
  - text: 'I''ve '
    start_ms: 27139
  - text: 'been '
    start_ms: 27528
    end_ms: 27700
  - text: call
    start_ms: 28130
- text: no
  start_ms: 30000
  words:
  - text: 123
    start_ms: 30000
"#;
        let lines = parse_lyricsfile(yaml).unwrap();
        assert_eq!(lines.len(), 2, "empty line dropped");
        let w = &lines[0].word_timings;
        assert_eq!(lines[0].words, "I've been tryna call");
        assert_eq!(lines[0].end_ms, Some(28198));
        assert_eq!(w[0], LyricWord { text: "I've ".into(), start_ms: 27139, end_ms: 27528 });
        assert_eq!(w[1].end_ms, 27700, "explicit end kept");
        assert_eq!(w[2].end_ms, 28198, "last word ends with the line");
        assert_eq!(lines[1].words, "no", "plain scalars stay strings");
        assert_eq!(lines[1].word_timings[0].text, "123");
        assert_eq!(lines[1].word_timings[0].end_ms, 30500, "no end anywhere: start + 500");
    }

    #[test]
    fn lyricsfile_without_words_is_error() {
        assert!(parse_lyricsfile("lines:\n- text: Yeah\n  start_ms: 1\n  end_ms: 2\n").is_err());
    }

    #[test]
    fn richsync_spaces_end_words() {
        let body = r#"[{"ts":27.329,"te":28.14,"l":[{"c":"I've","o":0},{"c":" ","o":0.278},{"c":"been","o":0.333},{"c":" ","o":0.477},{"c":"call","o":0.733}],"x":"I've been call"},
            {"ts":30,"te":31,"l":[],"x":""}]"#;
        let lines = parse_richsync(body).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].start_ms, 27329);
        assert_eq!(lines[0].end_ms, Some(28140));
        let w = &lines[0].word_timings;
        assert_eq!(w[0], LyricWord { text: "I've ".into(), start_ms: 27329, end_ms: 27607 });
        assert_eq!(w[1], LyricWord { text: "been ".into(), start_ms: 27662, end_ms: 27806 });
        assert_eq!(w[2], LyricWord { text: "call".into(), start_ms: 28062, end_ms: 28140 });
        let joined: String = w.iter().map(|w| w.text.as_str()).collect();
        assert_eq!(joined, lines[0].words);
    }

    #[test]
    fn spotify_line_synced() {
        let body = br#"{"lyrics":{"syncType":"LINE_SYNCED","lines":[{"startTimeMs":"1000","words":"Hello","syllables":[],"endTimeMs":"0"}],"provider":"MusixMatch","providerDisplayName":"Musixmatch"}}"#;
        let s = parse_spotify(body).unwrap();
        assert_eq!(s.sync_type, "LINE_SYNCED");
        assert!(s.word_lines.is_none());
        assert_eq!(s.lines[0], LyricLine { start_ms: 1000, words: "Hello".into(), end_ms: None, word_timings: vec![] });
        assert_eq!(s.provider, "Musixmatch");
    }

    #[test]
    fn spotify_syllables_by_count_and_text() {
        let body = br#"{"lyrics":{"syncType":"SYLLABLE_SYNCED","lines":[
            {"startTimeMs":"1000","endTimeMs":"2000","words":"Hel lo","syllables":[{"startTimeMs":"1000","numChars":4},{"startTimeMs":"1500","numChars":2}]},
            {"startTimeMs":"3000","words":"Bye","syllables":[{"startTimeMs":3000,"endTimeMs":3400,"text":"Bye"}]}]}}"#;
        let s = parse_spotify(body).unwrap();
        let w = s.word_lines.unwrap();
        assert_eq!(w[0].word_timings[0], LyricWord { text: "Hel ".into(), start_ms: 1000, end_ms: 1500 });
        assert_eq!(w[0].word_timings[1], LyricWord { text: "lo".into(), start_ms: 1500, end_ms: 2000 });
        assert_eq!(w[1].word_timings[0].end_ms, 3400);
    }

    #[test]
    fn spotify_syllables_unknown_shape_rejected() {
        let body = br#"{"lyrics":{"syncType":"SYLLABLE_SYNCED","lines":[{"startTimeMs":"1000","words":"Hi","syllables":[{"foo":1}]}]}}"#;
        let s = parse_spotify(body).unwrap();
        assert!(s.word_lines.is_none());
        assert_eq!(s.lines.len(), 1);
    }

    #[test]
    fn title_parts_strip_versions() {
        let p = title_parts("Bohemian Rhapsody - Remastered 2011");
        assert_eq!(p.base, "Bohemian Rhapsody");
        assert!(p.tags.is_empty());
        let p = title_parts("Levitating (feat. DaBaby)");
        assert_eq!((p.base.as_str(), p.featured), ("Levitating", vec!["dababy".to_string()]));
        assert_eq!(title_parts("Song - Live at Wembley").tags, vec!["live"]);
    }

    #[test]
    fn same_song_rules() {
        let dua = ["Dua Lipa".to_string()];
        assert!(same_song("Levitating", &dua, "Levitating", "Dua Lipa"));
        assert!(!same_song("Levitating", &dua, "Levitating (feat. DaBaby)", "Dua Lipa"));
        assert!(!same_song("Levitating", &dua, "Levitating", "Dua Lipa, DaBaby"));
        assert!(!same_song("Levitating", &dua, "Levitating (Remix)", "Dua Lipa"));
        let both = ["Dua Lipa".to_string(), "DaBaby".to_string()];
        assert!(same_song("Levitating (feat. DaBaby)", &both, "Levitating", "Dua Lipa feat. DaBaby"));
        assert!(!same_song("Levitating (feat. DaBaby)", &both, "Levitating", "Dua Lipa"));
        assert!(same_song("Zoutelande", &["BLØF".into(), "Geike Arnaert".into()], "Zoutelande (feat. Geike Arnaert)", "BLØF"));
        assert!(same_song("Bohemian Rhapsody - Remastered 2011", &["Queen".into()], "Bohemian Rhapsody", "Queen"));
        assert!(!same_song("Blinding Lights", &["The Weeknd".into()], "Blinding Lights", "Some Cover Band"));
    }

    #[test]
    fn pick_closest_duration() {
        let hit = |id, dur, word| LrclibHit {
            id,
            track_name: "Blinding Lights".into(),
            artist_name: "The Weeknd".into(),
            duration: dur,
            instrumental: false,
            has_word_sync: word,
            lyricsfile: Some("x".into()),
        };
        let m = meta("Blinding Lights", &["The Weeknd"], 200_040);
        let best = pick_lrclib(vec![hit(1, 263.0, true), hit(2, 203.0, true), hit(3, 200.0, false), hit(4, 200.0, true), hit(5, 200.0, true)], &m);
        assert_eq!(best.map(|h| h.id), Some(5), "closest duration, newest record");
        assert!(pick_lrclib(vec![hit(1, 203.0, true)], &m).is_none(), "> 2 s off");
    }

    #[test]
    fn cache_versions_and_refresh() {
        let dir = std::env::temp_dir().join(format!("fastify-lyrics-test-{}", std::process::id()));
        let store = Store::new(&dir);
        let none = LyricsLookup { lyrics: None, provisional: false };
        assert!(store.read("abc").is_none(), "miss");
        store.write("abc", &none);
        let e = store.read("abc").expect("hit, negative result cached");
        assert!(e.lookup.lyrics.is_none());
        assert_eq!(refresh_after(&e.lookup), Some(REFRESH_NOT_WORD_MS));
        std::fs::write(store.path("old"), br#"{"lyrics":{"synced":true,"lines":[]}}"#).unwrap();
        assert!(store.read("old").is_none(), "unversioned entry refetched");
        assert_eq!(refresh_after(&LyricsLookup { lyrics: None, provisional: true }), Some(REFRESH_PROVISIONAL_MS));
        let word = Lyrics { synced: true, lines: vec![], provider: "LRCLIB".into(), sync: LyricsSync::Word, source: LyricsSource::Lrclib };
        assert_eq!(refresh_after(&LyricsLookup { lyrics: Some(word.clone()), provisional: false }), None);
        assert_eq!(refresh_after(&LyricsLookup { lyrics: Some(word), provisional: true }), None, "word sync kept");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lrclib_null_fields() {
        let hits: Vec<LrclibHit> = serde_json::from_str(
            r#"[{"id":1,"trackName":"A","artistName":null,"duration":null,"instrumental":null,"hasWordSync":null,"lyricsfile":null}]"#,
        )
        .unwrap();
        assert_eq!(hits[0].duration, 0.0);
        assert!(!hits[0].has_word_sync);
        let rs = parse_richsync(r#"[{"ts":1.0,"te":null,"l":[{"c":"Hi","o":null}],"x":"Hi"}]"#).unwrap();
        assert_eq!(rs[0].word_timings[0].start_ms, 1000);
    }

    #[test]
    fn url_encoding() {
        assert_eq!(enc("BLØF & Co"), "BL%C3%98F%20%26%20Co");
    }
}

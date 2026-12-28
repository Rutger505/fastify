//! Spotify's web GraphQL API ("pathfinder"), used only for data no spclient endpoint carries:
//! the artist overview (top track play counts, "Fans also like", avatar fallback, followed flag),
//! album/playlist/artist search (context-resolve search is tracks only) and the personal Wrapped
//! "Your Top Songs <year>" playlists (not in the rootlist unless saved).
//!
//! Queries are persisted: the client sends an operation name plus the sha256 of the query text.
//! Spotify changes those hashes when it redeploys the web player, so when the server rejects a
//! hash the current one is scraped from the web player bundle and the request is retried once.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use bytes::Bytes;
use http::{Method, Request, header};
use http_body_util::{BodyExt, Full};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use librespot_core::Session;
use serde_json::{Value, json};

use crate::library::{AlbumInfo, ArtistInfo, ArtistRef, PlaylistInfo};
use crate::{CatalogSearch, CoreError};

const ENDPOINT: &str = "https://api-partner.spotify.com/pathfinder/v2/query";
const WEB_PLAYER: &str = "https://open.spotify.com/";
/// A desktop browser UA: other agents get the mobile web player, whose bundles lack the hashes.
const BROWSER_UA: &str = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";

/// Hashes known to work (scraped 2026-10-30). Replaced at runtime when they go stale.
const KNOWN_HASHES: &[(&str, &str)] = &[
    ("queryArtistOverview", "9f8134ef565e78621f1e1793555bd6633c5ac144ae0f89604ed3ae3f80b3c8e6"),
    ("searchDesktop", "eef7cc54888d91bdd6802623477873caa3948ae173a0c34fd86827b267e94c03"),
    ("searchPlaylists", "d520014e748f9ea44f7707d8df1819867ac1205e8b7f3e28f22fe5fc858921b1"),
];

type HttpsClient = Client<hyper_rustls::HttpsConnector<HttpConnector>, Full<Bytes>>;

fn client() -> &'static HttpsClient {
    static CLIENT: OnceLock<HttpsClient> = OnceLock::new();
    CLIENT.get_or_init(|| {
        let tls = hyper_rustls::HttpsConnectorBuilder::new()
            .with_webpki_roots()
            .https_only()
            .enable_http1()
            .enable_http2()
            .build();
        Client::builder(TokioExecutor::new()).build(tls)
    })
}

fn hashes() -> &'static Mutex<HashMap<String, String>> {
    static HASHES: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    HASHES.get_or_init(|| {
        Mutex::new(
            KNOWN_HASHES
                .iter()
                .map(|(op, h)| (op.to_string(), h.to_string()))
                .collect(),
        )
    })
}

pub(crate) async fn send(req: Request<Full<Bytes>>) -> Result<(http::StatusCode, Bytes), CoreError> {
    let res = client()
        .request(req)
        .await
        .map_err(|e| CoreError::Network { msg: e.to_string() })?;
    let status = res.status();
    let body = res
        .into_body()
        .collect()
        .await
        .map_err(|e| CoreError::Network { msg: e.to_string() })?
        .to_bytes();
    Ok((status, body))
}

async fn get_text(url: &str) -> Result<String, CoreError> {
    let req = Request::get(url)
        .header(header::USER_AGENT, BROWSER_UA)
        .body(Full::new(Bytes::new()))
        .map_err(CoreError::other)?;
    let (status, body) = send(req).await?;
    if !status.is_success() {
        return Err(CoreError::other(format!("GET {url}: HTTP {status}: {}", crate::applog::body_snippet(&body))));
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// Finds `"<op>","query","<hash>"` in the web player's scripts: the entry bundles first, then the
/// lazily loaded chunks (search queries live in `xpui-routes-search`), named ones first.
async fn scrape_hash(op: &str) -> Result<String, CoreError> {
    let html = get_text(WEB_PLAYER).await?;
    let needle = format!("\"{op}\",\"query\",\"");
    let find = |js: &str| {
        let rest = js.split(&needle).nth(1)?;
        let hash: String = rest.chars().take_while(char::is_ascii_hexdigit).collect();
        (hash.len() == 64).then_some(hash)
    };
    let scripts: Vec<String> = html
        .split("src=\"")
        .skip(1)
        .filter_map(|s| s.split('"').next())
        .filter(|u| u.starts_with("https://") && u.ends_with(".js") && u.contains("web-player"))
        .map(str::to_owned)
        .collect();
    let mut chunks = Vec::new();
    for url in &scripts {
        let js = get_text(url).await?;
        if let Some(hash) = find(&js) {
            log::info!("pathfinder: {op} hash refreshed from {url}");
            return Ok(hash);
        }
        if let Some(base) = url.rsplit_once('/').map(|(b, _)| b) {
            chunks.extend(chunk_urls(&js).into_iter().map(|c| format!("{base}/{c}")));
        }
    }
    for url in chunks {
        // A chunk that fails to load can't hold the hash; keep looking.
        let Ok(js) = get_text(&url).await else { continue };
        if let Some(hash) = find(&js) {
            log::info!("pathfinder: {op} hash refreshed from {url}");
            return Ok(hash);
        }
    }
    Err(CoreError::other(format!(
        "pathfinder: no hash for {op} in the web player"
    )))
}

/// Lazy chunk file names from the bundler's url function:
/// `.u=e=>""+(({<id>:"<name>",...})[e]||e)+"."+({<id>:"<hash>",...})[e]+".js"`. Named chunks first.
fn chunk_urls(js: &str) -> Vec<String> {
    const START: &str = ".u=e=>\"\"+(({";
    const MID: &str = "})[e]||e)+\".\"+({";
    const END: &str = "})[e]+\".js\"";
    let Some(rest) = js.split(START).nth(1) else { return Vec::new() };
    let Some((names, rest)) = rest.split_once(MID) else { return Vec::new() };
    let Some((hashes, _)) = rest.split_once(END) else { return Vec::new() };
    let pairs = |s: &str| -> Vec<(String, String)> {
        s.split(',')
            .filter_map(|kv| {
                let (k, v) = kv.split_once(':')?;
                Some((k.trim_matches('"').to_owned(), v.trim_matches('"').to_owned()))
            })
            .collect()
    };
    let names: HashMap<String, String> = pairs(names).into_iter().collect();
    let mut urls: Vec<(bool, String)> = pairs(hashes)
        .into_iter()
        .map(|(id, hash)| match names.get(&id) {
            Some(name) => (false, format!("{name}.{hash}.js")),
            None => (true, format!("{id}.{hash}.js")),
        })
        .collect();
    urls.sort_by_key(|(unnamed, _)| *unnamed);
    urls.into_iter().map(|(_, u)| u).collect()
}

/// Runs a persisted query and returns its `data` object.
pub async fn query(session: &Session, op: &str, variables: Value) -> Result<Value, CoreError> {
    let known = hashes().lock().unwrap().get(op).cloned();
    let hash = match known {
        Some(h) => h,
        None => scrape_hash(op).await?,
    };
    match query_with(session, op, &hash, &variables).await {
        Err(Stale(msg)) => {
            log::warn!("pathfinder: {op} hash rejected ({msg}), scraping the current one");
            let fresh = scrape_hash(op).await?;
            hashes()
                .lock()
                .unwrap()
                .insert(op.to_owned(), fresh.clone());
            query_with(session, op, &fresh, &variables)
                .await
                .map_err(|Stale(msg)| CoreError::other(format!("pathfinder {op}: {msg}")))?
        }
        Ok(r) => r,
    }
}

/// The server didn't accept the hash (or failed in a way a fresh hash might fix).
struct Stale(String);

async fn query_with(
    session: &Session,
    op: &str,
    hash: &str,
    variables: &Value,
) -> Result<Result<Value, CoreError>, Stale> {
    let body = json!({
        "variables": variables,
        "operationName": op,
        "extensions": { "persistedQuery": { "version": 1, "sha256Hash": hash } },
    });
    let token = match session.login5().auth_token().await {
        Ok(t) => t.access_token,
        Err(e) => return Ok(Err(e.into())),
    };
    let client_token = match session.spclient().client_token().await {
        Ok(t) => t,
        Err(e) => return Ok(Err(e.into())),
    };
    let req = Request::builder()
        .method(Method::POST)
        .uri(ENDPOINT)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header("client-token", client_token)
        .header("app-platform", "WebPlayer")
        .header(header::CONTENT_TYPE, "application/json;charset=UTF-8")
        .header(header::ACCEPT, "application/json")
        .header(header::USER_AGENT, BROWSER_UA)
        .body(Full::new(Bytes::from(body.to_string())));
    let req = match req {
        Ok(r) => r,
        Err(e) => return Ok(Err(CoreError::other(e))),
    };
    let (status, bytes) = match send(req).await {
        Ok(r) => r,
        Err(e) => return Ok(Err(e)),
    };
    let text = String::from_utf8_lossy(&bytes);
    if text.contains("PersistedQueryNotFound") || status == http::StatusCode::BAD_REQUEST {
        return Err(Stale(format!(
            "HTTP {status}: {}",
            text.chars().take(200).collect::<String>()
        )));
    }
    if !status.is_success() {
        return Ok(Err(CoreError::other(format!(
            "pathfinder {op}: HTTP {status}: {}",
            text.chars().take(200).collect::<String>()
        ))));
    }
    let mut v: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => return Ok(Err(CoreError::other(e))),
    };
    match v.get_mut("data").map(Value::take) {
        Some(data) if !data.is_null() => Ok(Ok(data)),
        _ => Ok(Err(CoreError::other(format!(
            "pathfinder {op}: no data: {}",
            text.chars().take(200).collect::<String>()
        )))),
    }
}

/// What the artist page takes from `queryArtistOverview` (all optional extras next to ARTIST_V4).
#[derive(Debug, Default)]
pub struct ArtistOverview {
    /// Total streams per top track, keyed by base62 track id.
    pub playcounts: HashMap<String, u64>,
    /// `visuals.avatarImage`, largest source.
    pub avatar_url: Option<String>,
    /// `headerImage` (wide banner), see [`header_source`]. None for many artists.
    pub header_image_url: Option<String>,
    /// `visuals.gallery` photos, largest source each, in Spotify's order.
    pub gallery_urls: Vec<String>,
    /// "Fans also like" (`relatedContent.relatedArtists`), in Spotify's order.
    pub related: Vec<ArtistInfo>,
    /// Whether the user follows the artist (`saved`). None when the field is missing.
    pub saved: Option<bool>,
    /// `profile.biography.text` (light HTML). ARTIST_V4 often has none where this does.
    pub biography: Option<String>,
    /// `stats`: monthly listeners, followers, top cities (the official app's "About").
    pub monthly_listeners: Option<u64>,
    pub followers: Option<u64>,
    pub top_cities: Vec<ArtistCity>,
}

/// One "Where people listen" row.
#[derive(uniffi::Record, Clone, Debug, PartialEq)]
pub struct ArtistCity {
    pub city: String,
    pub country: String,
    pub listeners: u64,
}

/// Spotify sends counts as numbers or strings.
fn count(v: Option<&Value>) -> Option<u64> {
    match v? {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
}

pub async fn artist_overview(session: &Session, artist_id: &str) -> Result<ArtistOverview, CoreError> {
    let data = query(
        session,
        "queryArtistOverview",
        json!({ "uri": format!("spotify:artist:{artist_id}"), "locale": "" }),
    )
    .await?;
    let o = parse_artist_overview(&data);
    log::debug!(
        "artist {artist_id} overview: {} play counts, avatar={}, header={}, {} gallery, {} related, saved={:?}, bio={}, monthly={:?}, followers={:?}, {} cities",
        o.playcounts.len(),
        o.avatar_url.is_some(),
        o.header_image_url.is_some(),
        o.gallery_urls.len(),
        o.related.len(),
        o.saved,
        o.biography.is_some(),
        o.monthly_listeners,
        o.followers,
        o.top_cities.len()
    );
    Ok(o)
}

fn parse_artist_overview(data: &Value) -> ArtistOverview {
    let Some(a) = data.get("artistUnion") else {
        let keys: Vec<&str> = data.as_object().map(|o| o.keys().map(String::as_str).collect()).unwrap_or_default();
        log::warn!("artist overview: no artistUnion in data (keys {keys:?})");
        return ArtistOverview::default();
    };
    let tops = a
        .pointer("/discography/topTracks/items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let playcounts: HashMap<String, u64> = tops
        .iter()
        .filter_map(|i| {
            let t = i.get("track")?;
            let id = t.get("uri")?.as_str()?.strip_prefix("spotify:track:")?.to_owned();
            Some((id, count(t.get("playcount"))?))
        })
        .collect();
    if playcounts.len() < tops.len() {
        log::debug!("artist overview: {} of {} top tracks without a play count", tops.len() - playcounts.len(), tops.len());
    }
    let related_items = a
        .pointer("/relatedContent/relatedArtists/items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let related: Vec<ArtistInfo> = related_items.iter().filter_map(artist).collect();
    if related.len() < related_items.len() {
        log::warn!(
            "artist overview: {} of {} related artists unparseable",
            related_items.len() - related.len(),
            related_items.len()
        );
    }
    let city_items = a
        .pointer("/stats/topCities/items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let top_cities: Vec<ArtistCity> = city_items
        .iter()
        .filter_map(|c| {
            Some(ArtistCity {
                city: c.get("city")?.as_str()?.to_owned(),
                country: c.get("country").and_then(Value::as_str).unwrap_or_default().to_owned(),
                listeners: count(c.get("numberOfListeners"))?,
            })
        })
        .collect();
    if top_cities.len() < city_items.len() {
        log::warn!(
            "artist overview: {} of {} top cities unparseable",
            city_items.len() - top_cities.len(),
            city_items.len()
        );
    }
    let biography = a
        .pointer("/profile/biography/text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    let gallery_items = a
        .pointer("/visuals/gallery/items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let gallery_urls: Vec<String> = gallery_items.iter().filter_map(|i| largest_source(i.get("sources"))).collect();
    if gallery_urls.len() < gallery_items.len() {
        log::debug!(
            "artist overview: {} of {} gallery photos without a source",
            gallery_items.len() - gallery_urls.len(),
            gallery_items.len()
        );
    }
    ArtistOverview {
        playcounts,
        avatar_url: largest_source(a.pointer("/visuals/avatarImage/sources")),
        header_image_url: header_source(a.pointer("/headerImage/data/sources")),
        gallery_urls,
        related,
        saved: a.get("saved").and_then(Value::as_bool),
        biography,
        monthly_listeners: count(a.pointer("/stats/monthlyListeners")),
        followers: count(a.pointer("/stats/followers")),
        top_cities,
    }
}

/// Albums, playlists and artists for a search query (`searchDesktop`, like the web player's
/// search page).
pub async fn search_catalog(session: &Session, query: &str, limit: u32) -> Result<CatalogSearch, CoreError> {
    let data = search_desktop(session, query, limit).await?;
    let r = parse_search(&data);
    log::debug!(
        "search '{query}': {} albums, {} playlists, {} artists",
        r.albums.len(),
        r.playlists.len(),
        r.artists.len()
    );
    Ok(r)
}

fn parse_search(data: &Value) -> CatalogSearch {
    // Only `data` of the expected typename parses; others (NotFound, restricted) are counted.
    fn parse<T>(data: &Value, kind: &str, path: &str, f: impl Fn(&Value) -> Option<T>) -> Vec<T> {
        let items = data.pointer(path).and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default();
        let out: Vec<T> = items.iter().filter_map(|i| i.get("data")).filter_map(f).collect();
        if out.len() < items.len() {
            log::debug!("search: skipped {} of {} {kind} results (unparseable)", items.len() - out.len(), items.len());
        }
        out
    }
    CatalogSearch {
        albums: parse(data, "album", "/searchV2/albumsV2/items", album),
        playlists: parse(data, "playlist", "/searchV2/playlists/items", |p| playlist(p).map(|(p, _)| p)),
        artists: parse(data, "artist", "/searchV2/artists/items", artist),
    }
}

/// Searches that find the personal "Made for you" playlists: Spotify only returns them through
/// search (not in the rootlist unless saved).
const MADE_FOR_YOU_SEARCHES: &[&str] =
    &["Your Top Songs", "On Repeat", "Discover Weekly", "Release Radar", "Daily Mix"];

/// Sort rank of a Spotify-owned playlist `format`; None = not a personal made-for-you playlist.
/// Order: On Repeat, Repeat Rewind, Wrapped "Your Top Songs <year>" (newest first), All-Time
/// Top Songs, Discover Weekly, Release Radar, Daily Mixes.
fn made_for_you_rank(format: &str) -> Option<(u8, i32)> {
    if let Some(rest) = format.strip_prefix("wrapped-") {
        let year: i32 = rest.split('-').next()?.parse().ok()?;
        return Some((2, -year));
    }
    match format {
        "on-repeat" => Some((0, 0)),
        "repeat-rewind" => Some((1, 0)),
        f if f.starts_with("all-time-top-songs") => Some((3, 0)),
        "discover-weekly" => Some((4, 0)),
        "release-radar" => Some((5, 0)),
        "daily-mix" => Some((6, 0)),
        _ => None,
    }
}

/// Spotify's personal playlists for the user ("Made for you"): On Repeat, Repeat Rewind, Wrapped
/// "Your Top Songs <year>", All-Time Top Songs, Discover Weekly, Release Radar, Daily Mixes.
/// Recognised by owner `spotify` + their `format`. Searches run in parallel; one failing is logged
/// and skipped, all failing is an error.
pub async fn made_for_you(session: &Session) -> Result<Vec<PlaylistInfo>, CoreError> {
    let mut set = tokio::task::JoinSet::new();
    for term in MADE_FOR_YOU_SEARCHES {
        let session = session.clone();
        set.spawn(async move { (*term, search_desktop(&session, term, 30).await) });
    }
    let mut results = Vec::new();
    let mut last_err = None;
    while let Some(joined) = set.join_next().await {
        let (term, r) = joined.map_err(CoreError::other)?;
        match r {
            Ok(data) => results.push(data),
            Err(e) => {
                log::warn!("made for you: search '{term}' failed: {e}");
                last_err = Some(e);
            }
        }
    }
    if results.is_empty() {
        return Err(last_err.unwrap_or_else(|| CoreError::other("made for you: no searches ran")));
    }
    let found = pick_made_for_you(&results);
    log::debug!("made for you: {} playlists", found.len());
    Ok(found)
}

fn pick_made_for_you(results: &[Value]) -> Vec<PlaylistInfo> {
    let mut found: Vec<((u8, i32), PlaylistInfo)> = results
        .iter()
        .filter_map(|data| data.pointer("/searchV2/playlists/items").and_then(Value::as_array))
        .flatten()
        .filter_map(|i| i.get("data"))
        .filter_map(playlist)
        .filter(|(p, _)| p.owner == "spotify")
        .filter_map(|(p, format)| Some((made_for_you_rank(&format)?, p)))
        .collect();
    // Daily Mix 1..6 by name within their rank.
    found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.name.cmp(&b.1.name)));
    let mut seen = std::collections::HashSet::new();
    found.retain(|(_, p)| seen.insert(p.id.clone()));
    found.into_iter().map(|(_, p)| p).collect()
}

async fn search_desktop(session: &Session, term: &str, limit: u32) -> Result<Value, CoreError> {
    query(
        session,
        "searchDesktop",
        json!({
            "searchTerm": term,
            "offset": 0,
            "limit": limit,
            "numberOfTopResults": 5,
            "includeAudiobooks": false,
            "includeArtistHasConcertsField": false,
            "includePreReleases": false,
            "includeLocalConcertsField": false,
            "includeAuthors": false,
        }),
    )
    .await
}

fn largest_source(sources: Option<&Value>) -> Option<String> {
    sources?
        .as_array()?
        .iter()
        .max_by_key(|s| s.get("width").and_then(Value::as_u64).unwrap_or(0))?
        .get("url")?
        .as_str()
        .map(str::to_owned)
}

/// Header banner source: the widest one up to 2000 px (Spotify also offers ~2660 px, too big for a
/// phone), else the smallest. Sources carry `maxWidth`, not `width`.
fn header_source(sources: Option<&Value>) -> Option<String> {
    const MAX_WIDTH: u64 = 2000;
    let with_width: Vec<(u64, &str)> = sources?
        .as_array()?
        .iter()
        .filter_map(|s| Some((s.get("maxWidth").and_then(Value::as_u64).unwrap_or(0), s.get("url")?.as_str()?)))
        .collect();
    let fitting = with_width.iter().filter(|(w, _)| *w <= MAX_WIDTH).max_by_key(|(w, _)| *w);
    let (width, url) = fitting.or_else(|| with_width.iter().min_by_key(|(w, _)| *w))?;
    log::debug!("artist header: {width} px source of {} ({url})", with_width.len());
    Some((*url).to_owned())
}

/// Artist object as in search results and relatedArtists: uri, profile.name, visuals.avatarImage.
fn artist(a: &Value) -> Option<ArtistInfo> {
    Some(ArtistInfo {
        id: a.get("uri")?.as_str()?.strip_prefix("spotify:artist:")?.to_owned(),
        name: a.pointer("/profile/name")?.as_str()?.to_owned(),
        image_url: largest_source(a.pointer("/visuals/avatarImage/sources")),
    })
}

fn album(a: &Value) -> Option<AlbumInfo> {
    let id = a.get("uri")?.as_str()?.strip_prefix("spotify:album:")?.to_owned();
    let artist_refs: Vec<ArtistRef> = a
        .pointer("/artists/items")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|x| {
                    Some(ArtistRef {
                        id: x.get("uri")?.as_str()?.strip_prefix("spotify:artist:")?.to_owned(),
                        name: x.pointer("/profile/name")?.as_str()?.to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(AlbumInfo {
        id,
        name: a.get("name")?.as_str()?.to_owned(),
        artists: artist_refs.iter().map(|r| r.name.as_str()).collect::<Vec<_>>().join(", "),
        image_url: largest_source(a.pointer("/coverArt/sources")),
        artist_refs,
        year: a.pointer("/date/year").and_then(Value::as_i64).map(|y| y as i32),
        album_type: a.get("type").and_then(Value::as_str).unwrap_or("").to_lowercase(),
        release_date: None,
    })
}

/// Playlist + its `format` ("wrapped-2025-top100", usually empty).
fn playlist(p: &Value) -> Option<(PlaylistInfo, String)> {
    let id = p.get("uri")?.as_str()?.strip_prefix("spotify:playlist:")?.to_owned();
    let info = PlaylistInfo {
        id,
        name: p.get("name")?.as_str()?.to_owned(),
        owner: p.pointer("/ownerV2/data/username").and_then(Value::as_str).unwrap_or("").to_owned(),
        owner_name: p.pointer("/ownerV2/data/name").and_then(Value::as_str).unwrap_or("").to_owned(),
        image_url: largest_source(p.pointer("/images/items/0/sources")),
        length: 0,
        collaborative: false,
    };
    Some((info, p.get("format").and_then(Value::as_str).unwrap_or("").to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn made_for_you_order() {
        let item = |id: &str, name: &str, owner: &str, format: &str| {
            json!({"data": {"uri": format!("spotify:playlist:{id}"), "name": name, "format": format,
                "ownerV2": {"data": {"username": owner}}}})
        };
        let a = json!({"searchV2": {"playlists": {"items": [
            item("w24", "Your Top Songs 2024", "spotify", "wrapped-2024-top100"),
            item("w25", "Your Top Songs 2025", "spotify", "wrapped-2025-top100"),
            item("fake", "On Repeat", "someone", "on-repeat"),
            item("ed", "Hot Hits NL", "spotify", "format-shows-shuffle"),
        ]}}});
        let b = json!({"searchV2": {"playlists": {"items": [
            item("dm2", "Daily Mix 2", "spotify", "daily-mix"),
            item("dm1", "Daily Mix 1", "spotify", "daily-mix"),
            item("or", "On Repeat", "spotify", "on-repeat"),
            item("w25", "Your Top Songs 2025", "spotify", "wrapped-2025-top100"),
        ]}}});
        let ids: Vec<String> = pick_made_for_you(&[a, b]).into_iter().map(|p| p.id).collect();
        assert_eq!(ids, ["or", "w25", "w24", "dm1", "dm2"]);
    }

    // Trimmed real responses (2026-11-30), personal fields removed.
    const OVERVIEW: &str = include_str!("../testdata/artist_overview.json");
    const SEARCH: &str = include_str!("../testdata/search_desktop.json");

    #[test]
    fn overview() {
        let o = parse_artist_overview(&serde_json::from_str(OVERVIEW).unwrap());
        assert_eq!(o.saved, Some(false));
        assert_eq!(
            o.avatar_url.as_deref(),
            Some("https://i.scdn.co/image/ab6761610000e5eb2cb57b092374b2f975ee9adc")
        );
        // Widest header source up to 2000 px (1920 over 1494 and 2660).
        assert_eq!(
            o.header_image_url.as_deref(),
            Some("https://i2o.scdn.co/image/ab676186000016675e60ca37c630edc8c1609d60")
        );
        // The third gallery item has no sources: skipped.
        assert_eq!(
            o.gallery_urls,
            [
                "https://i.scdn.co/image/ab6761670000ecd45a8b964c6ed8574dd22db0f4",
                "https://i.scdn.co/image/ab6761670000ecd46bd752009a6cfecd33604146"
            ]
        );
        assert_eq!(o.playcounts.len(), 2);
        assert!(o.playcounts["5lRzWDEe7UuedU2QPsFg0K"] > 0);
        // The third related entry has no uri: skipped (and logged).
        assert_eq!(o.related.len(), 2);
        assert_eq!(o.related[0].id, "4LG4Bs1Gadht7TCrMytQUO");
        assert_eq!(o.related[0].name, "The Shins");
        assert!(o.related[0].image_url.as_deref().unwrap().contains("e5eb"));
        assert!(o.biography.as_deref().unwrap().starts_with("Band of Horses"));
        assert_eq!(o.monthly_listeners, Some(3_200_000));
        assert_eq!(o.followers, Some(1_100_000));
        // The second city has no listener count: skipped (and logged).
        assert_eq!(o.top_cities, vec![ArtistCity { city: "Seattle".into(), country: "US".into(), listeners: 90_000 }]);
    }

    #[test]
    fn overview_without_artist() {
        let o = parse_artist_overview(&json!({ "artistUnion": null }));
        assert!(o.related.is_empty() && o.avatar_url.is_none() && o.saved.is_none());
        assert!(o.biography.is_none() && o.monthly_listeners.is_none() && o.top_cities.is_empty());
        assert!(o.header_image_url.is_none() && o.gallery_urls.is_empty());
    }

    #[test]
    fn header_source_pick() {
        let src = |w: u64, u: &str| json!({ "url": u, "maxWidth": w, "maxHeight": w / 2 });
        // headerImage: null
        assert_eq!(header_source(None), None);
        assert_eq!(header_source(Some(&Value::Null)), None);
        assert_eq!(header_source(Some(&json!([src(1494, "a"), src(2000, "b"), src(2660, "c")]))).as_deref(), Some("b"));
        // All too wide: smallest.
        assert_eq!(header_source(Some(&json!([src(3000, "a"), src(2660, "b")]))).as_deref(), Some("b"));
    }

    #[test]
    fn search() {
        let r = parse_search(&serde_json::from_str(SEARCH).unwrap());
        assert_eq!(r.albums.len(), 1);
        assert_eq!(r.playlists.len(), 1);
        // NotFound wrapper skipped.
        assert_eq!(r.artists.len(), 2);
        assert_eq!(
            r.artists[0],
            ArtistInfo {
                id: "0OdUWJ0sBjDrqHygGUXeCF".into(),
                name: "Band of Horses".into(),
                image_url: Some("https://i.scdn.co/image/ab6761610000e5eb2cb57b092374b2f975ee9adc".into()),
            }
        );
    }
}

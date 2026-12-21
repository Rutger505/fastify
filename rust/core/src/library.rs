//! Library, playlists and search through Spotify's internal APIs (spclient) on the librespot
//! session. The public Web API answers 429 for tokens of the desktop client id, so nothing here
//! touches api.spotify.com.

use std::collections::{HashMap, HashSet};

use http::{HeaderMap, HeaderValue, Method, header};
use librespot_core::{Session, SpotifyId};
use librespot_protocol::autoplay_context_request::AutoplayContextRequest;
use librespot_protocol::extended_metadata::{BatchedEntityRequest, EntityRequest, ExtensionQuery};
use librespot_protocol::extension_kind::ExtensionKind;
use librespot_protocol::metadata;
use librespot_protocol::playlist4_external::SelectedListContent;
use protobuf::{EnumOrUnknown, Message};

use crate::CoreError;

#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ArtistRef {
    pub id: String,
    pub name: String,
}

/// An artist as a tile: search results, "Fans also like".
#[derive(uniffi::Record, Clone, Debug, PartialEq)]
pub struct ArtistInfo {
    pub id: String,
    pub name: String,
    pub image_url: Option<String>,
}

/// Serialised in history, queue and snapshot files: Kotlin's camelCase, also reading the
/// snake_case fastui used to write.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TrackInfo {
    pub id: String,
    pub title: String,
    pub artists: String,
    pub album: String,
    #[serde(default, alias = "image_url")]
    pub image_url: Option<String>,
    #[serde(alias = "duration_ms")]
    pub duration_ms: u64,
    /// Artists with ids, for "Go to artist". Same order as `artists`.
    #[serde(default, alias = "artist_refs")]
    pub artist_refs: Vec<ArtistRef>,
    #[serde(default, alias = "album_id")]
    pub album_id: Option<String>,
}

#[derive(uniffi::Record, Clone)]
pub struct PlaylistInfo {
    pub id: String,
    pub name: String,
    /// Owner's username (decides editability).
    pub owner: String,
    /// Owner's display name (profile nickname) when known, else empty: show `owner`.
    pub owner_name: String,
    pub image_url: Option<String>,
    pub length: u32,
    /// Collaborative flag (rootlist only; false when unknown, e.g. search).
    pub collaborative: bool,
}

#[derive(uniffi::Record, Clone)]
pub struct AlbumInfo {
    pub id: String,
    pub name: String,
    pub artists: String,
    pub image_url: Option<String>,
    pub artist_refs: Vec<ArtistRef>,
    pub year: Option<i32>,
    /// "album", "single", "ep", "compilation" (lowercase), empty when unknown.
    pub album_type: String,
    /// "YYYY-MM-DD" (month/day 01 when unknown), for sorting new releases.
    pub release_date: Option<String>,
}

/// A playlist or album the user played, on any device (recently-played service).
#[derive(uniffi::Record, Clone, Debug, PartialEq)]
pub struct PlayedContext {
    /// "playlist", "album", "artist" or "liked".
    pub kind: String,
    pub id: String,
    /// Unix time in ms.
    pub last_played_ms: i64,
}

const IMAGE_BASE: &str = "https://i.scdn.co/image/";
const METADATA_BATCH: usize = 100;
const ROOTLIST_PAGE: usize = 500;
/// Recently played tracks sent with an autoplay request (Spotify sends about this many).
const AUTOPLAY_RECENT: usize = 50;

pub(crate) fn image_url(file_id: &[u8]) -> Option<String> {
    (!file_id.is_empty()).then(|| format!("{IMAGE_BASE}{}", hex::encode(file_id)))
}

/// Prefer LARGE (640px), then the widest image.
pub(crate) fn best_image(images: &[metadata::Image]) -> Option<String> {
    let large = images
        .iter()
        .find(|i| i.size.map(|s| s.value()) == Some(metadata::image::Size::LARGE as i32));
    large
        .or_else(|| images.iter().max_by_key(|i| i.width.unwrap_or(0)))
        .and_then(|i| image_url(i.file_id()))
}

fn album_image(album: &metadata::Album) -> Option<String> {
    best_image(&album.cover_group.image).or_else(|| best_image(&album.cover))
}

pub(crate) fn artist_refs(artists: &[metadata::Artist]) -> Vec<ArtistRef> {
    artists
        .iter()
        .filter_map(|a| {
            Some(ArtistRef {
                id: base62(a.gid())?,
                name: a.name().to_owned(),
            })
        })
        .collect()
}

fn album_type(album: &metadata::Album) -> String {
    use metadata::album::Type;
    match album.type_.and_then(|t| t.enum_value().ok()) {
        Some(Type::ALBUM) => "album",
        Some(Type::SINGLE) => "single",
        Some(Type::EP) => "ep",
        Some(Type::COMPILATION) => "compilation",
        _ => "",
    }
    .to_owned()
}

pub(crate) fn album_info(id: String, a: &metadata::Album) -> AlbumInfo {
    AlbumInfo {
        id,
        name: a.name().to_owned(),
        artists: artist_names(&a.artist),
        image_url: album_image(a),
        artist_refs: artist_refs(&a.artist),
        year: a.date.as_ref().map(|d| d.year()).filter(|y| *y > 0),
        album_type: album_type(a),
        release_date: a.date.as_ref().filter(|d| d.year() > 0).map(|d| {
            format!(
                "{:04}-{:02}-{:02}",
                d.year(),
                d.month().max(1),
                d.day().max(1)
            )
        }),
    }
}

fn artist_names(artists: &[metadata::Artist]) -> String {
    artists
        .iter()
        .map(|a| a.name())
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn base62(gid: &[u8]) -> Option<String> {
    SpotifyId::from_raw(gid).ok()?.to_base62().ok()
}

pub(crate) fn id_from_uri<'a>(uri: &'a str, kind: &str) -> Option<&'a str> {
    let rest = uri
        .strip_prefix("spotify:")?
        .strip_prefix(kind)?
        .strip_prefix(':')?;
    (!rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric())).then_some(rest)
}

pub(crate) fn parse_id(id: &str) -> Result<SpotifyId, CoreError> {
    SpotifyId::from_base62(id).map_err(|_| CoreError::NotFound {
        msg: format!("invalid id {id}"),
    })
}

/// Batched extended metadata; returns raw protobuf payloads keyed by entity uri.
pub(crate) async fn extended(
    session: &Session,
    uris: &[String],
    kind: ExtensionKind,
) -> Result<HashMap<String, Vec<u8>>, CoreError> {
    let mut out = HashMap::new();
    for chunk in uris.chunks(METADATA_BATCH) {
        let req = BatchedEntityRequest {
            entity_request: chunk
                .iter()
                .map(|uri| EntityRequest {
                    entity_uri: uri.clone(),
                    query: vec![ExtensionQuery {
                        extension_kind: EnumOrUnknown::new(kind),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let res = session.spclient().get_extended_metadata(req).await?;
        for array in res.extended_metadata {
            for data in array.extension_data {
                if let Some(any) = data.extension_data.into_option() {
                    if !any.value.is_empty() {
                        out.insert(data.entity_uri, any.value);
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Track ids -> rows, in the given order. Unknown/unavailable tracks are dropped.
pub async fn hydrate_tracks(
    session: &Session,
    ids: &[String],
) -> Result<Vec<TrackInfo>, CoreError> {
    let uris: Vec<String> = ids.iter().map(|id| format!("spotify:track:{id}")).collect();
    let data = extended(session, &uris, ExtensionKind::TRACK_V4).await?;
    let mut out = Vec::with_capacity(ids.len());
    for (id, uri) in ids.iter().zip(&uris) {
        let Some(bytes) = data.get(uri) else { continue };
        let Ok(t) = metadata::Track::parse_from_bytes(bytes) else {
            continue;
        };
        out.push(TrackInfo {
            id: id.clone(),
            title: t.name().to_owned(),
            artists: artist_names(&t.artist),
            album: t.album.name().to_owned(),
            image_url: album_image(&t.album),
            duration_ms: t.duration().max(0) as u64,
            artist_refs: artist_refs(&t.artist),
            album_id: base62(t.album.gid()),
        });
    }
    log::debug!("hydrated {}/{} tracks", out.len(), ids.len());
    Ok(out)
}

pub(crate) async fn hydrate_albums(
    session: &Session,
    ids: &[String],
) -> Result<Vec<AlbumInfo>, CoreError> {
    let uris: Vec<String> = ids.iter().map(|id| format!("spotify:album:{id}")).collect();
    let data = extended(session, &uris, ExtensionKind::ALBUM_V4).await?;
    Ok(ids
        .iter()
        .zip(&uris)
        .filter_map(|(id, uri)| {
            let a = metadata::Album::parse_from_bytes(data.get(uri)?).ok()?;
            Some(album_info(id.clone(), &a))
        })
        .collect())
}

fn playlist_image(
    attrs: &librespot_protocol::playlist4_external::ListAttributes,
) -> Option<String> {
    let sized = |name: &str| {
        attrs
            .picture_size
            .iter()
            .find(|p| p.target_name() == name)
            .map(|p| p.url().to_owned())
            .filter(|u| !u.is_empty())
    };
    sized("default")
        .or_else(|| sized("large"))
        .or_else(|| {
            attrs
                .picture_size
                .iter()
                .map(|p| p.url().to_owned())
                .find(|u| !u.is_empty())
        })
        .or_else(|| image_url(attrs.picture()))
}

pub async fn rootlist(session: &Session) -> Result<Vec<PlaylistInfo>, CoreError> {
    let mut out = Vec::new();
    let mut from = 0;
    loop {
        let bytes = session
            .spclient()
            .get_rootlist(from, Some(ROOTLIST_PAGE))
            .await?;
        let list = SelectedListContent::parse_from_bytes(&bytes).map_err(CoreError::other)?;
        let contents = list.contents.get_or_default();
        let n = contents.items.len();
        for (i, item) in contents.items.iter().enumerate() {
            // Folders show up as spotify:start-group / end-group markers: flatten them.
            let Some(id) = id_from_uri(item.uri(), "playlist") else {
                continue;
            };
            let meta = contents.meta_items.get(i);
            let attrs = meta.and_then(|m| m.attributes.as_ref());
            out.push(PlaylistInfo {
                id: id.to_owned(),
                name: attrs.map(|a| a.name().to_owned()).unwrap_or_default(),
                owner: meta
                    .map(|m| m.owner_username().to_owned())
                    .unwrap_or_default(),
                owner_name: String::new(),
                image_url: attrs.and_then(playlist_image),
                length: meta.map(|m| m.length().max(0) as u32).unwrap_or(0),
                collaborative: attrs.is_some_and(|a| a.collaborative()),
            });
        }
        if !contents.truncated() || n == 0 {
            break;
        }
        from += n;
    }
    log::debug!("rootlist: {} playlists", out.len());
    let owners: HashSet<&str> = out.iter().map(|p| p.owner.as_str()).collect();
    let names = display_names(session, owners.into_iter()).await;
    for p in &mut out {
        if let Some(name) = names.get(&p.owner) {
            p.owner_name = name.clone();
        }
    }
    Ok(out)
}

/// Display names fetched this process, by username.
fn display_name_cache() -> &'static std::sync::Mutex<HashMap<String, String>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, String>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// `name` from a user-profile-view response; None when missing or empty.
fn profile_display_name(json: &[u8]) -> Option<String> {
    let v: serde_json::Value = serde_json::from_slice(json).ok()?;
    let name = v.get("name")?.as_str()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// Display names (profile nickname) for usernames, fetched in parallel and cached for the
/// process. Failures are logged and left out (callers fall back to the username), and retried
/// on the next call.
pub async fn display_names<'a>(
    session: &Session,
    usernames: impl Iterator<Item = &'a str>,
) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let mut set = tokio::task::JoinSet::new();
    for user in usernames.filter(|u| !u.is_empty()) {
        if let Some(name) = display_name_cache().lock().unwrap().get(user) {
            out.insert(user.to_owned(), name.clone());
            continue;
        }
        let (session, user) = (session.clone(), user.to_owned());
        set.spawn(async move {
            let r = session
                .spclient()
                .get_user_profile(&user, Some(0), Some(0))
                .await;
            (user, r)
        });
    }
    let (mut fetched, mut failed) = (0, 0);
    while let Some(joined) = set.join_next().await {
        let (user, r) = match joined {
            Ok(v) => v,
            Err(e) => {
                log::warn!("display name task: {e}");
                failed += 1;
                continue;
            }
        };
        match r.map(|b| profile_display_name(&b)) {
            Ok(Some(name)) => {
                log::debug!("display name {user} -> {name}");
                display_name_cache()
                    .lock()
                    .unwrap()
                    .insert(user.clone(), name.clone());
                out.insert(user, name);
                fetched += 1;
            }
            Ok(None) => {
                log::warn!("display name of {user}: profile has no name");
                failed += 1;
            }
            Err(e) => {
                log::warn!("display name of {user}: {e}");
                failed += 1;
            }
        }
    }
    if fetched + failed > 0 {
        log::info!("display names: fetched {fetched}, failed {failed}");
    }
    out
}

pub async fn playlist_tracks(session: &Session, id: &str) -> Result<Vec<TrackInfo>, CoreError> {
    let ids = playlist_ids(session, id).await?;
    hydrate_tracks(session, &ids).await
}

/// Album artwork for a playlist's first four tracks, in playlist order.
pub async fn playlist_cover_tracks(
    session: &Session,
    id: &str,
) -> Result<Vec<TrackInfo>, CoreError> {
    let ids = playlist_ids(session, id).await?;
    hydrate_tracks(session, &ids.into_iter().take(4).collect::<Vec<_>>()).await
}

async fn playlist_ids(session: &Session, id: &str) -> Result<Vec<String>, CoreError> {
    let bytes = session.spclient().get_playlist(&parse_id(id)?).await?;
    let list = SelectedListContent::parse_from_bytes(&bytes).map_err(CoreError::other)?;
    Ok(list
        .contents
        .items
        .iter()
        .filter_map(|i| id_from_uri(i.uri(), "track").map(str::to_owned))
        .collect())
}

pub async fn album_tracks(session: &Session, id: &str) -> Result<Vec<TrackInfo>, CoreError> {
    let ids = album_ids(session, id).await?;
    hydrate_tracks(session, &ids).await
}

async fn album_ids(session: &Session, id: &str) -> Result<Vec<String>, CoreError> {
    let uri = format!(
        "spotify:album:{}",
        parse_id(id)?.to_base62().map_err(CoreError::from)?
    );
    let data = extended(session, std::slice::from_ref(&uri), ExtensionKind::ALBUM_V4).await?;
    let bytes = data.get(&uri).ok_or_else(|| CoreError::NotFound {
        msg: format!("album {id}"),
    })?;
    let album = metadata::Album::parse_from_bytes(bytes).map_err(CoreError::other)?;
    Ok(album
        .disc
        .iter()
        .flat_map(|d| d.track.iter())
        .filter_map(|t| base62(t.gid()))
        .collect())
}

/// Track ids of a Connect context (spotify:playlist:..., album, collection, artist, ...), in
/// context order. Playlists, albums and liked songs use the same calls as the library screens;
/// anything else goes through context-resolve, following next pages.
pub(crate) async fn context_track_ids(session: &Session, uri: &str) -> Result<Vec<String>, CoreError> {
    if let Some(id) = id_from_uri(uri, "playlist") {
        return playlist_ids(session, id).await;
    }
    if let Some(id) = id_from_uri(uri, "album") {
        return album_ids(session, id).await;
    }
    if uri.ends_with(":collection") || uri == "spotify:collection:tracks" {
        return Ok(collection(session)
            .await?
            .iter()
            .filter_map(|u| id_from_uri(u, "track").map(str::to_owned))
            .collect());
    }
    if let Some(id) = id_from_uri(uri, "track") {
        return Ok(vec![id.to_owned()]);
    }
    let ctx = session.spclient().get_context(uri).await?;
    let mut ids = Vec::new();
    // Pages come inline, as a page_url (lazy) or chained by next_page_url. Cap the fetches: the
    // queue doesn't need thousands of tracks from an artist radio.
    let mut fetches = 0;
    for page in &ctx.pages {
        let mut url = if page.tracks.is_empty() { page.page_url() } else { page.next_page_url() }.to_owned();
        page_track_ids(&page.tracks, &mut ids);
        while !url.is_empty() && fetches < 20 {
            fetches += 1;
            let bytes = session.spclient().get_next_page(&url).await?;
            let next: librespot_protocol::context_page::ContextPage =
                protobuf_json_mapping::parse_from_str(&String::from_utf8_lossy(&bytes))
                    .map_err(CoreError::other)?;
            page_track_ids(&next.tracks, &mut ids);
            url = next.next_page_url().to_owned();
        }
    }
    Ok(ids)
}

pub(crate) fn page_track_ids(tracks: &[librespot_protocol::context_track::ContextTrack], out: &mut Vec<String>) {
    out.extend(tracks.iter().filter_map(context_track_id));
}

/// Track id of a context track. The desktop client sends autoplay tracks (and their context
/// pages) with uri "": then the id is in requested_uri / gid. Non-tracks (episodes): None.
pub(crate) fn context_track_id(t: &librespot_protocol::context_track::ContextTrack) -> Option<String> {
    let clean = |u: &str| u.split('?').next().unwrap_or("").to_owned();
    let uri = clean(t.uri());
    if !uri.is_empty() {
        return id_from_uri(&uri, "track").map(str::to_owned);
    }
    if let Some(req) = t.metadata.get("requested_uri").map(|u| clean(u)).filter(|u| !u.is_empty()) {
        return id_from_uri(&req, "track").map(str::to_owned);
    }
    base62(t.gid()).filter(|_| t.gid().len() == 16)
}

/// Liked songs and saved albums share the "collection" set. The server's page order is not
/// chronological, so items are sorted by `added_at`, most recently added first.
async fn collection(session: &Session) -> Result<Vec<String>, CoreError> {
    collection_set(session, "collection").await
}

/// Any collection2 set: "collection" (liked songs + saved albums), "artist" (followed artists).
pub(crate) async fn collection_set(session: &Session, set: &str) -> Result<Vec<String>, CoreError> {
    let username = session.username();
    let mut uris = Vec::new();
    let mut token = String::new();
    for _ in 0..200 {
        let body = encode_page_request(&username, set, &token, 300);
        let mut headers = HeaderMap::new();
        let ct = HeaderValue::from_static("application/vnd.collection-v2.spotify.proto");
        headers.insert(header::CONTENT_TYPE, ct.clone());
        headers.insert(header::ACCEPT, ct);
        let res = session
            .spclient()
            .request(
                &Method::POST,
                "/collection/v2/paging",
                Some(headers),
                Some(&body),
            )
            .await?;
        let (items, next) = decode_page_response(&res).map_err(CoreError::other)?;
        uris.extend(items);
        if next.is_empty() {
            break;
        }
        token = next;
    }
    log::debug!("collection {set}: {} items", uris.len());
    // Stable sort: items with equal timestamps keep the server order.
    uris.sort_by(|a, b| b.added_at.cmp(&a.added_at));
    Ok(uris.into_iter().map(|i| i.uri).collect())
}

pub async fn liked_tracks(session: &Session) -> Result<Vec<TrackInfo>, CoreError> {
    let ids: Vec<String> = match collection(session).await {
        Ok(uris) => uris
            .iter()
            .filter_map(|u| id_from_uri(u, "track").map(str::to_owned))
            .collect(),
        Err(e) => {
            log::warn!("collection paging failed ({e}), falling back to context-resolve");
            let ctx = session
                .spclient()
                .get_context(&format!("spotify:user:{}:collection", session.username()))
                .await?;
            ctx.pages
                .iter()
                .flat_map(|p| p.tracks.iter())
                .filter_map(|t| id_from_uri(t.uri(), "track").map(str::to_owned))
                .collect()
        }
    };
    hydrate_tracks(session, &ids).await
}

pub async fn saved_albums(session: &Session) -> Result<Vec<AlbumInfo>, CoreError> {
    let uris = collection(session).await?;
    let ids: Vec<String> = uris
        .iter()
        .filter_map(|u| id_from_uri(u, "album").map(str::to_owned))
        .collect();
    hydrate_albums(session, &ids).await
}

/// Contexts the recently-played service returns (its maximum).
const RECENTLY_PLAYED_LIMIT: u32 = 50;

/// Playlists, albums, artists and Liked Songs played on any device, most recent first. Other
/// contexts the service lists (shows, stations, …) are left out.
pub async fn recently_played(session: &Session) -> Result<Vec<PlayedContext>, CoreError> {
    let path = format!(
        "/recently-played/v3/user/{}/recently-played?format=json&offset=0&limit={RECENTLY_PLAYED_LIMIT}&filter=default",
        session.username()
    );
    let body = session
        .spclient()
        .request(&Method::GET, &path, None, None)
        .await?;
    let out = parse_recently_played(&body)?;
    log::debug!("recently played: {} playlists/albums/artists/liked", out.len());
    Ok(out)
}

fn parse_recently_played(json: &[u8]) -> Result<Vec<PlayedContext>, CoreError> {
    let v: serde_json::Value = serde_json::from_slice(json).map_err(CoreError::other)?;
    let items = v
        .get("playContexts")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| CoreError::other("recently-played: no playContexts in response"))?;
    Ok(items
        .iter()
        .filter_map(|i| {
            let uri = i.get("uri")?.as_str()?;
            let at = i.get("lastPlayedTime")?.as_i64()?;
            // Liked Songs: same kind/id as the app's Collection.Liked cache key ("liked_liked").
            if uri.ends_with(":collection") || uri == "spotify:collection:tracks" {
                return Some(PlayedContext { kind: "liked".into(), id: "liked".into(), last_played_ms: at });
            }
            ["playlist", "album", "artist"].into_iter().find_map(|kind| {
                Some(PlayedContext {
                    kind: kind.to_owned(),
                    id: id_from_uri(uri, kind)?.to_owned(),
                    last_played_ms: at,
                })
            })
        })
        .collect())
}

/// Headers of playlists outside the rootlist (name, owner + display name, cover, length), fetched
/// in parallel. Failures are logged and left out.
pub async fn playlist_infos(session: &Session, ids: &[String]) -> Vec<PlaylistInfo> {
    let mut set = tokio::task::JoinSet::new();
    for (i, id) in ids.iter().enumerate() {
        let (session, id) = (session.clone(), id.clone());
        set.spawn(async move { (i, id.clone(), playlist_info(&session, &id).await) });
    }
    let mut found = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined {
            Ok((i, _, Ok(p))) => found.push((i, p)),
            Ok((_, id, Err(e))) => log::warn!("playlist header {id} failed: {e}"),
            Err(e) => log::warn!("playlist header task failed: {e}"),
        }
    }
    found.sort_by_key(|(i, _)| *i);
    let mut out: Vec<PlaylistInfo> = found.into_iter().map(|(_, p)| p).collect();
    let owners: HashSet<String> = out.iter().map(|p| p.owner.clone()).collect();
    let names = display_names(session, owners.iter().map(String::as_str)).await;
    for p in &mut out {
        if let Some(name) = names.get(&p.owner) {
            p.owner_name = name.clone();
        }
    }
    out
}

async fn playlist_info(session: &Session, id: &str) -> Result<PlaylistInfo, CoreError> {
    let bytes = session.spclient().get_playlist(&parse_id(id)?).await?;
    let list = SelectedListContent::parse_from_bytes(&bytes).map_err(CoreError::other)?;
    let attrs = list.attributes.get_or_default();
    Ok(PlaylistInfo {
        id: id.to_owned(),
        name: attrs.name().to_owned(),
        owner: list.owner_username().to_owned(),
        owner_name: String::new(),
        image_url: playlist_image(attrs),
        length: list.length().max(0) as u32,
        collaborative: attrs.collaborative(),
    })
}

/// Catalog search through context-resolve. Tracks only (that's all this endpoint returns).
pub async fn search_tracks(session: &Session, query: &str) -> Result<Vec<TrackInfo>, CoreError> {
    let q = query
        .split_whitespace()
        .map(percent_encode)
        .collect::<Vec<_>>()
        .join("+");
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let ctx = session
        .spclient()
        .get_context(&format!("spotify:search:{q}"))
        .await?;
    let ids: Vec<String> = ctx
        .pages
        .iter()
        .flat_map(|p| p.tracks.iter())
        .filter_map(|t| {
            id_from_uri(t.uri().split('?').next().unwrap_or(""), "track").map(str::to_owned)
        })
        .take(50)
        .collect();
    log::debug!("search '{query}': {} track ids", ids.len());
    hydrate_tracks(session, &ids).await
}

/// Autoplay recommendations, the way the Spotify clients do it: `POST /context-resolve/v1/autoplay`
/// with the finished context and the recently played tracks. Returns playable tracks that are
/// not in `recent_ids`. Pages without tracks are resolved through their `page_url`.
pub async fn autoplay(
    session: &Session,
    context_uri: &str,
    recent_ids: &[String],
) -> Result<Vec<TrackInfo>, CoreError> {
    let mut req = AutoplayContextRequest::new();
    req.set_context_uri(context_uri.to_owned());
    let skip = recent_ids.len().saturating_sub(AUTOPLAY_RECENT);
    req.recent_track_uri = recent_ids[skip..]
        .iter()
        .map(|id| format!("spotify:track:{id}"))
        .collect();
    let ctx = session.spclient().get_autoplay_context(&req).await?;

    let mut uris: Vec<String> = Vec::new();
    for page in &ctx.pages {
        if !page.tracks.is_empty() {
            uris.extend(page.tracks.iter().map(|t| t.uri().to_owned()));
        } else if !page.page_url().is_empty() {
            let body = session.spclient().get_next_page(page.page_url()).await?;
            let json: serde_json::Value = serde_json::from_slice(&body).map_err(|e| {
                CoreError::Other { msg: format!("autoplay page {}: {e}", page.page_url()) }
            })?;
            collect_track_uris(&json, &mut uris);
        }
    }

    let mut seen: HashSet<&str> = recent_ids.iter().map(String::as_str).collect();
    let mut ids: Vec<String> = Vec::new();
    for uri in &uris {
        let Some(id) = id_from_uri(uri.split('?').next().unwrap_or(""), "track") else {
            continue;
        };
        if seen.insert(id) {
            ids.push(id.to_owned());
        }
    }
    log::debug!(
        "autoplay {context_uri}: {} pages, {} uris, {} new tracks",
        ctx.pages.len(),
        uris.len(),
        ids.len()
    );
    hydrate_tracks(session, &ids).await
}

/// All `tracks[].uri` values in a context(-page) JSON document.
fn collect_track_uris(v: &serde_json::Value, out: &mut Vec<String>) {
    match v {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::Array(tracks)) = map.get("tracks") {
                for t in tracks {
                    if let Some(uri) = t.get("uri").and_then(|u| u.as_str()) {
                        out.push(uri.to_owned());
                    }
                }
            }
            for (k, child) in map {
                if k != "tracks" {
                    collect_track_uris(child, out);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter().for_each(|i| collect_track_uris(i, out)),
        _ => {}
    }
}

pub(crate) fn percent_encode(word: &str) -> String {
    let mut s = String::new();
    for b in word.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            s.push(b as char);
        } else {
            s.push_str(&format!("%{b:02X}"));
        }
    }
    s
}

// ---- collection2v2 wire format (not compiled by librespot-protocol) ----

pub(crate) fn put_varint(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push((v as u8) | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

pub(crate) fn put_str(buf: &mut Vec<u8>, field: u32, s: &str) {
    if s.is_empty() {
        return;
    }
    put_varint(buf, ((field << 3) | 2) as u64);
    put_varint(buf, s.len() as u64);
    buf.extend_from_slice(s.as_bytes());
}

/// PageRequest { username = 1; set = 2; pagination_token = 3; limit = 4 }
fn encode_page_request(username: &str, set: &str, token: &str, limit: u32) -> Vec<u8> {
    let mut b = Vec::new();
    put_str(&mut b, 1, username);
    put_str(&mut b, 2, set);
    put_str(&mut b, 3, token);
    put_varint(&mut b, 4 << 3);
    put_varint(&mut b, limit as u64);
    b
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn varint(&mut self) -> Result<u64, String> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let (&b, rest) = self.0.split_first().ok_or("truncated varint")?;
            self.0 = rest;
            v |= ((b & 0x7f) as u64) << shift;
            if b < 0x80 {
                return Ok(v);
            }
        }
        Err("varint too long".into())
    }

    fn bytes(&mut self) -> Result<&'a [u8], String> {
        let n = self.varint()? as usize;
        if n > self.0.len() {
            return Err("truncated field".into());
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    /// Calls `f(field, wire_type_2_payload)` for length-delimited fields, skips the rest.
    fn fields(mut self, mut f: impl FnMut(u32, &'a [u8])) -> Result<(), String> {
        while !self.0.is_empty() {
            let key = self.varint()?;
            let field = (key >> 3) as u32;
            match key & 7 {
                0 => {
                    self.varint()?;
                }
                1 => self.skip(8)?,
                2 => {
                    let b = self.bytes()?;
                    f(field, b);
                }
                5 => self.skip(4)?,
                t => return Err(format!("unsupported wire type {t}")),
            }
        }
        Ok(())
    }

    fn skip(&mut self, n: usize) -> Result<(), String> {
        if n > self.0.len() {
            return Err("truncated fixed field".into());
        }
        self.0 = &self.0[n..];
        Ok(())
    }
}

#[derive(Debug, PartialEq)]
struct CollectionItem {
    uri: String,
    /// Unix seconds.
    added_at: u64,
}

/// PageResponse { repeated CollectionItem items = 1; next_page_token = 2 },
/// CollectionItem { uri = 1; added_at = 2; is_removed = 3 }
fn decode_page_response(data: &[u8]) -> Result<(Vec<CollectionItem>, String), String> {
    let mut items = Vec::new();
    let mut next = String::new();
    let mut err = None;
    Reader(data).fields(|field, payload| match field {
        1 => {
            let mut uri = String::new();
            let mut removed = false;
            let mut added_at = 0;
            let mut r = Reader(payload);
            // Parse manually to also see the varint is_removed flag.
            while !r.0.is_empty() {
                let Ok(key) = r.varint() else { break };
                match (key >> 3, key & 7) {
                    (1, 2) => match r.bytes() {
                        Ok(b) => uri = String::from_utf8_lossy(b).into_owned(),
                        Err(e) => err = Some(e),
                    },
                    (2, 0) => added_at = r.varint().unwrap_or(0),
                    (3, 0) => removed = r.varint().unwrap_or(0) != 0,
                    (_, 0) => {
                        let _ = r.varint();
                    }
                    (_, 2) => {
                        let _ = r.bytes();
                    }
                    (_, 1) => {
                        let _ = r.skip(8);
                    }
                    (_, 5) => {
                        let _ = r.skip(4);
                    }
                    _ => break,
                }
            }
            if !removed && !uri.is_empty() {
                items.push(CollectionItem { uri, added_at });
            }
        }
        2 => next = String::from_utf8_lossy(payload).into_owned(),
        _ => {}
    })?;
    match err {
        Some(e) => Err(e),
        None => Ok((items, next)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recently_played_keeps_playlists_albums_artists_and_liked() {
        let json = br#"{"playContexts":[
            {"uri":"spotify:playlist:339HFTHUHKv68zKtBfNnP9","lastPlayedTime":1793702343079,"lastPlayedTrackUri":"spotify:track:5guPyFIoUaIe5425GG2L2I"},
            {"uri":"spotify:artist:165ZgPlLkK7bf5bDoFc6Sb","lastPlayedTime":1793304153020},
            {"uri":"spotify:user:x:collection","lastPlayedTime":1793304153000},
            {"uri":"spotify:album:6WUKgzA0gZMNkA6QzLvk0S","lastPlayedTime":1793340367070},
            {"uri":"spotify:show:2MAi0BvDc6GTFvKFPXnkCL","lastPlayedTime":1793300000000}
        ]}"#;
        let got = parse_recently_played(json).unwrap();
        assert_eq!(got.len(), 4);
        assert_eq!(got[0], PlayedContext { kind: "playlist".into(), id: "339HFTHUHKv68zKtBfNnP9".into(), last_played_ms: 1793702343079 });
        assert_eq!(got[1], PlayedContext { kind: "artist".into(), id: "165ZgPlLkK7bf5bDoFc6Sb".into(), last_played_ms: 1793304153020 });
        assert_eq!(got[2], PlayedContext { kind: "liked".into(), id: "liked".into(), last_played_ms: 1793304153000 });
        assert_eq!(got[3].kind, "album");
        assert!(parse_recently_played(b"{}").is_err());
    }

    #[test]
    fn profile_name() {
        let json = br#"{"uri":"spotify:user:rutger.pronk14","name":"Rutger007","followers_count":8}"#;
        assert_eq!(profile_display_name(json).as_deref(), Some("Rutger007"));
        assert_eq!(profile_display_name(br#"{"uri":"spotify:user:x","name":" "}"#), None);
        assert_eq!(profile_display_name(br#"{"uri":"spotify:user:x"}"#), None);
        assert_eq!(profile_display_name(b"not json"), None);
    }

    #[test]
    fn page_roundtrip() {
        // Build a fake PageResponse: two items (one removed) + token.
        let mut item1 = Vec::new();
        put_str(&mut item1, 1, "spotify:track:4uLU6hMCjMI75M1A2tKUQC");
        put_varint(&mut item1, 2 << 3);
        put_varint(&mut item1, 1_700_000_000);
        let mut item2 = Vec::new();
        put_str(&mut item2, 1, "spotify:album:abc");
        put_varint(&mut item2, 3 << 3);
        put_varint(&mut item2, 1);
        let mut resp = Vec::new();
        for item in [&item1, &item2] {
            put_varint(&mut resp, (1 << 3) | 2);
            put_varint(&mut resp, item.len() as u64);
            resp.extend_from_slice(item);
        }
        put_str(&mut resp, 2, "next");
        let (items, next) = decode_page_response(&resp).unwrap();
        assert_eq!(
            items,
            vec![CollectionItem {
                uri: "spotify:track:4uLU6hMCjMI75M1A2tKUQC".into(),
                added_at: 1_700_000_000,
            }]
        );
        assert_eq!(next, "next");
    }

    #[test]
    fn ids() {
        assert_eq!(id_from_uri("spotify:track:abc123", "track"), Some("abc123"));
        assert_eq!(id_from_uri("spotify:start-group:x", "playlist"), None);
        assert_eq!(percent_encode("a b&ü"), "a%20b%26%C3%BC");
    }
}

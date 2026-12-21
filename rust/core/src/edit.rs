//! Library writes: playlist add/remove (playlist4 ListChanges), Liked Songs and followed artists
//! (collection2v2).

use std::time::{SystemTime, UNIX_EPOCH};

use http::{HeaderMap, HeaderValue, Method, header};
use librespot_core::Session;
use librespot_core::spclient::RequestOptions;
use librespot_protocol::playlist4_external::{
    Add, ChangeInfo, CreateListReply, Delta, Item, ItemAttributes, ListAttributes,
    ListAttributesPartialState, ListChanges, Op, Rem, SelectedListContent, UpdateListAttributes, op,
};
use protobuf::{EnumOrUnknown, Message, MessageField};

use crate::CoreError;
use crate::library::{parse_id, put_str, put_varint};

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub(crate) async fn fetch_list(
    session: &Session,
    playlist_id: &str,
) -> Result<SelectedListContent, CoreError> {
    let bytes = session
        .spclient()
        .get_playlist(&parse_id(playlist_id)?)
        .await?;
    SelectedListContent::parse_from_bytes(&bytes).map_err(CoreError::other)
}

async fn send_changes(
    session: &Session,
    playlist_id: &str,
    base_revision: Option<Vec<u8>>,
    ops: Vec<Op>,
) -> Result<(), CoreError> {
    let path = format!("/playlist/v2/playlist/{playlist_id}/changes");
    post_changes(session, &path, base_revision, ops).await
}

async fn post_changes(
    session: &Session,
    path: &str,
    base_revision: Option<Vec<u8>>,
    ops: Vec<Op>,
) -> Result<(), CoreError> {
    post_changes_with(session, path, base_revision, ops, &RequestOptions::default()).await
}

async fn post_changes_with(
    session: &Session,
    path: &str,
    base_revision: Option<Vec<u8>>,
    ops: Vec<Op>,
    options: &RequestOptions,
) -> Result<(), CoreError> {
    let changes = list_changes(session, base_revision, ops);
    session
        .spclient()
        .request_with_protobuf_and_options(&Method::POST, path, None, &changes, options)
        .await?;
    Ok(())
}

/// One delta by the logged-in user on top of `base_revision`.
pub(crate) fn list_changes(
    session: &Session,
    base_revision: Option<Vec<u8>>,
    ops: Vec<Op>,
) -> ListChanges {
    ListChanges {
        base_revision: base_revision.clone(),
        deltas: vec![Delta {
            base_version: base_revision,
            ops,
            info: MessageField::some(ChangeInfo {
                user: Some(session.username()),
                timestamp: Some(now_secs() as i64 * 1000),
                ..Default::default()
            }),
            ..Default::default()
        }],
        want_resulting_revisions: Some(true),
        ..Default::default()
    }
}

/// Create an empty private playlist and put it at the top of the user's library (rootlist).
/// Returns the base62 playlist id.
pub async fn playlist_create(session: &Session, name: &str) -> Result<String, CoreError> {
    // Spotify ignores attributes in the create call itself, so the name is set afterwards.
    let delta = Delta {
        info: MessageField::some(ChangeInfo {
            user: Some(session.username()),
            timestamp: Some(now_secs() as i64 * 1000),
            ..Default::default()
        }),
        ..Default::default()
    };
    let bytes = session
        .spclient()
        .request_with_protobuf(&Method::POST, "/playlist/v2/playlist", None, &delta)
        .await?;
    let reply = CreateListReply::parse_from_bytes(&bytes).map_err(CoreError::other)?;
    let uri = reply.uri().to_owned();
    let id = uri
        .strip_prefix("spotify:playlist:")
        .ok_or_else(|| CoreError::other(format!("unexpected playlist uri {uri}")))?
        .to_owned();

    let rootlist = session.spclient().get_rootlist(0, Some(1)).await?;
    let rootlist = SelectedListContent::parse_from_bytes(&rootlist).map_err(CoreError::other)?;
    let op = Op {
        kind: Some(EnumOrUnknown::new(op::Kind::ADD)),
        add: MessageField::some(Add {
            items: vec![Item {
                uri: Some(uri),
                attributes: MessageField::some(ItemAttributes {
                    timestamp: Some(now_secs() as i64 * 1000),
                    ..Default::default()
                }),
                ..Default::default()
            }],
            add_first: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    let path = format!("/playlist/v2/user/{}/rootlist/changes", session.username());
    post_changes(session, &path, rootlist.revision, vec![op]).await?;
    playlist_rename(session, &id, name).await?;
    log::info!("created playlist {id} ({name:?})");
    Ok(id)
}

pub async fn playlist_rename(session: &Session, playlist_id: &str, name: &str) -> Result<(), CoreError> {
    let list = fetch_list(session, playlist_id).await?;
    let op = Op {
        kind: Some(EnumOrUnknown::new(op::Kind::UPDATE_LIST_ATTRIBUTES)),
        update_list_attributes: MessageField::some(UpdateListAttributes {
            new_attributes: MessageField::some(ListAttributesPartialState {
                values: MessageField::some(ListAttributes {
                    name: Some(name.to_owned()),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    send_changes(session, playlist_id, list.revision, vec![op]).await
}

/// Append tracks to the end of a playlist, skipping ones already in it (no duplicates).
/// Returns how many were added.
pub async fn playlist_add(
    session: &Session,
    playlist_id: &str,
    track_ids: &[String],
) -> Result<u32, CoreError> {
    let list = fetch_list(session, playlist_id).await?;
    let present: std::collections::HashSet<&str> =
        list.contents.items.iter().map(|i| i.uri()).collect();
    let mut seen = std::collections::HashSet::new();
    let items: Vec<Item> = track_ids
        .iter()
        .map(|id| format!("spotify:track:{id}"))
        .filter(|uri| !present.contains(uri.as_str()) && seen.insert(uri.clone()))
        .map(|uri| Item {
            uri: Some(uri),
            ..Default::default()
        })
        .collect();
    if items.is_empty() {
        log::info!("add to {playlist_id}: all {} already in it", track_ids.len());
        return Ok(0);
    }
    let added = items.len() as u32;
    let op = Op {
        kind: Some(EnumOrUnknown::new(op::Kind::ADD)),
        add: MessageField::some(Add {
            items,
            add_last: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    send_changes(session, playlist_id, list.revision, vec![op]).await?;
    log::info!("added {added} tracks to {playlist_id}");
    Ok(added)
}

/// Remove every copy of a track from a playlist. Returns how many rows were removed.
pub async fn playlist_remove_all(
    session: &Session,
    playlist_id: &str,
    track_id: &str,
) -> Result<u32, CoreError> {
    let list = fetch_list(session, playlist_id).await?;
    let uri = format!("spotify:track:{track_id}");
    // Highest index first, so earlier removals don't shift later ones.
    let ops: Vec<Op> = list
        .contents
        .items
        .iter()
        .enumerate()
        .filter(|(_, i)| i.uri() == uri)
        .rev()
        .map(|(index, item)| Op {
            kind: Some(EnumOrUnknown::new(op::Kind::REM)),
            rem: MessageField::some(Rem {
                from_index: Some(index as i32),
                length: Some(1),
                items: vec![item.clone()],
                ..Default::default()
            }),
            ..Default::default()
        })
        .collect();
    let removed = ops.len() as u32;
    if removed > 0 {
        send_changes(session, playlist_id, list.revision.clone(), ops).await?;
    }
    log::info!("removed {removed} copies of {uri} from {playlist_id}");
    Ok(removed)
}

/// Playlists Spotify refused to read for membership checks (this process).
fn no_access() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static SET: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    SET.get_or_init(Default::default)
}

/// Which of `playlist_ids` contain the track (fresh from the server, fetched in parallel).
/// Playlists that fail to load are left out and logged; ones Spotify refuses (403/404: e.g. a
/// followed playlist its owner made private, still in the rootlist without metadata) are logged
/// once and not fetched again.
pub async fn playlists_containing(
    session: &Session,
    playlist_ids: &[String],
    track_id: &str,
) -> Result<Vec<String>, CoreError> {
    let uri = format!("spotify:track:{track_id}");
    let mut set = tokio::task::JoinSet::new();
    for id in playlist_ids {
        if no_access().lock().unwrap().contains(id) {
            continue;
        }
        let (session, id, uri) = (session.clone(), id.clone(), uri.clone());
        set.spawn(async move {
            let r = fetch_list(&session, &id).await;
            (id, r.map(|l| l.contents.items.iter().any(|i| i.uri() == uri)))
        });
    }
    let mut out = Vec::new();
    while let Some(joined) = set.join_next().await {
        match joined.map_err(CoreError::other)? {
            (id, Ok(true)) => out.push(id),
            (_, Ok(false)) => {}
            (id, Err(e @ (CoreError::Auth { .. } | CoreError::NotFound { .. }))) => {
                if no_access().lock().unwrap().insert(id.clone()) {
                    log::info!("membership: skipping {id} from now on, no access: {e}");
                }
            }
            (id, Err(e)) => log::warn!("membership of {id}: {e}"),
        }
    }
    Ok(out)
}

/// Remove the occurrence-th (0-based) copy of a track from a playlist, like removing one row.
pub async fn playlist_remove(
    session: &Session,
    playlist_id: &str,
    track_id: &str,
    occurrence: u32,
) -> Result<(), CoreError> {
    let list = fetch_list(session, playlist_id).await?;
    let uri = format!("spotify:track:{track_id}");
    let (index, item) = list
        .contents
        .items
        .iter()
        .enumerate()
        .filter(|(_, i)| i.uri() == uri)
        .nth(occurrence as usize)
        .ok_or_else(|| CoreError::NotFound {
            msg: format!("{uri} #{occurrence} not in playlist {playlist_id}"),
        })?;
    let op = Op {
        kind: Some(EnumOrUnknown::new(op::Kind::REM)),
        rem: MessageField::some(Rem {
            from_index: Some(index as i32),
            length: Some(1),
            items: vec![item.clone()],
            ..Default::default()
        }),
        ..Default::default()
    };
    send_changes(session, playlist_id, list.revision.clone(), vec![op]).await?;
    log::info!("removed {uri} (index {index}) from {playlist_id}");
    Ok(())
}

/// Rootlist page size for `remove_from_library`.
const ROOTLIST_PAGE: usize = 500;

/// The whole rootlist as one flat item list (folder markers `spotify:start-group:…` /
/// `spotify:end-group:…` included, so indexes match the server's), its revision and each
/// item's owner username (empty when unknown).
async fn fetch_rootlist(
    session: &Session,
) -> Result<(Vec<Item>, Vec<String>, Option<Vec<u8>>), CoreError> {
    let mut items = Vec::new();
    let mut owners = Vec::new();
    let mut revision: Option<Option<Vec<u8>>> = None;
    loop {
        let from = items.len();
        let bytes = session
            .spclient()
            .get_rootlist(from, Some(ROOTLIST_PAGE))
            .await?;
        let page = SelectedListContent::parse_from_bytes(&bytes).map_err(CoreError::other)?;
        // Every page must come from the same revision, else the indexes don't line up.
        match &revision {
            None => revision = Some(page.revision.clone()),
            Some(r) if *r != page.revision => {
                return Err(CoreError::other(
                    "rootlist changed while reading it, try again",
                ));
            }
            Some(_) => {}
        }
        let contents = page.contents.get_or_default();
        // pos may be left at 0 by the server; a page that restarted at 0 would duplicate items,
        // which rootlist_index then refuses.
        if contents.pos() as usize != from && contents.pos() != 0 {
            return Err(CoreError::other(format!(
                "rootlist page asked from {from}, got pos {}",
                contents.pos()
            )));
        }
        let n = contents.items.len();
        for (i, item) in contents.items.iter().enumerate() {
            items.push(item.clone());
            owners.push(
                contents
                    .meta_items
                    .get(i)
                    .map(|m| m.owner_username().to_owned())
                    .unwrap_or_default(),
            );
        }
        if !contents.truncated() || n == 0 {
            break;
        }
    }
    let revision = revision.flatten();
    if revision.as_ref().is_none_or(|r| r.is_empty()) {
        return Err(CoreError::other("rootlist has no revision, refusing to edit it"));
    }
    Ok((items, owners, revision))
}

/// Position of `uri` in a flat rootlist: exactly one plain item (not a folder marker) must
/// match, anything else is an error so no op ever touches the wrong entry.
fn rootlist_index(items: &[Item], uri: &str) -> Result<usize, CoreError> {
    let hits: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, i)| i.uri() == uri)
        .map(|(n, _)| n)
        .collect();
    match hits.as_slice() {
        [] => Err(CoreError::NotFound {
            msg: format!("{uri} is not in your library"),
        }),
        [index] => Ok(*index),
        many => Err(CoreError::other(format!(
            "{uri} is in your library {} times (indexes {many:?}), not removing",
            many.len()
        ))),
    }
}

/// Folder depth of `index` in a flat rootlist (0 = top level), for the log line.
fn folder_depth(items: &[Item], index: usize) -> usize {
    let mut depth: usize = 0;
    for item in &items[..index] {
        if item.uri().starts_with("spotify:start-group:") {
            depth += 1;
        } else if item.uri().starts_with("spotify:end-group:") {
            depth = depth.saturating_sub(1);
        }
    }
    depth
}

/// Remove a playlist from the user's library (rootlist). For an own playlist that is what
/// Spotify calls "delete"; for someone else's it's "unfollow": the same rootlist op.
/// One REM of exactly that item at its index, on the fresh revision (the server refuses a
/// stale one), sent once without retries. Returns whether the user owned it.
pub async fn remove_from_library(session: &Session, playlist_id: &str) -> Result<bool, CoreError> {
    parse_id(playlist_id)?;
    let uri = format!("spotify:playlist:{playlist_id}");
    let username = session.username();
    let (items, owners, revision) = fetch_rootlist(session).await.inspect_err(|e| {
        log::warn!("remove {uri} from library: reading rootlist failed: {e}");
    })?;
    let index = rootlist_index(&items, &uri).inspect_err(|e| {
        log::warn!("remove {uri} from library: {e} ({} rootlist items)", items.len());
    })?;
    let own = owners[index] == username;
    let kind = if own { "own" } else { "followed" };
    let op = Op {
        kind: Some(EnumOrUnknown::new(op::Kind::REM)),
        rem: MessageField::some(Rem {
            from_index: Some(index as i32),
            length: Some(1),
            items: vec![items[index].clone()],
            ..Default::default()
        }),
        ..Default::default()
    };
    let path = format!("/playlist/v2/user/{username}/rootlist/changes");
    post_changes_with(session, &path, revision, vec![op], &RequestOptions::once())
        .await
        .inspect_err(|e| {
            log::warn!("remove {uri} ({kind}, index {index}) from library failed: {e}");
        })?;
    log::info!(
        "removed {uri} from library ({kind}, owner {:?}, index {index} of {}, folder depth {})",
        owners[index],
        items.len(),
        folder_depth(&items, index)
    );
    Ok(own)
}

/// WriteRequest { username = 1; set = 2; repeated CollectionItem items = 3 },
/// CollectionItem { uri = 1; added_at = 2; is_removed = 3 }
fn encode_write_request(username: &str, set: &str, uris: &[String], removed: bool) -> Vec<u8> {
    let mut b = Vec::new();
    put_str(&mut b, 1, username);
    put_str(&mut b, 2, set);
    let now = now_secs();
    for uri in uris {
        let mut item = Vec::new();
        put_str(&mut item, 1, uri);
        put_varint(&mut item, 2 << 3);
        put_varint(&mut item, now);
        if removed {
            put_varint(&mut item, 3 << 3);
            put_varint(&mut item, 1);
        }
        put_varint(&mut b, (3 << 3) | 2);
        put_varint(&mut b, item.len() as u64);
        b.extend_from_slice(&item);
    }
    b
}

/// Add uris to (or remove them from) a collection2 set: "collection" (Liked Songs, saved
/// albums), "artist" (followed artists).
async fn collection_write(
    session: &Session,
    set: &str,
    uris: &[String],
    removed: bool,
) -> Result<(), CoreError> {
    let body = encode_write_request(&session.username(), set, uris, removed);
    let mut headers = HeaderMap::new();
    let ct = HeaderValue::from_static("application/vnd.collection-v2.spotify.proto");
    headers.insert(header::CONTENT_TYPE, ct.clone());
    headers.insert(header::ACCEPT, ct);
    session
        .spclient()
        .request(
            &Method::POST,
            "/collection/v2/write",
            Some(headers),
            Some(&body),
        )
        .await?;
    Ok(())
}

/// Add tracks to (or remove them from) Liked Songs.
pub async fn set_liked(
    session: &Session,
    track_ids: &[String],
    liked: bool,
) -> Result<(), CoreError> {
    let uris: Vec<String> = track_ids
        .iter()
        .map(|id| format!("spotify:track:{id}"))
        .collect();
    collection_write(session, "collection", &uris, !liked).await?;
    log::info!("liked={liked} for {} tracks", uris.len());
    Ok(())
}

/// Follow or unfollow an artist (collection2 set "artist", the list new releases come from).
pub async fn set_followed(session: &Session, artist_id: &str, followed: bool) -> Result<(), CoreError> {
    let id = parse_id(artist_id)?.to_base62().map_err(CoreError::from)?;
    let uri = format!("spotify:artist:{id}");
    if let Err(e) = collection_write(session, "artist", std::slice::from_ref(&uri), !followed).await {
        log::warn!("follow artist {id} (followed={followed}) failed: {e}");
        return Err(e);
    }
    log::info!("followed={followed} for artist {id}");
    Ok(())
}

/// Save or unsave an album (collection2 set "collection", next to Liked Songs).
pub async fn set_album_saved(session: &Session, album_id: &str, saved: bool) -> Result<(), CoreError> {
    let id = parse_id(album_id)?.to_base62().map_err(CoreError::from)?;
    let uri = format!("spotify:album:{id}");
    if let Err(e) = collection_write(session, "collection", std::slice::from_ref(&uri), !saved).await {
        log::warn!("save album {id} (saved={saved}) failed: {e}");
        return Err(e);
    }
    log::info!("saved={saved} for album {id}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn items(uris: &[&str]) -> Vec<Item> {
        uris.iter()
            .map(|u| Item {
                uri: Some(u.to_string()),
                ..Default::default()
            })
            .collect()
    }

    #[test]
    fn rootlist_index_flat_with_folders() {
        let list = items(&[
            "spotify:playlist:a",
            "spotify:start-group:f1:Folder",
            "spotify:playlist:b",
            "spotify:start-group:f2:Inner",
            "spotify:playlist:c",
            "spotify:end-group:f2",
            "spotify:end-group:f1",
            "spotify:playlist:d",
        ]);
        assert_eq!(rootlist_index(&list, "spotify:playlist:a").unwrap(), 0);
        assert_eq!(rootlist_index(&list, "spotify:playlist:c").unwrap(), 4);
        assert_eq!(folder_depth(&list, 4), 2);
        assert_eq!(rootlist_index(&list, "spotify:playlist:d").unwrap(), 7);
        assert_eq!(folder_depth(&list, 7), 0);
        assert!(matches!(
            rootlist_index(&list, "spotify:playlist:x"),
            Err(CoreError::NotFound { .. })
        ));
        // A folder id never matches a playlist uri.
        assert!(rootlist_index(&list, "spotify:playlist:f1").is_err());
    }

    #[test]
    fn rootlist_index_refuses_duplicates() {
        let list = items(&["spotify:playlist:a", "spotify:playlist:b", "spotify:playlist:a"]);
        assert!(rootlist_index(&list, "spotify:playlist:a").is_err());
        assert_eq!(rootlist_index(&list, "spotify:playlist:b").unwrap(), 1);
    }
}

//! Playlist collaborators: collaborative flag (playlist4 UPDATE_LIST_ATTRIBUTES), invite links
//! and members (playlist-permission, JSON). Private endpoints (desktop/Android client); keep them here.

use bytes::Bytes;
use futures_util::future::join_all;
use http::{HeaderValue, Method, Request, header};
use http_body_util::BodyExt;
use librespot_core::Session;
use librespot_protocol::playlist4_external::{
    ListAttributes, ListAttributesPartialState, Op, UpdateListAttributes, op,
};
use protobuf::{EnumOrUnknown, Message, MessageField};
use serde_json::{Value, json};

use crate::CoreError;
use crate::edit::{fetch_list, list_changes};
use crate::library::percent_encode;

/// One spclient call that keeps the response body on errors (librespot's `request` drops it),
/// so the UI can show Spotify's own message. Returns (status, body).
pub(crate) async fn raw(
    session: &Session,
    method: Method,
    path: &str,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> Result<(u16, Vec<u8>), CoreError> {
    let url = format!("{}{path}", session.spclient().base_url().await?);
    let token = session.login5().auth_token().await?;
    let mut req = Request::builder()
        .method(method)
        .uri(url)
        .header(header::CONTENT_LENGTH, body.len())
        .body(Bytes::from(body))
        .map_err(CoreError::other)?;
    let headers = req.headers_mut();
    let auth = format!("{} {}", token.token_type, token.access_token);
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&auth).map_err(CoreError::other)?,
    );
    match session.spclient().client_token().await {
        Ok(ct) => {
            if let Ok(v) = HeaderValue::from_str(&ct) {
                headers.insert("client-token", v);
            }
        }
        Err(e) => log::warn!("collab: no client token, continuing without: {e}"),
    }
    headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    if let Some(ct) = content_type {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_str(ct).map_err(CoreError::other)?,
        );
    }
    let fut = session.http_client().request_fut(req)?;
    let response = tokio::time::timeout(std::time::Duration::from_secs(15), fut)
        .await
        .map_err(|_| CoreError::Network {
            msg: format!("{path}: timed out"),
        })?
        .map_err(|e| CoreError::Network {
            msg: format!("{path}: {e}"),
        })?;
    let status = response.status().as_u16();
    let body = response
        .into_body()
        .collect()
        .await
        .map_err(|e| CoreError::Network {
            msg: format!("{path}: {e}"),
        })?
        .to_bytes()
        .to_vec();
    Ok((status, body))
}

/// Spotify's message from an error body: JSON `error.message` / `message` / `error`, else the
/// raw text (cut), else the HTTP reason.
fn error_message(status: u16, body: &[u8]) -> String {
    let json: Option<Value> = serde_json::from_slice(body).ok();
    let from_json = json.as_ref().and_then(|v| {
        [
            v.pointer("/error/message"),
            v.get("message"),
            v.get("error"),
        ]
        .into_iter()
        .flatten()
        .find_map(|m| m.as_str().map(str::to_owned))
    });
    let text = String::from_utf8_lossy(body)
        .trim()
        .chars()
        .take(300)
        .collect::<String>();
    from_json
        .or((!text.is_empty()).then_some(text))
        .unwrap_or_else(|| {
            http::StatusCode::from_u16(status)
                .ok()
                .and_then(|s| s.canonical_reason())
                .unwrap_or("no body")
                .to_owned()
        })
}

/// `raw` that turns non-2xx into `CoreError` "<status>: <Spotify's message>".
async fn call(
    session: &Session,
    method: Method,
    path: &str,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> Result<Vec<u8>, CoreError> {
    let (status, body) = raw(session, method.clone(), path, content_type, body).await?;
    if (200..300).contains(&status) {
        return Ok(body);
    }
    let msg = format!("{status}: {}", error_message(status, &body));
    log::warn!("collab: {method} {path} failed: {msg}");
    Err(match status {
        404 => CoreError::NotFound { msg },
        _ => CoreError::Other { msg },
    })
}

async fn call_json(
    session: &Session,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<Value, CoreError> {
    let (ct, bytes) = match body {
        Some(b) => (Some("application/json"), b.to_string().into_bytes()),
        None => (None, Vec::new()),
    };
    let bytes = call(session, method, path, ct, bytes).await?;
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(Value::Null);
    }
    serde_json::from_slice(&bytes).map_err(|e| CoreError::other(format!("{path}: bad JSON: {e}")))
}

fn permission_path(playlist_id: &str) -> String {
    format!(
        "/playlist-permission/v1/playlist/{}",
        percent_encode(playlist_id)
    )
}

/// Display name + avatar from the public profile; best effort (empty on failure).
async fn profile(session: &Session, username: &str) -> (String, Option<String>) {
    match user_profile(session, username).await {
        Ok(p) => (p.display_name, p.image_url),
        Err(e) => {
            log::warn!("collab: no profile for {username}: {e}");
            (String::new(), None)
        }
    }
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct UserProfile {
    pub username: String,
    /// "" when the profile has none.
    pub display_name: String,
    pub image_url: Option<String>,
}

/// Public profile of any user (`/user-profile-view/v3/profile/<u>`).
pub async fn user_profile(session: &Session, username: &str) -> Result<UserProfile, CoreError> {
    let path = format!(
        "/user-profile-view/v3/profile/{}?playlist_limit=0&artist_limit=0&episode_limit=0",
        percent_encode(username)
    );
    let v = call_json(session, Method::GET, &path, None).await?;
    let text = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    Ok(UserProfile {
        username: username.to_owned(),
        display_name: text("name").unwrap_or("").chars().take(200).collect(),
        // Spotify sends some avatars over http.
        image_url: text("image_url").map(|u| u.replacen("http://", "https://", 1)),
    })
}

/// Collaborative flag + people with access: owner first, then members (permission-level map
/// `memberPermissions`; the owner isn't in it).
pub async fn collaborators(
    session: &Session,
    playlist_id: &str,
) -> Result<PlaylistCollab, CoreError> {
    let list = fetch_list(session, playlist_id).await?;
    let owner = list.owner_username().to_owned();
    let collaborative = list.attributes.collaborative();
    let path = format!("{}/permission/members", permission_path(playlist_id));
    let json = call_json(session, Method::GET, &path, None).await?;
    let mut people = vec![(owner.clone(), "OWNER".to_owned(), true)];
    if let Some(map) = json.get("memberPermissions").and_then(Value::as_object) {
        for (user, perm) in map {
            if *user == owner {
                continue;
            }
            let level = perm
                .get("permissionLevel")
                .and_then(Value::as_str)
                .unwrap_or("UNKNOWN");
            people.push((user.clone(), level.to_owned(), false));
        }
    } else if !json.is_null() && json.as_object().is_none_or(|o| !o.is_empty()) {
        log::warn!("collab: unexpected members response for {playlist_id}: {json}");
    }
    let profiles = join_all(people.iter().map(|(u, _, _)| profile(session, u))).await;
    let members = people
        .into_iter()
        .zip(profiles)
        .map(
            |((username, permission_level, is_owner), (display_name, image_url))| CollabMember {
                username,
                display_name,
                image_url,
                permission_level,
                is_owner,
            },
        )
        .collect::<Vec<_>>();
    log::debug!(
        "collab: {playlist_id} collaborative={collaborative}, {} member(s)",
        members.len() - 1
    );
    Ok(PlaylistCollab {
        collaborative,
        owner,
        members,
    })
}

/// Playlist4 attribute `collaborative` (anyone the playlist is shared with can edit).
pub async fn set_collaborative(
    session: &Session,
    playlist_id: &str,
    on: bool,
) -> Result<(), CoreError> {
    let list = fetch_list(session, playlist_id).await?;
    let op = Op {
        kind: Some(EnumOrUnknown::new(op::Kind::UPDATE_LIST_ATTRIBUTES)),
        update_list_attributes: MessageField::some(UpdateListAttributes {
            new_attributes: MessageField::some(ListAttributesPartialState {
                values: MessageField::some(ListAttributes {
                    collaborative: Some(on),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let body = list_changes(session, list.revision, vec![op])
        .write_to_bytes()
        .map_err(CoreError::other)?;
    let path = format!("/playlist/v2/playlist/{playlist_id}/changes");
    call(
        session,
        Method::POST,
        &path,
        Some("application/x-protobuf"),
        body,
    )
    .await?;
    log::info!("collab: {playlist_id} collaborative -> {on}");
    Ok(())
}

/// Invite link like the Spotify app's "Invite collaborators": a 7-day CONTRIBUTOR grant token.
pub async fn invite_link(session: &Session, playlist_id: &str) -> Result<String, CoreError> {
    let path = format!("{}/permission-grant", permission_path(playlist_id));
    let body = json!({"permission": {"permissionLevel": "CONTRIBUTOR"}, "ttlMs": INVITE_TTL_MS});
    let json = call_json(session, Method::POST, &path, Some(body)).await?;
    let link = format!("https://open.spotify.com/playlist/{playlist_id}");
    if let Some(token) = json
        .get("token")
        .and_then(Value::as_str)
        .filter(|t| !t.is_empty())
    {
        log::info!("collab: {playlist_id} invite link created (CONTRIBUTOR, 7 days)");
        return Ok(format!("{link}?pt={token}"));
    }
    // No token + the playlist's own permission (with revision) back = its base level already is
    // CONTRIBUTOR (collaborative on), so the plain link is the invite.
    if json
        .pointer("/permissionGrantOptions/permission/revision")
        .is_some()
    {
        log::info!(
            "collab: {playlist_id} base permission already CONTRIBUTOR, invite = plain link"
        );
        return Ok(link);
    }
    Err(CoreError::other(format!(
        "permission-grant: no token in {json}"
    )))
}

/// Remove a member's permission (they lose edit access; 200 also when they weren't a member).
pub async fn remove_collaborator(
    session: &Session,
    playlist_id: &str,
    username: &str,
) -> Result<(), CoreError> {
    let path = format!(
        "{}/permission/member/user/{}",
        permission_path(playlist_id),
        percent_encode(username)
    );
    call(session, Method::DELETE, &path, None, Vec::new()).await?;
    log::info!("collab: {playlist_id} removed member {username}");
    Ok(())
}

const INVITE_TTL_MS: u64 = 7 * 24 * 3600 * 1000;

#[derive(uniffi::Record, Clone, Debug)]
pub struct CollabMember {
    pub username: String,
    /// Profile name; empty when the profile lookup failed: show `username`.
    pub display_name: String,
    pub image_url: Option<String>,
    /// "OWNER" for the owner, else Spotify's level: "CONTRIBUTOR", "VIEWER", "BLOCKED", ...
    pub permission_level: String,
    pub is_owner: bool,
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct PlaylistCollab {
    pub collaborative: bool,
    pub owner: String,
    /// Owner first.
    pub members: Vec<CollabMember>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_messages() {
        assert_eq!(
            error_message(400, br#"{"error":{"status":400,"message":"Bad grant"}}"#),
            "Bad grant"
        );
        assert_eq!(error_message(403, br#"{"message":"nope"}"#), "nope");
        assert_eq!(error_message(500, b"boom"), "boom");
        assert_eq!(error_message(403, b""), "Forbidden");
    }
}

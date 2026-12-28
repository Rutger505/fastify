//! Spotify Jam (social-connect) over the authenticated librespot session.
//! Private endpoints (desktop/mobile clients, captured 2026-10/11); keep requests isolated here.
//!
//! - A Jam is bound to a Connect device: every call names ours (local_device_id) and its dealer
//!   connection (x-spotify-connection-id). Host: our device plays, guests' commands reach it as
//!   normal Connect commands. Guest listening here: social-connect transfers the Jam to us and
//!   relays every change; our own skips/queue edits go to the Jam ([command]), not the player.
//! - Changes arrive as dealer pushes hm://social-connect/v2/session_update {reason, session};
//!   also broadcast_status_update {deviceBroadcastStatus} and v1/join_request_updates
//!   {request_status, request_queue} (matched by last segment: v1/v2, hm:// unverified).
//! - Nearby / auto-invite (2026-12, from the Android/desktop clients; mostly unverified live):
//!   GET v2/devices/<device>/jam_status (broadcast state + mdns/social_radar/link tokens, join
//!   requests, session; confirmed live), POST v2/devices/set_broadcast_status?interaction_id=<uuid>
//!   {device_broadcast_status}, POST v1/token/resolve {tokens: [{token, discovery_method}]} ->
//!   resolved_jams (join token, members, device, join_options incl. host_approval; confirmed
//!   live with a LINK token). Nearby calls without product/country/salt query: resolve 404s on it.
//!   join_type deeplinking | discovered_device | listening_activity. Host approval:
//!   v2/sessions/approval_request/{join,accept,reject,reject_all} (path prefix assumed).
//! - POST/PUT without a body gets 411 from the frontend: always send `{}`.

use http::{HeaderMap, HeaderValue, Method, header};
use librespot_core::{Session, error::ErrorKind, spclient::RequestOptions};
use serde_json::{Value, json};

use crate::CoreError;
use crate::connect::{RemoteCommand, command_json};

const SHARE_BASE: &str = "https://open.spotify.com/socialsession/";

#[derive(uniffi::Record, Clone, Debug, Default)]
pub struct JamMember {
    pub id: String,
    /// Spotify username ("" when the session doesn't say); queued tracks may name it.
    pub username: String,
    pub name: String,
    pub image_url: String,
    pub is_host: bool,
    pub is_current_user: bool,
    pub is_listening: bool,
    pub is_controlling: bool,
}

#[derive(uniffi::Record, Clone, Debug, Default)]
pub struct JamInfo {
    pub session_id: String,
    /// Shareable link (spotify.link short link when the dispenser answers).
    pub invite_url: String,
    pub is_host: bool,
    pub host_name: String,
    pub queue_only_mode: bool,
    pub max_member_count: u32,
    /// This account plays the Jam on its own device (LISTEN_AND_CONTROL), else it controls
    /// the host's speaker (CONTROL).
    pub listening_here: bool,
    pub host_device_id: String,
    pub host_device_name: String,
    pub members: Vec<JamMember>,
}

/// Session info before joining (GET sessions/info/<token>).
#[derive(uniffi::Record, Clone, Debug, Default)]
pub struct JamPreview {
    pub token: String,
    pub host_name: String,
    pub members: Vec<JamMember>,
}

/// How a Jam was found (join_type of a join).
#[derive(uniffi::Enum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum JamJoinType {
    /// Invite link / QR / pasted token.
    Deeplinking,
    /// Nearby (mDNS, Bluetooth) or a Connect device in the picker.
    DiscoveredDevice,
    /// A friend's listening activity.
    ListeningActivity,
}

impl JamJoinType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Deeplinking => "deeplinking",
            Self::DiscoveredDevice => "discovered_device",
            Self::ListeningActivity => "listening_activity",
        }
    }
}

#[derive(uniffi::Enum, Clone, Debug)]
pub enum JamJoinOutcome {
    Joined { jam: JamInfo },
    /// Join request sent; the host accepts (session_update / join_request_updates push) or rejects.
    WaitingForApproval,
}

/// A device's "Auto-invite people nearby" state.
#[derive(uniffi::Enum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JamBroadcastStatus {
    On,
    Off,
    /// Spotify won't broadcast this device (e.g. not hosting, unknown device).
    Unavailable,
    #[default]
    Unknown,
}

/// device_broadcast_status: broadcast state + the tokens others resolve this device's Jam with.
/// Tokens "" when absent. mdns_token: WiFi (_spotify-social-listening._tcp TXT "token"),
/// social_radar_token: Bluetooth (presumably; unverified), link_token: link sharing.
#[derive(uniffi::Record, Clone, Debug, Default, PartialEq)]
pub struct JamBroadcast {
    pub status: JamBroadcastStatus,
    pub device_id: String,
    pub device_name: String,
    pub mdns_token: String,
    pub social_radar_token: String,
    pub link_token: String,
    /// device_id is this phone's Connect device (also when Spotify leaves it out of our own
    /// jam_status). A Jam playing elsewhere (Chromecast) reports that device's broadcast.
    pub is_this_device: bool,
}

/// A guest's pending request to join our Jam (host approval on).
#[derive(uniffi::Record, Clone, Debug, Default, PartialEq)]
pub struct JamJoinRequest {
    pub username: String,
    pub playback_control: String,
    pub join_type: String,
    pub request_type: String,
}

/// GET devices/<device>/jam_status.
#[derive(uniffi::Record, Clone, Debug, Default)]
pub struct JamStatus {
    pub broadcast: JamBroadcast,
    /// Requests waiting for our approval (we host).
    pub join_requests: Vec<JamJoinRequest>,
    /// Our own join request waits for a host's approval.
    pub waiting_for_approval: bool,
    pub session: Option<JamInfo>,
}

/// A token to resolve: what nearby discovery found (MDNS, CONNECT = a Connect device id,
/// SOCIAL_RADAR_NEARBY, LINK, LISTENING_ACTIVITY).
#[derive(uniffi::Record, Clone, Debug, Default, PartialEq)]
pub struct JamToken {
    pub discovery_method: String,
    pub token: String,
}

#[derive(uniffi::Record, Clone, Debug, Default, PartialEq)]
pub struct JamJoinOption {
    /// CONTROL, LISTEN_AND_CONTROL, ...
    pub playback_control: String,
    pub host_approval_required: bool,
    pub listen_mode_available: bool,
}

/// A Jam reachable from what discovery found (POST token/resolve).
#[derive(uniffi::Record, Clone, Debug, Default, PartialEq)]
pub struct NearbyJam {
    /// For jam_join_as (invite).
    pub join_token: String,
    pub host_name: String,
    pub member_names: Vec<String>,
    pub device_id: String,
    pub device_name: String,
    pub device_type: String,
    /// Which of our tokens led here.
    pub matched_tokens: Vec<JamToken>,
    /// Any join option needs the host's approval.
    pub needs_host_approval: bool,
    pub join_options: Vec<JamJoinOption>,
    /// Spotify would show a nudge / an invite notification for it.
    pub nudge: bool,
    pub invite_notification: bool,
}

/// Social-connect pushes besides session_update, latest of each kind.
#[derive(uniffi::Enum, Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum JamSocialKind {
    /// Nothing since after_version (timeout).
    #[default]
    None,
    BroadcastStatus,
    JoinRequests,
}

#[derive(uniffi::Record, Clone, Debug, Default)]
pub struct JamSocialEvent {
    pub version: u64,
    /// Kind of the latest push.
    pub kind: JamSocialKind,
    /// Latest broadcast_status_update (None: none yet on this dealer).
    pub broadcast: Option<JamBroadcast>,
    /// Latest join_request_updates queue (None: none yet).
    pub join_requests: Option<Vec<JamJoinRequest>>,
    /// Its request_status ("" if absent).
    pub join_request_status: String,
}

fn valid_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn segment<'a>(value: &'a str, what: &str) -> Result<&'a str, CoreError> {
    valid_segment(value)
        .then_some(value)
        .ok_or_else(|| CoreError::other(format!("invalid Jam {what}")))
}

/// Join token from an open.spotify.com invite (any locale path), spotify:socialsession:<t>,
/// hm://social-connect/v2/sessions/join/<t> or the bare token. Short links (spotify.link) are
/// resolved by the app first.
pub fn parse_join_token(input: &str) -> Result<String, CoreError> {
    let bad = || CoreError::other("invalid Jam invite link or token");
    let input = input.trim();
    if input.starts_with("https://spotify.link/") || input.starts_with("https://spotify.app.link/") {
        return Err(CoreError::other("short link not resolved"));
    }
    let token = if let Some(t) = input.strip_prefix("spotify:socialsession:") {
        t
    } else if let Some(t) = input.strip_prefix("hm://social-connect/v2/sessions/join/") {
        t
    } else if input.starts_with("https://open.spotify.com/") {
        input
            .split_once("/socialsession/")
            .map(|(_, tail)| tail.split(['?', '#', '/']).next().unwrap_or_default())
            .ok_or_else(bad)?
    } else if input.contains("://") || input.contains('/') {
        return Err(bad());
    } else {
        input
    };
    if !valid_segment(token) {
        return Err(bad());
    }
    Ok(token.to_owned())
}

/// Path for logs: no query (device id), join/info tokens masked.
fn redact(path: &str) -> String {
    let path = path.split('?').next().unwrap_or(path);
    if let Some((head, tail)) = path.split_once("/devices/") {
        if let Some((_, rest)) = tail.split_once('/') {
            return format!("{head}/devices/<device>/{rest}");
        }
    }
    for marker in ["/sessions/join/", "/sessions/info/"] {
        if let Some((head, _)) = path.split_once(marker) {
            return format!("{head}{marker}<token>");
        }
    }
    path.to_owned()
}

fn json_body(body: &[u8]) -> Result<Value, CoreError> {
    if body.is_empty() {
        return Ok(Value::Null);
    }
    if body.len() > 1_000_000 {
        return Err(CoreError::other("Jam response too large"));
    }
    serde_json::from_slice(body).map_err(|e| CoreError::other(format!("Jam response: {e}")))
}

/// How a request is sent and logged.
#[derive(Clone, Copy, Default)]
struct Opts {
    /// Single attempt (`RequestOptions::once()`): non-idempotent writes, a retry after a lost
    /// reply could replay them.
    once: bool,
    /// Log the call at DEBUG even when it isn't a GET (read-only POSTs called repeatedly).
    quiet: bool,
    /// No product/country/salt query (`RequestOptions::no_query()`): v1/token/resolve 404s on
    /// them; the other nearby endpoints get none either, like the official clients.
    bare: bool,
}

/// Nearby endpoints: no query params; writes once.
const BARE: Opts = Opts { once: false, quiet: false, bare: true };
const BARE_ONCE: Opts = Opts { once: true, quiet: false, bare: true };

/// None: 404 on a GET (no session).
async fn request(
    session: &Session,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> Result<Option<Value>, CoreError> {
    request_with(session, method, path, body, Opts::default()).await
}

async fn request_with(
    session: &Session,
    method: Method,
    path: &str,
    body: Option<Value>,
    opts: Opts,
) -> Result<Option<Value>, CoreError> {
    let mut headers = HeaderMap::new();
    headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    if let Ok(id) = HeaderValue::from_str(&session.connection_id()) {
        if !id.is_empty() {
            headers.insert("x-spotify-connection-id", id);
        }
    }
    let body = match (body, &method) {
        (Some(v), _) => Some(serde_json::to_vec(&v).map_err(CoreError::other)?),
        (None, &Method::GET) => None,
        (None, _) => Some(b"{}".to_vec()),
    };
    if method == Method::GET || opts.quiet {
        log::debug!("jam {method} {}", redact(path));
    } else {
        log::info!("jam {method} {}", redact(path));
    }
    let options = if opts.once { RequestOptions::once() } else { RequestOptions::default() };
    let options = if opts.bare { options.no_query() } else { options };
    match tokio::time::timeout(
        std::time::Duration::from_secs(15),
        session.spclient().request_with_options(&method, path, Some(headers), body.as_deref(), &options),
    )
    .await
    {
        Err(_) => Err(CoreError::Network { msg: format!("Jam {method} timed out") }),
        Ok(Ok(bytes)) => Ok(Some(json_body(&bytes)?)),
        Ok(Err(e)) if e.kind == ErrorKind::NotFound && method == Method::GET => Ok(None),
        Ok(Err(e)) => {
            log::warn!("jam {method} {}: {e}", redact(path));
            Err(CoreError::from(e))
        }
    }
}

fn str_of<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_str).filter(|s| !s.trim().is_empty()))
}

fn bool_of(v: &Value, keys: &[&str]) -> Option<bool> {
    keys.iter().find_map(|k| v.get(*k)).and_then(Value::as_bool)
}

/// Spotify sends some avatars over http.
fn image(member: &Value) -> String {
    str_of(member, &["image_url", "imageUrl", "large_image_url", "largeImageUrl"])
        .map(|u| u.replacen("http://", "https://", 1))
        .filter(|u| u.starts_with("https://i.scdn.co/") || u.contains(".fbcdn.net/") || u.contains(".fbsbx.com/"))
        .unwrap_or_default()
}

/// REST answers are snake_case, dealer pushes camelCase; read both.
fn members(value: &Value, owner_id: &str) -> Vec<JamMember> {
    ["session_members", "sessionMembers"]
        .iter()
        .find_map(|k| value.get(*k))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(100)
        .map(|member| {
            let id = str_of(member, &["id"]).unwrap_or_default();
            let name = str_of(member, &["display_name", "displayName", "username"]).unwrap_or("Spotify user");
            JamMember {
                id: id.to_owned(),
                username: str_of(member, &["username", "user_name", "userName"]).unwrap_or_default().to_owned(),
                name: name.chars().take(200).collect(),
                image_url: image(member),
                is_host: !owner_id.is_empty() && id == owner_id,
                is_current_user: bool_of(member, &["is_current_user", "isCurrentUser"]).unwrap_or(false),
                is_listening: bool_of(member, &["is_listening", "isListening"]).unwrap_or(true),
                is_controlling: bool_of(member, &["is_controlling", "isControlling"]).unwrap_or(false),
            }
        })
        .collect()
}

pub(crate) fn parse(value: &Value) -> Option<JamInfo> {
    if value.is_null() || bool_of(value, &["active"]) == Some(false) {
        return None;
    }
    // Some regions answer {} instead of 404 when there's no Jam.
    let id = str_of(value, &["session_id", "sessionId"]).filter(|id| valid_segment(id))?;
    let owner_id = str_of(value, &["session_owner_id", "sessionOwnerId"]).unwrap_or_default();
    let token = str_of(value, &["join_session_token", "joinSessionToken"])
        .or_else(|| str_of(value, &["join_session_uri", "joinSessionUri"]).and_then(|u| u.strip_prefix("spotify:socialsession:")))
        .filter(|t| valid_segment(t));
    let members = members(value, owner_id);
    let me = members.iter().find(|m| m.is_current_user);
    let is_host = bool_of(value, &["is_session_owner", "isSessionOwner"]).unwrap_or(false);
    // Our own playbackControl: LISTEN_AND_CONTROL = plays here. Host always plays here.
    let control = ["session_members", "sessionMembers"]
        .iter()
        .find_map(|k| value.get(*k))
        .and_then(Value::as_array)
        .and_then(|a| a.iter().find(|m| bool_of(m, &["is_current_user", "isCurrentUser"]) == Some(true)))
        .and_then(|m| str_of(m, &["playbackControl", "playback_control"]));
    let listening_here = is_host
        || match control {
            Some(c) => c.eq_ignore_ascii_case("LISTEN_AND_CONTROL"),
            None => me.is_some_and(|m| m.is_listening),
        };
    let host_info = value.get("host_device_info").or_else(|| value.get("hostDeviceInfo"));
    Some(JamInfo {
        session_id: id.to_owned(),
        invite_url: token.map(|t| format!("{SHARE_BASE}{t}")).unwrap_or_default(),
        is_host,
        host_name: members.iter().find(|m| m.is_host).map(|m| m.name.clone()).unwrap_or_default(),
        queue_only_mode: bool_of(value, &["queue_only_mode", "queueOnlyMode"]).unwrap_or(false),
        max_member_count: value.get("maxMemberCount").and_then(Value::as_u64).unwrap_or(0).min(u32::MAX as u64) as u32,
        listening_here,
        host_device_id: str_of(value, &["hostActiveDeviceId", "host_active_device_id"]).unwrap_or_default().to_owned(),
        host_device_name: host_info
            .and_then(|h| str_of(h, &["device_name", "deviceName"]))
            .unwrap_or_default()
            .to_owned(),
        members,
    })
}

/// Reason of a session_update push (YOU_WERE_KICKED, SESSION_DELETED, USER_JOINED, ...).
pub(crate) fn push_reason(value: &Value) -> String {
    str_of(value, &["reason"]).unwrap_or_default().chars().take(64).collect()
}

/// Who/where of a session_update push's session for the log: id, owner, host device, members.
pub(crate) fn describe_push_session(v: &Value, me: &str) -> String {
    let Some(session) = field(v, &["session"]) else { return "no session in the push".into() };
    let Some(jam) = parse(session) else { return "inactive/empty session".into() };
    let device = match (jam.host_device_name.as_str(), jam.host_device_id.as_str()) {
        ("", "") => "unknown device".to_owned(),
        (name, id) if !me.is_empty() && id == me => format!("{} (this phone)", if name.is_empty() { "?" } else { name }),
        (name, id) => format!("{} {id}", if name.is_empty() { "?" } else { name }),
    };
    format!(
        "session {}, host {} on {device}, {}, {} members [{}]",
        jam.session_id,
        if jam.host_name.is_empty() { "?" } else { &jam.host_name },
        if jam.is_host { "our account hosts" } else { "we're a guest" },
        jam.members.len(),
        jam.members.iter().map(|m| m.name.as_str()).take(10).collect::<Vec<_>>().join(", "),
    )
}

/// Top-level keys of a push and of its session (names only) for the log.
pub(crate) fn payload_keys(v: &Value) -> String {
    let keys = |v: &Value| v.as_object().map(|o| o.keys().take(40).cloned().collect::<Vec<_>>().join(",")).unwrap_or_default();
    format!("[{}] session [{}]", keys(v), field(v, &["session"]).map(keys).unwrap_or_default())
}

fn device(session: &Session) -> Result<String, CoreError> {
    let id = session.device_id();
    segment(&id, "device id").map(str::to_owned)
}

async fn current(session: &Session) -> Result<Option<JamInfo>, CoreError> {
    let device = device(session)?;
    let path = format!("/social-connect/v2/sessions/current?local_device_id={device}");
    Ok(request(session, Method::GET, &path, None).await?.as_ref().and_then(parse))
}

/// The invite (QR, copy, share) of one join token. Re-generating it on every re-read (every push,
/// ~50 s) gave a different spotify.link each time, so the QR changed under the camera; now one
/// dispenser call per join token, again after [SHARE_LINK_TTL] (or [SHARE_LINK_RETRY] after a
/// failure, which keeps the open.spotify.com link meanwhile).
struct ShareLink {
    token: String,
    url: String,
    at: std::time::Instant,
    ttl: std::time::Duration,
}

static SHARE_LINK: tokio::sync::Mutex<Option<ShareLink>> = tokio::sync::Mutex::const_new(None);
const SHARE_LINK_TTL: std::time::Duration = std::time::Duration::from_secs(6 * 3600);
const SHARE_LINK_RETRY: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// First characters of a token or link code for logs: enough to tell them apart, not to join.
pub(crate) fn token_prefix(token: &str) -> String {
    format!("{}…", token.chars().take(4).collect::<String>())
}

/// "spotify.link/j0WH…" / "open.spotify.com/socialsession/0SXW…" for logs.
fn link_for_log(url: &str) -> String {
    let url = url.trim_start_matches("https://");
    match url.rsplit_once('/') {
        Some((head, tail)) => format!("{head}/{}", token_prefix(tail)),
        None => token_prefix(url),
    }
}

/// shareable_url when it's an https spotify.link / open.spotify.com link.
fn shareable_url(result: &Value) -> Option<&str> {
    let url = str_of(result, &["shareable_url", "shareableUrl"])?;
    let parsed = http::Uri::try_from(url).ok()?;
    let host = parsed.host().unwrap_or_default();
    (parsed.scheme_str() == Some("https") && matches!(host, "spotify.link" | "open.spotify.com")).then_some(url)
}

/// Short spotify.link invite (like Spotify's share sheet; opens the Spotify app at
/// socialsession/<token>, browsers land on open.spotify.com/socialsession/<token>); keeps
/// open.spotify.com/socialsession/<token> when the dispenser fails.
async fn with_share_link(session: &Session, mut jam: JamInfo) -> JamInfo {
    let Some(token) = jam.invite_url.strip_prefix(SHARE_BASE).map(str::to_owned) else { return jam };
    // Held across the request: concurrent re-reads (push + watcher) wait and reuse the answer.
    let mut cache = SHARE_LINK.lock().await;
    if let Some(c) = cache.as_ref().filter(|c| c.token == token && c.at.elapsed() < c.ttl) {
        log::debug!("jam share link: reusing {} for join token {}", link_for_log(&c.url), token_prefix(&token));
        jam.invite_url = c.url.clone();
        return jam;
    }
    let why = match cache.as_ref() {
        None => "first for this process",
        Some(c) if c.token != token => "join token changed",
        Some(c) if c.url.starts_with(SHARE_BASE) => "retry after failure",
        Some(_) => "expired",
    };
    let body = json!({
        "spotify_uri": format!("spotify:socialsession:{token}"),
        "custom_data": [{"key":"ssp","value":"1"},{"key":"app_destination","value":"socialsession"}],
        "link_preview": {"image_url": format!("https://shareables.scdn.co/publish/socialsession/{token}")},
        "utm_parameters": {"utm_medium":"share-link","utm_source":"share-options-sheet"}
    });
    let opts = Opts { quiet: true, ..Opts::default() }; // the outcome is logged below
    let answer = request_with(session, Method::POST, "/url-dispenser/v1/generate-url", Some(body), opts).await;
    let (url, ttl) = match &answer {
        Ok(Some(result)) => match shareable_url(result) {
            Some(url) => {
                log::info!("jam share link ({why}): ok, {} for join token {}", link_for_log(url), token_prefix(&token));
                (url.to_owned(), SHARE_LINK_TTL)
            }
            None => {
                let keys: Vec<&str> = result.as_object().map(|o| o.keys().map(String::as_str).take(10).collect()).unwrap_or_default();
                log::warn!("jam share link ({why}): no usable shareable_url (keys {keys:?}), invite stays {}", link_for_log(&jam.invite_url));
                (jam.invite_url.clone(), SHARE_LINK_RETRY)
            }
        },
        Ok(None) => {
            log::warn!("jam share link ({why}): empty answer, invite stays {}", link_for_log(&jam.invite_url));
            (jam.invite_url.clone(), SHARE_LINK_RETRY)
        }
        // request_with logged the error itself.
        Err(_) => {
            log::info!("jam share link ({why}): dispenser failed, invite stays {}", link_for_log(&jam.invite_url));
            (jam.invite_url.clone(), SHARE_LINK_RETRY)
        }
    };
    jam.invite_url = url.clone();
    *cache = Some(ShareLink { token, url, at: std::time::Instant::now(), ttl });
    jam
}

pub async fn get(session: &Session) -> Result<Option<JamInfo>, CoreError> {
    Ok(match current(session).await? {
        Some(jam) => Some(with_share_link(session, jam).await),
        None => None,
    })
}

pub async fn start(session: &Session) -> Result<JamInfo, CoreError> {
    let device = device(session)?;
    let path = format!("/social-connect/v2/sessions/current_or_new?activate=true&local_device_id={device}&type=REMOTE");
    let response = request(session, Method::GET, &path, None).await.map_err(|e| match e {
        CoreError::Auth { msg } => CoreError::Auth { msg: format!("Spotify refused to start a Jam (Premium needed?): {msg}") },
        e => e,
    })?;
    let mut jam = response.as_ref().and_then(parse).ok_or_else(|| CoreError::other("Spotify returned no Jam"))?;
    // The create answer can be the short form (no members): read it again in full.
    if jam.members.is_empty() {
        if let Ok(Some(full)) = current(session).await {
            jam = full;
        }
    }
    jam.is_host = true;
    jam.listening_here = true;
    Ok(with_share_link(session, jam).await)
}

pub async fn preview(session: &Session, invite: &str) -> Result<JamPreview, CoreError> {
    let token = parse_join_token(invite)?;
    let path = format!("/social-connect/v2/sessions/info/{token}");
    let value = request(session, Method::GET, &path, None)
        .await?
        .ok_or_else(|| CoreError::NotFound { msg: "Jam has ended or the invite is invalid".into() })?;
    if bool_of(&value, &["active"]) == Some(false) {
        return Err(CoreError::NotFound { msg: "Jam has ended".into() });
    }
    let owner = str_of(&value, &["session_owner_id", "sessionOwnerId"]).unwrap_or_default();
    let members = members(&value, owner);
    Ok(JamPreview {
        token,
        host_name: members.iter().find(|m| m.is_host).map(|m| m.name.clone()).unwrap_or_default(),
        members,
    })
}

/// listen_here: play the Jam on this device (LISTEN_AND_CONTROL), else control the host's
/// speaker (CONTROL). Spotify refuses the first to free accounts (403): falls back to CONTROL.
pub async fn join(session: &Session, invite: &str, listen_here: bool) -> Result<JamInfo, CoreError> {
    join_direct(session, invite, listen_here, JamJoinType::Deeplinking).await
}

/// join with how the Jam was found. host_approval (resolve's join option): send a join request
/// (approval_request/join) instead; the host accepts or rejects it (join_request_updates push).
pub async fn join_as(
    session: &Session,
    invite: &str,
    listen_here: bool,
    join_type: JamJoinType,
    host_approval: bool,
) -> Result<JamJoinOutcome, CoreError> {
    if !host_approval {
        return Ok(JamJoinOutcome::Joined { jam: join_direct(session, invite, listen_here, join_type).await? });
    }
    let token = parse_join_token(invite)?;
    let device = device(session)?;
    let join_type = join_type.as_str();
    let modes: &[&str] = if listen_here { &["LISTEN_AND_CONTROL", "CONTROL"] } else { &["CONTROL"] };
    let mut last = CoreError::other("join request not tried");
    for mode in modes {
        let body = json!({
            "join_token": token,
            "join_type": join_type,
            "playback_control": mode,
            "local_device_id": device,
            "join_attempt_id": uuid::Uuid::new_v4().to_string(),
        });
        match request_with(session, Method::POST, "/social-connect/v2/sessions/approval_request/join", Some(body), BARE_ONCE).await {
            Ok(_) => {
                log::info!("jam join request ({join_type}) as {mode}: waiting for host approval");
                return Ok(JamJoinOutcome::WaitingForApproval);
            }
            Err(CoreError::NotFound { .. }) => {
                return Err(CoreError::NotFound { msg: "Jam has ended or the invite is invalid".into() });
            }
            Err(e) => {
                log::warn!("jam join request ({join_type}) as {mode}: {e}");
                last = e;
            }
        }
    }
    Err(last)
}

async fn join_direct(session: &Session, invite: &str, listen_here: bool, join_type: JamJoinType) -> Result<JamInfo, CoreError> {
    let join_type = join_type.as_str();
    let token = parse_join_token(invite)?;
    let device = device(session)?;
    let modes: &[&str] = if listen_here { &["LISTEN_AND_CONTROL", "CONTROL"] } else { &["CONTROL"] };
    let mut last = CoreError::other("join not tried");
    for mode in modes {
        let body = json!({
            "join_token": token,
            "join_type": join_type,
            "playback_control": mode,
            "local_device_id": device,
            "join_attempt_id": uuid::Uuid::new_v4().to_string(),
            "permission_mode": "FULL",
        });
        let mut r = request(session, Method::POST, "/social-connect/v3/sessions/join", Some(body)).await;
        if matches!(r, Err(CoreError::NotFound { .. })) {
            // v3 404'd on a Jam whose info/<token> answered (2026-11-24); other clients join via v2.
            log::info!("jam join ({join_type}) as {mode}: v3 404, trying v2 join/<token>");
            let path = format!(
                "/social-connect/v2/sessions/join/{token}?playback_control={mode}&join_type={join_type}&local_device_id={device}"
            );
            r = request(session, Method::POST, &path, None).await;
        }
        match r {
            Ok(v) => {
                let mut jam = v.as_ref().and_then(parse).or(current(session).await?)
                    .ok_or_else(|| CoreError::other("Spotify returned no Jam after joining"))?;
                jam.listening_here = *mode == "LISTEN_AND_CONTROL";
                return Ok(with_share_link(session, jam).await);
            }
            Err(CoreError::NotFound { .. }) => {
                return Err(CoreError::NotFound { msg: "Jam has ended or the invite is invalid".into() });
            }
            Err(e) => {
                log::warn!("jam join ({join_type}) as {mode}: {e}");
                last = e;
            }
        }
    }
    Err(last)
}

async fn expect(session: &Session, expected_id: &str) -> Result<JamInfo, CoreError> {
    let id = segment(expected_id, "session id")?;
    let jam = current(session).await?.ok_or_else(|| CoreError::NotFound { msg: "not in a Jam".into() })?;
    if jam.session_id != id {
        return Err(CoreError::other("Jam changed; refresh and try again"));
    }
    Ok(jam)
}

/// Leave as a guest, end for everyone as the host. 404: already gone.
pub async fn leave(session: &Session, expected_id: &str) -> Result<(), CoreError> {
    let jam = match expect(session, expected_id).await {
        Err(CoreError::NotFound { .. }) => return Ok(()),
        r => r?,
    };
    let id = &jam.session_id;
    let r = if jam.is_host {
        request(session, Method::DELETE, &format!("/social-connect/v3/sessions/{id}"), None).await
    } else {
        request(session, Method::POST, &format!("/social-connect/v3/sessions/{id}/leave"), None).await
    };
    match r {
        Ok(_) | Err(CoreError::NotFound { .. }) => Ok(()),
        Err(e) => Err(e),
    }
}

pub async fn set_queue_only(session: &Session, expected_id: &str, queue_only: bool) -> Result<(), CoreError> {
    let jam = expect(session, expected_id).await?;
    if !jam.is_host {
        return Err(CoreError::other("only the Jam host can change permissions"));
    }
    let mode = if queue_only { "enabled" } else { "disabled" };
    request(session, Method::PUT, &format!("/social-connect/v2/sessions/current/queue_only_mode/{mode}"), None).await?;
    Ok(())
}

pub async fn kick(session: &Session, expected_id: &str, member_id: &str) -> Result<(), CoreError> {
    let member = segment(member_id, "member id")?;
    let jam = expect(session, expected_id).await?;
    if !jam.is_host {
        return Err(CoreError::other("only the Jam host can remove people"));
    }
    if !jam.members.iter().any(|m| m.id == member && !m.is_current_user) {
        return Err(CoreError::other("that person already left the Jam"));
    }
    let id = &jam.session_id;
    request(session, Method::POST, &format!("/social-connect/v3/sessions/{id}/member/{member}/kick"), None).await?;
    Ok(())
}

/// A guest's player command, sent to the Jam (which relays it to every device) instead of
/// the local player. Pause/resume stay local; volume isn't a Jam command.
pub async fn command(session: &Session, session_id: &str, cmd: &RemoteCommand) -> Result<(), CoreError> {
    let id = segment(session_id, "session id")?;
    if matches!(cmd, RemoteCommand::Volume { .. }) {
        return Err(CoreError::other("volume is not a Jam command"));
    }
    let device = device(session)?;
    let mut body = command_json(cmd)?;
    body["command"]["logging_params"]["device_identifier"] = json!(device);
    request(session, Method::POST, &format!("/social-connect/v2/sessions/{id}/commands/from/{device}"), Some(body)).await?;
    Ok(())
}

fn field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|k| v.get(*k)).filter(|x| !x.is_null())
}

fn text(v: &Value, keys: &[&str], max: usize) -> String {
    str_of(v, keys).unwrap_or_default().chars().take(max).collect()
}

/// {"token": "..."} or a plain string.
fn token_of(v: &Value, keys: &[&str]) -> String {
    field(v, keys)
        .and_then(|t| t.as_str().or_else(|| str_of(t, &["token"])))
        .unwrap_or_default()
        .chars()
        .take(512)
        .collect()
}

fn array<'a>(v: Option<&'a Value>, keys: &[&str]) -> impl Iterator<Item = &'a Value> {
    v.and_then(|v| field(v, keys)).and_then(Value::as_array).into_iter().flatten().take(100)
}

/// "BROADCAST_ON" etc. (proto enum names); anything else is Unknown.
fn broadcast_status(v: &Value) -> JamBroadcastStatus {
    match str_of(v, &["broadcast_status", "broadcastStatus"]).map(|s| s.trim_start_matches("BROADCAST_")) {
        Some("ON") => JamBroadcastStatus::On,
        Some("OFF") => JamBroadcastStatus::Off,
        Some("UNAVAILABLE") => JamBroadcastStatus::Unavailable,
        _ => JamBroadcastStatus::Unknown,
    }
}

/// One DeviceBroadcastStatus (REST snake_case, pushes camelCase).
fn parse_broadcast(v: &Value) -> JamBroadcast {
    JamBroadcast {
        status: broadcast_status(v),
        device_id: text(v, &["device_id", "deviceId"], 128),
        device_name: text(v, &["device_name", "deviceName"], 200),
        mdns_token: token_of(v, &["mdns_token", "mdnsToken"]),
        social_radar_token: token_of(v, &["social_radar_token", "socialRadarToken"]),
        link_token: token_of(v, &["link_token", "linkToken"]),
        is_this_device: false,
    }
}

/// request_queue {pending_requests: [...]} (or the bare list).
fn parse_requests(queue: Option<&Value>) -> Vec<JamJoinRequest> {
    let list = match queue {
        Some(Value::Array(a)) => a.iter().take(100).collect::<Vec<_>>(),
        q => array(q, &["pending_requests", "pendingRequests"]).collect(),
    };
    list.into_iter()
        .map(|r| JamJoinRequest {
            username: text(r, &["requester_username", "requesterUsername", "username"], 128),
            playback_control: text(r, &["playback_control", "playbackControl"], 64),
            join_type: text(r, &["join_type", "joinType"], 64),
            request_type: text(r, &["request_type", "requestType"], 64),
        })
        .filter(|r| !r.username.is_empty())
        .collect()
}

pub(crate) fn parse_status(v: &Value) -> JamStatus {
    let active = field(v, &["active_join_request", "activeJoinRequest"]);
    JamStatus {
        broadcast: field(v, &["device_broadcast_status", "deviceBroadcastStatus"]).map(parse_broadcast).unwrap_or_default(),
        join_requests: parse_requests(field(v, &["request_queue", "requestQueue"])),
        waiting_for_approval: active.is_some_and(|a| a.as_object().is_some_and(|o| !o.is_empty())),
        session: field(v, &["session"]).and_then(parse),
    }
}

pub(crate) fn parse_resolved(v: &Value) -> Vec<NearbyJam> {
    array(Some(v), &["resolved_jams", "resolvedJams"])
        .filter_map(|r| {
            let jam = field(r, &["available_jam", "availableJam"]).unwrap_or(&Value::Null);
            let join_token = token_of(jam, &["join_token", "joinToken"]);
            if join_token.is_empty() {
                log::debug!("jam resolve: resolved Jam without join token skipped");
                return None;
            }
            let members: Vec<&Value> = array(Some(jam), &["available_members", "availableMembers"]).collect();
            let name = |m: &Value| -> String {
                str_of(m, &["display_name", "displayName", "username"]).unwrap_or("Spotify user").chars().take(200).collect()
            };
            let device = field(jam, &["playback_device_info", "playbackDeviceInfo"]).unwrap_or(&Value::Null);
            let visibility = field(r, &["visibility"]).unwrap_or(&Value::Null);
            let join_options: Vec<JamJoinOption> = array(Some(r), &["join_options", "joinOptions"])
                .map(|o| JamJoinOption {
                    playback_control: text(o, &["playback_control", "playbackControl"], 64),
                    host_approval_required: field(o, &["host_approval", "hostApproval"])
                        .and_then(|h| bool_of(h, &["required"]))
                        .unwrap_or(false),
                    listen_mode_available: field(o, &["listen_mode", "listenMode"])
                        .and_then(|h| bool_of(h, &["available"]))
                        .unwrap_or(false),
                })
                .collect();
            Some(NearbyJam {
                join_token,
                host_name: members
                    .iter()
                    .find(|m| bool_of(m, &["is_host", "isHost"]) == Some(true))
                    .map(|m| name(m))
                    .unwrap_or_default(),
                member_names: members.iter().map(|m| name(m)).collect(),
                device_id: text(device, &["device_id", "deviceId"], 128),
                device_name: text(device, &["device_name", "deviceName"], 200),
                device_type: text(device, &["device_type", "deviceType"], 64),
                matched_tokens: array(Some(r), &["resolved_token", "resolvedToken", "resolved_tokens", "resolvedTokens"])
                    .map(|t| JamToken {
                        discovery_method: text(t, &["discovery_method", "discoveryMethod"], 64),
                        token: token_of(t, &["token"]),
                    })
                    .collect(),
                needs_host_approval: join_options.iter().any(|o| o.host_approval_required),
                join_options,
                nudge: bool_of(visibility, &["nudge"]).unwrap_or(false),
                invite_notification: bool_of(visibility, &["invite_notification", "inviteNotification"]).unwrap_or(false),
            })
        })
        .collect()
}

/// A dealer push under hm://social-connect/.
pub(crate) enum SocialPush {
    SessionUpdate,
    Broadcast(JamBroadcast),
    JoinRequests { status: String, requests: Vec<JamJoinRequest> },
    /// Not handled; the path (no query) for the log.
    Other(String),
}

/// Classified by the last path segment: v1/v2 and with or without hm:// alike. Broadcast:
/// deviceBroadcastStatus, else our entry in deviceBroadcastStatuses.
pub(crate) fn social_push(uri: &str, v: &Value, me: &str) -> SocialPush {
    let path = uri.split('?').next().unwrap_or(uri);
    let path = path.strip_prefix("hm://").unwrap_or(path).trim_end_matches('/');
    match path.rsplit('/').next().unwrap_or_default() {
        "session_update" => SocialPush::SessionUpdate,
        "broadcast_status_update" => {
            let own = field(v, &["deviceBroadcastStatus", "device_broadcast_status"]).or_else(|| {
                let all: Vec<&Value> = array(Some(v), &["deviceBroadcastStatuses", "device_broadcast_statuses"]).collect();
                all.iter().find(|b| str_of(b, &["deviceId", "device_id"]) == Some(me)).or(all.first()).copied()
            });
            let mut b = own.map(parse_broadcast).unwrap_or_default();
            b.is_this_device = !me.is_empty() && b.device_id == me;
            SocialPush::Broadcast(b)
        }
        "join_request_updates" => SocialPush::JoinRequests {
            status: text(v, &["request_status", "requestStatus"], 64),
            requests: parse_requests(field(v, &["request_queue", "requestQueue"])),
        },
        _ => SocialPush::Other(path.chars().take(200).collect()),
    }
}

/// Broadcast state, tokens, join requests and session of a device ("" = ours).
pub async fn status(session: &Session, device_id: &str) -> Result<JamStatus, CoreError> {
    let device = if device_id.is_empty() { device(session)? } else { segment(device_id, "device id")?.to_owned() };
    let path = format!("/social-connect/v2/devices/{device}/jam_status");
    let mut status = request_with(session, Method::GET, &path, None, BARE).await?.as_ref().map(parse_status).unwrap_or_default();
    status.broadcast.is_this_device = status.broadcast.device_id == device || (device_id.is_empty() && status.broadcast.device_id.is_empty());
    log::debug!(
        "jam status: broadcast {:?}, {} join requests, waiting {}, session {}",
        status.broadcast.status,
        status.join_requests.len(),
        status.waiting_for_approval,
        status.session.is_some()
    );
    Ok(status)
}

/// "Auto-invite people nearby" for a device: target_id "" = ours (device_type "SMARTPHONE" like
/// our Connect device), else the device our Jam plays on (Chromecast; unverified, sent without
/// device_type). Required body fields unverified (web sends status + device id). Spotify confirms
/// with a broadcast_status_update push; the caller reconciles with that, not with this answer.
pub async fn set_broadcast(session: &Session, enabled: bool, target_id: &str, device_name: &str) -> Result<(), CoreError> {
    let ours = device(session)?;
    let device = if target_id.is_empty() { ours.clone() } else { segment(target_id, "device id")?.to_owned() };
    let status = if enabled { "BROADCAST_ON" } else { "BROADCAST_OFF" };
    let path = format!("/social-connect/v2/devices/set_broadcast_status?interaction_id={}", uuid::Uuid::new_v4());
    let mut entry = json!({
        "broadcast_status": status,
        "device_id": device,
        "device_name": device_name,
    });
    if device == ours {
        entry["device_type"] = json!("SMARTPHONE");
    }
    let target = if device == ours { "this device".to_owned() } else { format!("{device_name} ({device})") };
    request_with(session, Method::POST, &path, Some(json!({"device_broadcast_status": entry})), Opts { quiet: true, ..BARE_ONCE })
        .await?;
    log::info!("jam broadcast -> {status} for {target}: accepted, waiting for Spotify's push");
    Ok(())
}

fn valid_token(t: &JamToken) -> bool {
    !t.token.is_empty()
        && t.token.len() <= 512
        && !t.token.chars().any(char::is_control)
        && !t.discovery_method.is_empty()
        && t.discovery_method.len() <= 64
        && t.discovery_method.bytes().all(|b| b.is_ascii_uppercase() || b == b'_')
}

/// Jams behind discovered tokens. No tokens: no request.
pub async fn resolve(session: &Session, tokens: &[JamToken]) -> Result<Vec<NearbyJam>, CoreError> {
    let (valid, invalid): (Vec<&JamToken>, Vec<&JamToken>) = tokens.iter().partition(|t| valid_token(t));
    if !invalid.is_empty() {
        log::debug!("jam resolve: {} invalid tokens dropped", invalid.len());
    }
    if valid.is_empty() {
        log::debug!("jam resolve: no tokens, no request");
        return Ok(Vec::new());
    }
    let methods: Vec<&str> = valid.iter().take(50).map(|t| t.discovery_method.as_str()).collect();
    let body = json!({"tokens": valid.iter().take(50)
        .map(|t| json!({"token": t.token, "discovery_method": t.discovery_method, "tags": {}}))
        .collect::<Vec<_>>()});
    // Read-only and repeated (every scan): retries fine, DEBUG.
    let opts = Opts { quiet: true, ..BARE };
    let jams = request_with(session, Method::POST, "/social-connect/v1/token/resolve", Some(body), opts)
        .await?
        .as_ref()
        .map(parse_resolved)
        .unwrap_or_default();
    log::debug!("jam resolve {} tokens ({}) -> {} Jams", methods.len(), methods.join(","), jams.len());
    Ok(jams)
}

fn username_arg(username: &str) -> Result<&str, CoreError> {
    let u = username.trim();
    (!u.is_empty() && u.len() <= 128 && !u.chars().any(char::is_control))
        .then_some(u)
        .ok_or_else(|| CoreError::other("invalid username"))
}

async fn approval(session: &Session, action: &str, body: Value) -> Result<(), CoreError> {
    let path = format!("/social-connect/v2/sessions/approval_request/{action}");
    request_with(session, Method::POST, &path, Some(body), BARE_ONCE).await?;
    Ok(())
}

/// Host: let a pending guest in.
pub async fn accept_request(session: &Session, username: &str) -> Result<(), CoreError> {
    let username = username_arg(username)?;
    let device = device(session)?;
    approval(session, "accept", json!({"username": username, "local_device_id": device})).await
}

pub async fn reject_request(session: &Session, username: &str) -> Result<(), CoreError> {
    let username = username_arg(username)?;
    approval(session, "reject", json!({"username": username})).await
}

pub async fn reject_all_requests(session: &Session) -> Result<(), CoreError> {
    approval(session, "reject_all", json!({})).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn join_tokens() {
        for link in [
            "spotify:socialsession:AbC123",
            "https://open.spotify.com/socialsession/AbC123?si=x",
            "https://open.spotify.com/intl-nl/socialsession/AbC123",
            "hm://social-connect/v2/sessions/join/AbC123",
            " AbC123 ",
        ] {
            assert_eq!(parse_join_token(link).unwrap(), "AbC123", "{link}");
        }
        assert!(parse_join_token("../bad").is_err());
        assert!(parse_join_token("https://evil.example/socialsession/abc").is_err());
        assert!(parse_join_token("https://spotify.link/x").is_err());
    }

    #[test]
    fn redacts_tokens() {
        assert_eq!(redact("/social-connect/v2/sessions/join/AbC?local_device_id=d"), "/social-connect/v2/sessions/join/<token>");
        assert_eq!(redact("/social-connect/v2/sessions/info/AbC"), "/social-connect/v2/sessions/info/<token>");
        assert_eq!(redact("/social-connect/v3/sessions/join"), "/social-connect/v3/sessions/join");
        assert_eq!(redact("/social-connect/v2/devices/abc/jam_status"), "/social-connect/v2/devices/<device>/jam_status");
        assert_eq!(redact("/social-connect/v2/devices/set_broadcast_status?interaction_id=x"), "/social-connect/v2/devices/set_broadcast_status");
    }

    /// Trimmed from a live GET sessions/current (other project's capture, 2026-10), ids invented.
    #[test]
    fn parses_host_session() {
        let v = json!({"session_id":"f663581b","join_session_token":"tok123",
            "join_session_url":"hm://social-connect/v2/sessions/join/tok123",
            "session_owner_id":"u1","session_members":[
              {"id":"u1","username":"me","display_name":"Me","image_url":"","is_listening":true,"is_controlling":true,
               "playbackControl":"LISTEN_AND_CONTROL","is_current_user":true},
              {"id":"u2","username":"guest","display_name":"","image_url":"http://i.scdn.co/image/abc","is_listening":true}],
            "is_session_owner":true,"hostActiveDeviceId":"dev","maxMemberCount":32,"active":true,"queue_only_mode":true});
        let jam = parse(&v).unwrap();
        assert!(jam.is_host && jam.listening_here && jam.queue_only_mode);
        assert_eq!(jam.invite_url, "https://open.spotify.com/socialsession/tok123");
        assert_eq!(jam.host_name, "Me");
        assert_eq!(jam.members[1].name, "guest", "no display name: username");
        assert_eq!(jam.members[1].username, "guest");
        assert_eq!(jam.members[1].image_url, "https://i.scdn.co/image/abc");
        assert_eq!(jam.max_member_count, 32);
        assert_eq!(jam.host_device_id, "dev");
    }

    #[test]
    fn parses_guest_push() {
        let v = json!({"sessionId":"s1","joinSessionToken":"t","sessionOwnerId":"h","isSessionOwner":false,
            "sessionMembers":[{"id":"h","displayName":"Host"},
              {"id":"me","displayName":"Me","isCurrentUser":true,"playbackControl":"CONTROL"}]});
        let jam = parse(&v).unwrap();
        assert!(!jam.is_host && !jam.listening_here);
        assert_eq!(jam.host_name, "Host");
    }

    #[test]
    fn empty_and_inactive_sessions_are_absent() {
        assert!(parse(&Value::Null).is_none());
        assert!(parse(&json!({"session_id":"s", "active":false})).is_none());
        assert!(parse(&json!({})).is_none());
    }

    #[test]
    fn guest_command_names_the_device() {
        let mut body = command_json(&RemoteCommand::SkipNext).unwrap();
        body["command"]["logging_params"]["device_identifier"] = json!("d");
        assert_eq!(body["command"]["endpoint"], "skip_next");
        assert_eq!(body["command"]["logging_params"]["device_identifier"], "d");
    }

    /// Shapes from the APK models + live jam_status / token/resolve (2026-12), values invented.
    #[test]
    fn parses_jam_status() {
        let v = json!({
            "device_broadcast_status": {"timestamp": "1", "broadcast_status": "BROADCAST_ON", "device_id": "d1",
                "device_name": "Fastify (Pixel)", "device_type": "SMARTPHONE",
                "output_device_info": {"device_name": "x"}, "mdns_token": {"token": "m1"},
                "social_radar_token": {"token": "r1"}, "link_token": {"token": "l1"}},
            "session": {"session_id": "s1", "join_session_token": "t", "session_owner_id": "u1",
                "session_members": [{"id": "u1", "display_name": "Me", "is_current_user": true}],
                "is_session_owner": true, "wifi_broadcast": true, "initialSessionType": "IN_PERSON",
                "host_device_info": {"device_id": "d1", "device_name": "Phone", "device_type": "SMARTPHONE", "is_group": false}},
            "active_join_request": null,
            "request_queue": {"pending_requests": [
                {"requester_username": "guest", "playback_control": "CONTROL", "join_type": "discovered_device", "request_type": "JOIN"},
                {"playback_control": "CONTROL"}]},
            "device_broadcast_statuses": []
        });
        let st = parse_status(&v);
        assert_eq!(st.broadcast.status, JamBroadcastStatus::On);
        assert_eq!((st.broadcast.mdns_token.as_str(), st.broadcast.social_radar_token.as_str(), st.broadcast.link_token.as_str()), ("m1", "r1", "l1"));
        assert_eq!(st.broadcast.device_name, "Fastify (Pixel)");
        assert_eq!(st.join_requests.len(), 1, "no username: dropped");
        assert_eq!(st.join_requests[0].username, "guest");
        assert_eq!(st.join_requests[0].join_type, "discovered_device");
        assert!(!st.waiting_for_approval);
        let jam = st.session.unwrap();
        assert!(jam.is_host);
        assert_eq!(jam.host_device_name, "Phone");
    }

    /// Unknown device (live): only a link token, UNAVAILABLE.
    #[test]
    fn parses_minimal_jam_status() {
        let st = parse_status(&json!({"device_broadcast_status": {"broadcast_status": "BROADCAST_UNAVAILABLE",
            "link_token": {"token": "l"}}, "active_join_request": {"join_token": "x"}}));
        assert_eq!(st.broadcast.status, JamBroadcastStatus::Unavailable);
        assert_eq!(st.broadcast.link_token, "l");
        assert!(st.broadcast.mdns_token.is_empty() && st.session.is_none() && st.join_requests.is_empty());
        assert!(st.waiting_for_approval);
        let empty = parse_status(&json!({}));
        assert_eq!(empty.broadcast.status, JamBroadcastStatus::Unknown);
        assert_eq!(parse_status(&json!({"device_broadcast_status": {"broadcast_status": "SOMETHING_NEW"}})).broadcast.status, JamBroadcastStatus::Unknown);
    }

    #[test]
    fn parses_resolved_jams() {
        let v = json!({"resolved_jams": [
            {"available_jam": {"join_token": {"token": "jt1"},
                "available_members": [{"username": "g", "display_name": "Guest", "is_host": false, "is_anonymous": false},
                    {"username": "h", "display_name": "Host", "is_host": true}, {"username": "anon", "is_anonymous": true}],
                "playback_device_info": {"device_id": "dev", "device_name": "Kitchen", "device_type": "SPEAKER", "is_group": false},
                "capabilities": {"block_host": false}},
             "visibility": {"nudge": true, "persistent_surface": false, "invite_notification": true},
             "resolved_token": [{"discovery_method": "MDNS", "token": "m1"}],
             "join_options": [{"playback_control": "CONTROL", "host_approval": {"required": true}, "listen_mode": {"available": false}},
                 {"playback_control": "LISTEN_AND_CONTROL", "listen_mode": {"available": true}}],
             "correlation_id": "c"},
            {"available_jam": {}, "visibility": {}},
            {"available_jam": {"join_token": "jt2"}}
        ]});
        let jams = parse_resolved(&v);
        assert_eq!(jams.len(), 2, "no join token: skipped");
        let j = &jams[0];
        assert_eq!(j.join_token, "jt1");
        assert_eq!(j.host_name, "Host");
        assert_eq!(j.member_names, ["Guest", "Host", "anon"]);
        assert_eq!((j.device_id.as_str(), j.device_name.as_str(), j.device_type.as_str()), ("dev", "Kitchen", "SPEAKER"));
        assert_eq!(j.matched_tokens, [JamToken { discovery_method: "MDNS".into(), token: "m1".into() }]);
        assert!(j.needs_host_approval && j.nudge && j.invite_notification);
        assert_eq!(j.join_options.len(), 2);
        assert!(j.join_options[1].listen_mode_available && !j.join_options[1].host_approval_required);
        let bare = &jams[1];
        assert_eq!(bare.join_token, "jt2");
        assert!(bare.host_name.is_empty() && bare.member_names.is_empty() && !bare.needs_host_approval);
        assert!(parse_resolved(&json!({})).is_empty());
        assert!(parse_resolved(&Value::Null).is_empty());
    }

    #[test]
    fn classifies_social_pushes() {
        let b = json!({"deviceBroadcastStatus": {"broadcastStatus": "BROADCAST_OFF", "deviceId": "me", "mdnsToken": {"token": "m"}}});
        for uri in ["hm://social-connect/v2/broadcast_status_update", "social-connect/v1/broadcast_status_update/"] {
            match social_push(uri, &b, "me") {
                SocialPush::Broadcast(x) => assert_eq!((x.status, x.mdns_token.as_str(), x.is_this_device), (JamBroadcastStatus::Off, "m", true)),
                _ => panic!("{uri}"),
            }
        }
        let list = json!({"deviceBroadcastStatuses": [{"deviceId": "other", "broadcastStatus": "BROADCAST_OFF"},
            {"deviceId": "me", "broadcastStatus": "BROADCAST_ON"}]});
        assert!(matches!(social_push("hm://social-connect/v2/broadcast_status_update", &list, "me"),
            SocialPush::Broadcast(JamBroadcast { status: JamBroadcastStatus::On, .. })));
        let cast = json!({"deviceBroadcastStatus": {"broadcastStatus": "BROADCAST_ON", "deviceId": "cc", "deviceName": "Chromecast HD"}});
        match social_push("hm://social-connect/v2/broadcast_status_update", &cast, "me") {
            SocialPush::Broadcast(x) => assert_eq!((x.is_this_device, x.device_name.as_str()), (false, "Chromecast HD")),
            _ => panic!(),
        }
        let j = json!({"request_status": "PENDING", "request_queue": {"pending_requests": [{"requester_username": "g"}]}});
        match social_push("hm://social-connect/v2/join_request_updates?x=1", &j, "me") {
            SocialPush::JoinRequests { status, requests } => assert_eq!((status.as_str(), requests.len()), ("PENDING", 1)),
            _ => panic!(),
        }
        assert!(matches!(social_push("hm://social-connect/v2/session_update", &Value::Null, "me"), SocialPush::SessionUpdate));
        assert!(matches!(social_push("hm://social-connect/v2/upsell_messages", &Value::Null, "me"),
            SocialPush::Other(p) if p == "social-connect/v2/upsell_messages"));
    }

    #[test]
    fn share_link_logging_and_validation() {
        assert_eq!(link_for_log("https://spotify.link/j0WHqiDFR8b"), "spotify.link/j0WH…");
        assert_eq!(link_for_log("https://open.spotify.com/socialsession/0SXWqsOyptkGnZERlzBEpf"), "open.spotify.com/socialsession/0SXW…");
        assert_eq!(shareable_url(&json!({"shareable_url": "https://spotify.link/abc"})), Some("https://spotify.link/abc"));
        assert_eq!(shareable_url(&json!({"shareable_url": "http://spotify.link/abc"})), None);
        assert_eq!(shareable_url(&json!({"shareable_url": "https://evil.example/abc"})), None);
        assert_eq!(shareable_url(&json!({})), None);
    }

    #[test]
    fn describes_session_pushes() {
        let v = json!({"reason": "NEW_SESSION", "session": {"session_id": "s1", "join_session_token": "t", "session_owner_id": "u1",
            "is_session_owner": true, "hostActiveDeviceId": "cc", "host_device_info": {"device_name": "Chromecast HD"},
            "session_members": [{"id": "u1", "display_name": "Rutger", "is_current_user": true}]}});
        let line = describe_push_session(&v, "me");
        assert!(line.contains("session s1") && line.contains("host Rutger on Chromecast HD cc") && line.contains("our account hosts"), "{line}");
        assert!(!line.contains("\"t\""), "no join token: {line}");
        assert_eq!(describe_push_session(&json!({"reason": "SESSION_DELETED"}), "me"), "no session in the push");
        assert!(payload_keys(&v).starts_with("[reason,session] session ["), "{}", payload_keys(&v));
    }

    #[test]
    fn token_validation() {
        let t = |m: &str, t: &str| JamToken { discovery_method: m.into(), token: t.into() };
        assert!(valid_token(&t("SOCIAL_RADAR_NEARBY", "abc")));
        assert!(!valid_token(&t("mdns", "abc")));
        assert!(!valid_token(&t("MDNS", "")));
        assert!(!valid_token(&t("MDNS", "a\nb")));
        assert_eq!(JamJoinType::DiscoveredDevice.as_str(), "discovered_device");
    }
}

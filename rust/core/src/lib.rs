//! Fastify core: a thin, cache-first layer over librespot exposed to Kotlin through UniFFI.
//!
//! Kotlin owns UI and playback (Media3). Rust owns the Spotify session (library, search, Connect;
//! never the Web API), audio keys, CDN downloads, decryption and the audio file cache.

mod applog;
mod audio_cache;
mod cast;
mod catalog;
mod collab;
mod connect;
mod edit;
mod error;
mod keystore;
mod jam;
mod library;
pub mod logupload;
mod lyrics;
mod names;
mod normalisation;
mod pathfinder;
pub mod playback;
mod reconnect;
mod shazam;
pub mod sigv4;
mod stream;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use librespot_audio::{AudioDecrypt, AudioFile};
use librespot_core::authentication::Credentials;
use librespot_core::cache::Cache;
use librespot_core::config::SessionConfig;
use librespot_core::{FileId, Session, SpotifyId, SpotifyUri};
use librespot_metadata::audio::AudioFileFormat;
use librespot_metadata::{Metadata, Track};
use tokio::runtime::Runtime;
use tokio::sync::Mutex;

pub use applog::{LogSink, set_log_sink};
pub use catalog::{AlbumPage, ArtistPage};
pub use lyrics::{LyricLine, LyricWord, Lyrics, LyricsSource, LyricsSync};
pub use collab::{CollabMember, PlaylistCollab, UserProfile};
pub use pathfinder::ArtistCity;
pub use connect::{
    ConnectRequest, IncomingRequest, LocalPlayer, RemoteCommand, RemoteDevice, RemoteState,
    RemoteTrack,
};
pub use error::CoreError;
pub use jam::{
    JamBroadcast, JamBroadcastStatus, JamInfo, JamJoinOption, JamJoinOutcome, JamJoinRequest, JamJoinType, JamMember,
    JamPreview, JamSocialEvent, JamSocialKind, JamStatus, JamToken, NearbyJam,
};
pub use normalisation::{NormalisationData, NormalisationGain, NormalisationLevel, is_album_context, normalisation_gain};

/// A Jam push: read the Jam again. reason: Spotify's (YOU_WERE_KICKED, SESSION_DELETED, ...).
/// [FastifyCore::cast_connect] result.
#[derive(uniffi::Record, Clone, Debug)]
pub struct CastLogin {
    /// Connect device id once logged in; "" when `in_use_by` is set.
    pub device_id: String,
    /// Display name (else username) of another account signed in on the receiver; set only
    /// without take_over, nothing was sent to the receiver then.
    pub in_use_by: Option<String>,
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct JamEvent {
    pub version: u64,
    pub reason: String,
}
use keystore::{KeyEntry, KeyStore};
pub use library::{AlbumInfo, ArtistInfo, ArtistRef, PlayedContext, PlaylistInfo, TrackInfo};
pub use stream::TrackStream;

uniffi::setup_scaffolding!();

/// Desktop client id. Same as librespot on Linux; the OAuth token Kotlin obtains is issued for it,
/// and keymaster accepts Web API scopes for it.
pub const KEYMASTER_CLIENT_ID: &str = "65b708073fc0480ea92a077233ca87bd";

/// Preferred formats, best first. All Ogg Vorbis: ExoPlayer plays these natively.
const FORMAT_PREFERENCE: [AudioFileFormat; 3] = [
    AudioFileFormat::OGG_VORBIS_320,
    AudioFileFormat::OGG_VORBIS_160,
    AudioFileFormat::OGG_VORBIS_96,
];

/// Album, playlist + artist search results (pathfinder).
#[derive(uniffi::Record)]
pub struct CatalogSearch {
    pub albums: Vec<AlbumInfo>,
    pub playlists: Vec<PlaylistInfo>,
    pub artists: Vec<ArtistInfo>,
}

/// Audio cache usage (Settings). One file per track.
#[derive(uniffi::Record, Clone, Debug)]
pub struct AudioCacheStats {
    pub files: u64,
    pub bytes: u64,
    pub limit_bytes: u64,
}

#[derive(uniffi::Record)]
pub struct DebugResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

#[derive(uniffi::Record)]
pub struct AccessToken {
    pub token: String,
    pub expires_at_ms: u64,
}

/// Owns the core runtime and shuts it down without blocking when dropped. A plain `Runtime`
/// drop blocks, which tokio refuses (panic "Cannot drop a runtime in a context where blocking is
/// not allowed") when the last `FastifyCore` reference goes away inside async code: the probe's
/// `#[tokio::main]`, or a task on this very runtime that still holds the core.
struct CoreRuntime(Option<Runtime>);

impl std::ops::Deref for CoreRuntime {
    type Target = Runtime;
    fn deref(&self) -> &Runtime {
        // Only None inside drop.
        self.0.as_ref().expect("core runtime used after drop")
    }
}

impl Drop for CoreRuntime {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            log::debug!("core runtime: shutting down (background, in async context: {})",
                tokio::runtime::Handle::try_current().is_ok());
            rt.shutdown_background();
        }
    }
}

#[derive(uniffi::Object)]
pub struct FastifyCore {
    rt: CoreRuntime,
    cache: Cache,
    keys: KeyStore,
    session: Mutex<Option<Session>>,
    device_id: String,
    /// The audio dir of `cache` (`<cache_dir>/audio`).
    audio_dir: PathBuf,
    audio_limit: AtomicU64,
    /// Last known audio cache usage, to tell at startup whether files vanished behind the cache.
    audio_record: audio_cache::Record,
    connect: connect::Hub,
    reconnect: reconnect::Reconnect,
    lyrics_store: lyrics::Store,
    lyrics_providers: lyrics::Providers,
    names: Arc<names::DisplayNames>,
}

#[uniffi::export]
impl FastifyCore {
    /// `files_dir`: persistent storage (credentials, key index).
    /// `cache_dir`: persistent root of the audio file cache (Android: noBackupFilesDir, never
    /// cacheDir, which the OS clears), bounded by `audio_cache_bytes`:
    /// least recently played files are evicted beyond it.
    #[uniffi::constructor]
    pub fn new(
        files_dir: String,
        cache_dir: String,
        audio_cache_bytes: u64,
    ) -> Result<Arc<Self>, CoreError> {
        applog::init();
        let files = PathBuf::from(files_dir);
        let audio = PathBuf::from(cache_dir).join("audio");
        let keys = KeyStore::open(files.join("keys"))?;
        let audio_record = audio_cache::Record::new(files.join("audio-cache.json"));
        // Before migration and the limiter's prune touch the dir.
        audio_cache::check_shrink(&audio_record, audio_cache::scan(&audio), audio_cache_bytes);
        Self::migrate_downloads(&files.join("downloads"), &audio, &keys);
        // Scans the dir (incl. migrated files) and prunes to the limit.
        let cache = Cache::new(
            Some(files.join("credentials")),
            None,
            Some(audio.clone()),
            Some(audio_cache_bytes),
        )
        .map_err(CoreError::other)?;
        let usage = audio_cache::scan(&audio);
        audio_record.save(usage);
        log::debug!(
            "audio cache: {} files, {} MB, limit {} MB",
            usage.files,
            usage.mb(),
            audio_cache_bytes / (1024 * 1024)
        );
        let device_id = keys.device_id()?;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("fastify-core")
            .enable_all()
            .build()
            .map_err(CoreError::other)?;
        Ok(Arc::new(Self {
            rt: CoreRuntime(Some(rt)),
            cache,
            keys,
            session: Mutex::new(None),
            device_id,
            audio_dir: audio,
            audio_limit: AtomicU64::new(audio_cache_bytes),
            audio_record,
            connect: connect::Hub::new(),
            reconnect: reconnect::Reconnect::new(),
            lyrics_store: lyrics::Store::new(&files),
            lyrics_providers: lyrics::Providers::new(&files),
            names: names::DisplayNames::new(&files),
        }))
    }

    /// True when reusable credentials are stored, i.e. no login UI is needed.
    pub fn has_stored_credentials(&self) -> bool {
        self.cache.credentials().is_some()
    }

    /// First login with an OAuth access token (scope `streaming`). Stores reusable credentials.
    /// Returns the canonical username.
    pub async fn login(self: Arc<Self>, access_token: String) -> Result<String, CoreError> {
        let this = self.clone();
        self.rt
            .spawn(async move {
                let session = this
                    .connect_with(Credentials::with_access_token(access_token))
                    .await?;
                Ok(session.username())
            })
            .await
            .map_err(CoreError::other)?
    }

    /// Connect (or reuse the live session) with stored credentials. Cheap when already connected.
    pub async fn connect(self: Arc<Self>) -> Result<String, CoreError> {
        let this = self.clone();
        self.rt
            .spawn(async move { Ok(this.session().await?.username()) })
            .await
            .map_err(CoreError::other)?
    }

    /// Forget credentials and drop the session. Cached audio stays (it is useless without keys,
    /// so the key index is wiped too).
    pub fn logout(&self) -> Result<(), CoreError> {
        if let Some(s) = self.session.blocking_lock().take() {
            self.rt.spawn(retire(s));
        }
        self.keys.clear()?;
        let creds = self.cache_credentials_path();
        if let Some(p) = creds {
            let _ = std::fs::remove_file(p);
        }
        Ok(())
    }

    /// Username of the connected session (connects if needed).
    pub async fn username(self: Arc<Self>) -> Result<String, CoreError> {
        self.connect().await
    }

    /// Raw GET against Spotify's internal API (spclient), e.g. `/playlist/v2/user/x/rootlist`.
    /// Used for diagnostics now and as the base for internal-API library/search.
    /// Recognize a song from 16 kHz mono PCM (Shazam via SongRec's fingerprint). None = no match.
    pub async fn shazam(self: Arc<Self>, pcm: Vec<i16>) -> Result<Option<shazam::ShazamMatch>, CoreError> {
        self.rt.spawn(shazam::recognize(pcm)).await.map_err(CoreError::other)?
    }

    /// Debug: raw pathfinder query (`op`, JSON variables) -> JSON `data`. Probe only.
    pub async fn debug_pathfinder(self: Arc<Self>, op: String, variables: String) -> Result<String, CoreError> {
        let vars: serde_json::Value = serde_json::from_str(&variables).map_err(CoreError::other)?;
        self.with_session(|s| async move {
            Ok(pathfinder::query(&s, &op, vars).await?.to_string())
        })
        .await
    }

    /// Debug: any spclient request, body kept on errors -> (status, body). Probe only.
    pub async fn debug_spclient(
        self: Arc<Self>,
        method: String,
        path: String,
        content_type: Option<String>,
        body: Vec<u8>,
    ) -> Result<DebugResponse, CoreError> {
        let method = http::Method::from_bytes(method.as_bytes()).map_err(CoreError::other)?;
        self.with_session(|s| async move {
            let (status, body) =
                collab::raw(&s, method, &path, content_type.as_deref(), body).await?;
            Ok(DebugResponse { status, body })
        })
        .await
    }

    pub async fn spclient_get(self: Arc<Self>, path: String) -> Result<Vec<u8>, CoreError> {
        let this = self.clone();
        self.rt
            .spawn(async move {
                let session = this.session().await?;
                let body = session
                    .spclient()
                    .request(&http::Method::GET, &path, None, None)
                    .await
                    .map_err(CoreError::from)?;
                Ok(body.to_vec())
            })
            .await
            .map_err(CoreError::other)?
    }

    /// The Jam this account is in, if any. Jam calls register the Connect device first: a Jam
    /// is bound to it.
    pub async fn jam_get(self: Arc<Self>) -> Result<Option<JamInfo>, CoreError> {
        self.with_jam(|s| async move { jam::get(&s).await }).await
    }

    /// Long-poll Jam pushes (same dealer as Connect): returns once the revision is past
    /// `after_version` or after ~25 s. Read the Jam again when the version changed.
    pub async fn jam_watch(self: Arc<Self>, after_version: u64) -> Result<JamEvent, CoreError> {
        let this = self.clone();
        self.spawn_abortable(async move {
            let session = this.session_waiting().await?;
            this.connect.ensure(&session);
            let (version, reason) = this
                .connect
                .wait_jam(after_version, Duration::from_secs(25))
                .await;
            Ok(JamEvent { version, reason })
        })
        .await
    }

    /// Long-poll the other social-connect pushes (broadcast status, join requests): returns once
    /// the revision is past `after_version` or after ~25 s, with the latest of each kind.
    pub async fn jam_social_watch(self: Arc<Self>, after_version: u64) -> Result<JamSocialEvent, CoreError> {
        let this = self.clone();
        self.spawn_abortable(async move {
            let session = this.session_waiting().await?;
            this.connect.ensure(&session);
            Ok(this.connect.wait_jam_social(after_version, Duration::from_secs(25)).await)
        })
        .await
    }

    /// Broadcast ("Auto-invite people nearby") state + discovery tokens, join requests and
    /// session of a device; device_id "" = this one.
    pub async fn jam_status(self: Arc<Self>, device_id: String) -> Result<JamStatus, CoreError> {
        self.with_jam(move |s| async move { jam::status(&s, &device_id).await }).await
    }

    /// Turn "Auto-invite people nearby" on/off (host). device_id "" = this device, else the
    /// device our Jam plays on (JamBroadcast.device_id from a push) with its name.
    pub async fn jam_set_broadcast(self: Arc<Self>, enabled: bool, device_id: String, device_name: String) -> Result<(), CoreError> {
        let name = if device_id.is_empty() || device_name.is_empty() { self.connect.device_name() } else { device_name };
        self.with_jam(move |s| async move { jam::set_broadcast(&s, enabled, &device_id, &name).await }).await
    }

    /// Jams behind discovered tokens (mDNS, Bluetooth, Connect device ids). Empty: no request.
    pub async fn jam_resolve(self: Arc<Self>, tokens: Vec<JamToken>) -> Result<Vec<NearbyJam>, CoreError> {
        self.with_jam(move |s| async move { jam::resolve(&s, &tokens).await }).await
    }

    /// Join with how the Jam was found; host_approval (NearbyJam.needs_host_approval) sends a
    /// join request instead -> WaitingForApproval.
    pub async fn jam_join_as(
        self: Arc<Self>,
        invite: String,
        listen_here: bool,
        join_type: JamJoinType,
        host_approval: bool,
    ) -> Result<JamJoinOutcome, CoreError> {
        self.with_jam(move |s| async move { jam::join_as(&s, &invite, listen_here, join_type, host_approval).await }).await
    }

    /// Host: accept / reject a pending join request (JamJoinRequest.username).
    pub async fn jam_accept_join_request(self: Arc<Self>, username: String) -> Result<(), CoreError> {
        self.with_jam(move |s| async move { jam::accept_request(&s, &username).await }).await
    }

    pub async fn jam_reject_join_request(self: Arc<Self>, username: String) -> Result<(), CoreError> {
        self.with_jam(move |s| async move { jam::reject_request(&s, &username).await }).await
    }

    pub async fn jam_reject_all_join_requests(self: Arc<Self>) -> Result<(), CoreError> {
        self.with_jam(|s| async move { jam::reject_all_requests(&s).await }).await
    }

    /// Host a Jam on this Connect device (Premium only).
    pub async fn jam_start(self: Arc<Self>) -> Result<JamInfo, CoreError> {
        self.with_jam(|s| async move { jam::start(&s).await }).await
    }

    /// Who's in a Jam before joining. invite: open.spotify.com link, spotify:socialsession:, token.
    pub async fn jam_preview(self: Arc<Self>, invite: String) -> Result<JamPreview, CoreError> {
        self.with_jam(move |s| async move { jam::preview(&s, &invite).await }).await
    }

    /// Join: listen_here plays the Jam on this phone (falls back to controlling the host's
    /// speaker when Spotify refuses), else control the host's speaker.
    pub async fn jam_join(self: Arc<Self>, invite: String, listen_here: bool) -> Result<JamInfo, CoreError> {
        self.with_jam(move |s| async move { jam::join(&s, &invite, listen_here).await }).await
    }

    /// Leave as a guest or end the Jam as its host. Refuses to touch a different session.
    pub async fn jam_leave(self: Arc<Self>, session_id: String) -> Result<(), CoreError> {
        self.with_jam(move |s| async move { jam::leave(&s, &session_id).await }).await
    }

    pub async fn jam_set_queue_only(self: Arc<Self>, session_id: String, queue_only: bool) -> Result<(), CoreError> {
        self.with_jam(move |s| async move { jam::set_queue_only(&s, &session_id, queue_only).await }).await
    }

    pub async fn jam_kick(self: Arc<Self>, session_id: String, member_id: String) -> Result<(), CoreError> {
        self.with_jam(move |s| async move { jam::kick(&s, &session_id, &member_id).await }).await
    }

    /// Guest listening here: a skip/seek/queue/play goes to the Jam, which relays it back.
    pub async fn jam_command(self: Arc<Self>, session_id: String, command: RemoteCommand) -> Result<(), CoreError> {
        self.with_jam(move |s| async move { jam::command(&s, &session_id, &command).await }).await
    }

    /// Spotify Connect: the account's devices and what the active one plays. Starts the observer
    /// (and reconnects the session) when needed, then returns once the state's version is past
    /// `after_version`, or after ~25 s with the unchanged state. Call in a loop while visible.
    pub async fn connect_watch(
        self: Arc<Self>,
        after_version: u64,
    ) -> Result<RemoteState, CoreError> {
        let this = self.clone();
        self.spawn_abortable(async move {
            let session = this.session_waiting().await?;
            this.connect.ensure(&session);
            Ok(this
                .connect
                .wait(after_version, Duration::from_secs(25))
                .await)
        })
        .await
    }

    /// Send a player command to Connect device `device_id`.
    pub async fn connect_command(
        self: Arc<Self>,
        device_id: String,
        command: RemoteCommand,
    ) -> Result<(), CoreError> {
        self.with_session(move |s| async move { connect::command(&s, &device_id, &command).await })
            .await
    }

    /// Move playback between Connect devices (connect_device_id() = this phone). From this
    /// phone, its current state is made active and PUT first: the transfer is built from it.
    pub async fn connect_transfer(
        self: Arc<Self>,
        from_device_id: String,
        to_device_id: String,
    ) -> Result<(), CoreError> {
        let this = self.clone();
        self.rt
            .spawn(async move {
                let s = this.session().await?;
                this.connect.ensure(&s);
                if from_device_id == s.device_id() {
                    this.connect.activate_now(&s).await?;
                }
                connect::transfer(&s, &from_device_id, &to_device_id).await
            })
            .await
            .map_err(CoreError::other)?
    }

    /// Start Spotify on the Chromecast at host:port (mDNS `_googlecast._tcp`, TXT `fn` = name,
    /// `md` "Google Cast Group" = group) and log it in; it then shows up in the Connect cluster
    /// like any other device. Another account signed in on it: nothing is sent unless
    /// `take_over` (user confirmed), the result names them instead.
    pub async fn cast_connect(
        self: Arc<Self>,
        host: String,
        port: u16,
        name: String,
        is_group: bool,
        take_over: bool,
    ) -> Result<CastLogin, CoreError> {
        self.with_session(move |s| async move {
            match cast::connect(&s, &host, port, &name, is_group, take_over).await? {
                cast::Login::LoggedIn(device_id) => Ok(CastLogin { device_id, in_use_by: None }),
                cast::Login::InUse(user) => {
                    // Display name for the question; the username is fine when the profile fails.
                    let shown = match collab::user_profile(&s, &user).await {
                        Ok(p) if !p.display_name.is_empty() => p.display_name,
                        Ok(_) => user,
                        Err(e) => {
                            log::warn!("cast {name:?}: profile of active user {user}: {e}");
                            user
                        }
                    };
                    Ok(CastLogin { device_id: String::new(), in_use_by: Some(shown) })
                }
            }
        })
        .await
    }

    /// Diagnostics: apps running on the Cast device at host:port right now (logged at INFO).
    pub async fn cast_status(self: Arc<Self>, host: String, port: u16, name: String) -> Result<String, CoreError> {
        self.rt
            .spawn(async move { cast::status(&host, port, &name).await })
            .await
            .map_err(CoreError::other)?
    }

    /// Probe only: the Cast device-auth token step; the reply with the token redacted.
    pub async fn debug_cast_device_auth(
        self: Arc<Self>,
        client_id: String,
        device_id: String,
    ) -> Result<String, CoreError> {
        self.with_session(move |s| async move {
            let t = cast::device_token(&s, &client_id, &device_id).await?;
            Ok(t.redacted.to_string())
        })
        .await
    }

    /// This phone's Connect device id.
    pub fn connect_device_id(&self) -> String {
        self.device_id.clone()
    }

    /// Register the local player as a Connect device (Some, call on every change) or go back
    /// to a hidden observer (None).
    pub fn connect_set_player(&self, player: Option<LocalPlayer>) {
        self.connect.set_player(player);
    }

    /// Local playback started here: take over as the account's active device.
    pub fn connect_activate(&self) {
        self.connect.activate();
    }

    /// Device type announced when we're a Connect player: lowercase devices.DeviceType name
    /// ("computer", "smartphone", ...). Default "smartphone"; call before [connect_set_player].
    pub fn connect_set_device_type(&self, kind: String) -> Result<(), CoreError> {
        self.connect.set_device_type(&kind)
    }

    /// Connect name of the phone's own Spotify app (= the phone model): the only device whose
    /// silent active-device grab is claimed back, and the one [connect_woke_while_active] checks.
    pub fn connect_set_phone_app(&self, name: String) {
        self.connect.set_phone_app(&name);
    }

    /// The phone's own Spotify app (re)connected at most `within_ms` ago and we're still the
    /// active device (audio focus guard: Android woke it up in the background).
    pub fn connect_woke_while_active(&self, within_ms: u64) -> bool {
        self.connect.woke_while_active(within_ms)
    }

    /// Nothing loaded any more: stop being the active device.
    pub fn connect_deactivate(&self) {
        self.connect.deactivate();
    }

    /// Next command from another device for the local player; None after ~25 s. Keeps the
    /// Connect registration alive (reconnects the session when needed): call in a loop.
    pub async fn connect_next_request(
        self: Arc<Self>,
    ) -> Result<Option<IncomingRequest>, CoreError> {
        let this = self.clone();
        self.spawn_abortable(async move {
            let session = this.session_waiting().await?;
            this.connect.ensure(&session);
            Ok(this.connect.next_request(Duration::from_secs(25)).await)
        })
        .await
    }

    /// Default network from ConnectivityManager: available, and validated (has internet). The
    /// session reconnect waits for a validated network and retries right away when it returns.
    pub fn set_network(&self, available: bool, validated: bool) {
        self.reconnect.set_network(available, validated);
    }

    /// Answer a request from connect_next_request (ok = handled). note: what the player did
    /// ("handled: ...", "ignored: why", "failed: error"); the core logs it with the reply.
    pub fn connect_reply(&self, request_id: u64, ok: bool, note: String) {
        self.connect.reply(request_id, ok, &note);
    }

    /// The user's playlists (rootlist, folders flattened).
    pub async fn playlists(self: Arc<Self>) -> Result<Vec<PlaylistInfo>, CoreError> {
        let names = self.names.clone();
        self.with_session(|s| async move { library::rootlist(&s, &names).await })
            .await
    }

    pub async fn playlist_tracks(
        self: Arc<Self>,
        playlist_id: String,
    ) -> Result<Vec<TrackInfo>, CoreError> {
        self.with_session(|s| async move { library::playlist_tracks(&s, &playlist_id).await })
            .await
    }

    /// The first four playlist tracks, used to build Spotify-style playlist artwork.
    pub async fn playlist_cover_tracks(
        self: Arc<Self>,
        playlist_id: String,
    ) -> Result<Vec<TrackInfo>, CoreError> {
        self.with_session(|s| async move { library::playlist_cover_tracks(&s, &playlist_id).await })
            .await
    }

    pub async fn liked_tracks(self: Arc<Self>) -> Result<Vec<TrackInfo>, CoreError> {
        self.with_session(|s| async move { library::liked_tracks(&s).await })
            .await
    }

    pub async fn saved_albums(self: Arc<Self>) -> Result<Vec<AlbumInfo>, CoreError> {
        self.with_session(|s| async move { library::saved_albums(&s).await })
            .await
    }

    pub async fn album_tracks(
        self: Arc<Self>,
        album_id: String,
    ) -> Result<Vec<TrackInfo>, CoreError> {
        self.with_session(|s| async move { library::album_tracks(&s, &album_id).await })
            .await
    }

    pub async fn search_tracks(
        self: Arc<Self>,
        query: String,
    ) -> Result<Vec<TrackInfo>, CoreError> {
        self.with_session(|s| async move { library::search_tracks(&s, &query).await })
            .await
    }

    /// Albums, playlists + artists matching `query` (pathfinder; track search is [Self::search_tracks]).
    pub async fn search_catalog(self: Arc<Self>, query: String) -> Result<CatalogSearch, CoreError> {
        self.with_session(|s| async move { pathfinder::search_catalog(&s, &query, 10).await })
            .await
    }

    /// Spotify's personal playlists ("Made for you"): On Repeat, Repeat Rewind, Wrapped "Your Top
    /// Songs <year>" (newest first), All-Time Top Songs, Discover Weekly, Release Radar, Daily Mixes.
    pub async fn made_for_you(self: Arc<Self>) -> Result<Vec<PlaylistInfo>, CoreError> {
        self.with_session(|s| async move { pathfinder::made_for_you(&s).await })
            .await
    }

    /// Playlists and albums the user played on any device, most recent first (Spotify's
    /// recently-played service, last 50 contexts; artists etc. left out).
    pub async fn recently_played(self: Arc<Self>) -> Result<Vec<PlayedContext>, CoreError> {
        self.with_session(|s| async move { library::recently_played(&s).await })
            .await
    }

    /// Playlist headers (name, owner, cover, length) by id, for playlists outside the rootlist.
    /// Failed ones are logged and left out.
    pub async fn playlist_infos(self: Arc<Self>, ids: Vec<String>) -> Result<Vec<PlaylistInfo>, CoreError> {
        let names = self.names.clone();
        self.with_session(|s| async move { Ok(library::playlist_infos(&s, &ids, &names).await) })
            .await
    }

    /// Display names (profile nickname) by username, for owners shown as a raw username (e.g.
    /// from an older snapshot). Failed/nameless ones are logged and left out.
    pub async fn display_names(
        self: Arc<Self>,
        usernames: Vec<String>,
    ) -> Result<HashMap<String, String>, CoreError> {
        let names = self.names.clone();
        self.with_session(|s| async move {
            Ok(names.resolve(&s, usernames.iter().map(String::as_str)).await)
        })
        .await
    }

    /// Album headers by id (extended metadata), in the given order.
    pub async fn albums(self: Arc<Self>, ids: Vec<String>) -> Result<Vec<AlbumInfo>, CoreError> {
        self.with_session(|s| async move { library::hydrate_albums(&s, &ids).await })
            .await
    }

    /// Autoplay recommendations after `context_uri` (playlist/album/artist/collection/track uri)
    /// ended. `recent_track_ids`: what was just played, oldest first; never returned.
    pub async fn autoplay(
        self: Arc<Self>,
        context_uri: String,
        recent_track_ids: Vec<String>,
    ) -> Result<Vec<TrackInfo>, CoreError> {
        self.with_session(|s| async move {
            library::autoplay(&s, &context_uri, &recent_track_ids).await
        })
        .await
    }

    /// Artist page: top tracks, albums, singles, compilations, appears on.
    pub async fn artist(self: Arc<Self>, artist_id: String) -> Result<ArtistPage, CoreError> {
        self.with_session(|s| async move { catalog::artist(&s, &artist_id).await })
            .await
    }

    /// Releases by followed artists from the last `days` days, newest first.
    pub async fn new_releases(self: Arc<Self>, days: u32) -> Result<Vec<AlbumInfo>, CoreError> {
        self.with_session(move |s| async move { catalog::new_releases(&s, days).await })
            .await
    }

    /// Album header (name, artists, year) plus its tracks.
    pub async fn album(self: Arc<Self>, album_id: String) -> Result<AlbumPage, CoreError> {
        self.with_session(|s| async move { catalog::album(&s, &album_id).await })
            .await
    }

    /// Lyrics, word-synced when any provider has it; None when no provider has lyrics.
    /// Cache-first (disk, per track, "none" included): a hit needs no session.
    pub async fn lyrics(self: Arc<Self>, track_id: String) -> Result<Option<Lyrics>, CoreError> {
        let this = self.clone();
        self.rt
            .spawn(async move {
                lyrics::cached(&this.lyrics_store, &this.lyrics_providers, &track_id, || this.session()).await
            })
            .await
            .map_err(CoreError::other)?
    }

    /// Create an empty private playlist at the top of the library; returns its id.
    pub async fn playlist_create(self: Arc<Self>, name: String) -> Result<String, CoreError> {
        self.with_session(|s| async move { edit::playlist_create(&s, &name).await })
            .await
    }

    pub async fn playlist_rename(self: Arc<Self>, playlist_id: String, name: String) -> Result<(), CoreError> {
        self.with_session(|s| async move { edit::playlist_rename(&s, &playlist_id, &name).await })
            .await
    }

    /// Public profile (display name + avatar) of a Spotify user, e.g. who queued a Jam track.
    pub async fn user_profile(self: Arc<Self>, username: String) -> Result<UserProfile, CoreError> {
        self.with_session(|s| async move { collab::user_profile(&s, &username).await }).await
    }

    /// Collaborative flag + owner + members (owner first). Own playlists only.
    pub async fn playlist_collaborators(
        self: Arc<Self>,
        playlist_id: String,
    ) -> Result<PlaylistCollab, CoreError> {
        self.with_session(|s| async move { collab::collaborators(&s, &playlist_id).await })
            .await
    }

    pub async fn playlist_set_collaborative(
        self: Arc<Self>,
        playlist_id: String,
        on: bool,
    ) -> Result<(), CoreError> {
        self.with_session(move |s| async move {
            collab::set_collaborative(&s, &playlist_id, on).await
        })
        .await
    }

    /// Contributor invite link: `https://open.spotify.com/playlist/<id>?pt=<7-day token>`, or the
    /// plain playlist link when its base permission already is CONTRIBUTOR (collaborative on).
    pub async fn playlist_invite_link(
        self: Arc<Self>,
        playlist_id: String,
    ) -> Result<String, CoreError> {
        self.with_session(|s| async move { collab::invite_link(&s, &playlist_id).await })
            .await
    }

    pub async fn playlist_remove_collaborator(
        self: Arc<Self>,
        playlist_id: String,
        username: String,
    ) -> Result<(), CoreError> {
        self.with_session(|s| async move {
            collab::remove_collaborator(&s, &playlist_id, &username).await
        })
        .await
    }

    pub async fn playlist_add(
        self: Arc<Self>,
        playlist_id: String,
        track_ids: Vec<String>,
    ) -> Result<u32, CoreError> {
        self.with_session(|s| async move { edit::playlist_add(&s, &playlist_id, &track_ids).await })
            .await
    }

    /// Remove every copy of the track. Returns how many rows were removed.
    pub async fn playlist_remove_all(
        self: Arc<Self>,
        playlist_id: String,
        track_id: String,
    ) -> Result<u32, CoreError> {
        self.with_session(move |s| async move {
            edit::playlist_remove_all(&s, &playlist_id, &track_id).await
        })
        .await
    }

    /// Which of the playlists contain the track, fresh from the server.
    pub async fn playlists_containing(
        self: Arc<Self>,
        playlist_ids: Vec<String>,
        track_id: String,
    ) -> Result<Vec<String>, CoreError> {
        self.with_session(move |s| async move {
            edit::playlists_containing(&s, &playlist_ids, &track_id).await
        })
        .await
    }

    /// Remove one row: the `occurrence`-th copy (0-based) of the track in the playlist.
    pub async fn playlist_remove(
        self: Arc<Self>,
        playlist_id: String,
        track_id: String,
        occurrence: u32,
    ) -> Result<(), CoreError> {
        self.with_session(move |s| async move {
            edit::playlist_remove(&s, &playlist_id, &track_id, occurrence).await
        })
        .await
    }

    /// Remove a playlist from the library (rootlist): "delete" for own playlists, "unfollow"
    /// for others'. Returns whether the user owned it.
    pub async fn remove_from_library(self: Arc<Self>, playlist_id: String) -> Result<bool, CoreError> {
        self.with_session(move |s| async move { edit::remove_from_library(&s, &playlist_id).await })
            .await
    }

    pub async fn set_liked(
        self: Arc<Self>,
        track_ids: Vec<String>,
        liked: bool,
    ) -> Result<(), CoreError> {
        self.with_session(move |s| async move { edit::set_liked(&s, &track_ids, liked).await })
            .await
    }

    /// Base62 ids of followed artists, most recently followed first.
    pub async fn followed_artist_ids(self: Arc<Self>) -> Result<Vec<String>, CoreError> {
        self.with_session(|s| async move { catalog::followed_artist_ids(&s).await })
            .await
    }

    /// Artist headers (name, portrait) by id, one batched lookup, in the given order. Ids
    /// without metadata are left out.
    pub async fn artists(self: Arc<Self>, ids: Vec<String>) -> Result<Vec<ArtistInfo>, CoreError> {
        self.with_session(|s| async move { catalog::artists(&s, &ids).await })
            .await
    }

    /// Follow an artist (collection2 set "artist"; also what [Self::new_releases] reads).
    pub async fn follow_artist(self: Arc<Self>, artist_id: String) -> Result<(), CoreError> {
        self.with_session(move |s| async move { edit::set_followed(&s, &artist_id, true).await })
            .await
    }

    pub async fn unfollow_artist(self: Arc<Self>, artist_id: String) -> Result<(), CoreError> {
        self.with_session(move |s| async move { edit::set_followed(&s, &artist_id, false).await })
            .await
    }

    /// Save or unsave an album in the library (what [Self::saved_albums] lists).
    pub async fn set_album_saved(self: Arc<Self>, album_id: String, saved: bool) -> Result<(), CoreError> {
        self.with_session(move |s| async move { edit::set_album_saved(&s, &album_id, saved).await })
            .await
    }
    /// Audio cache usage and limit. Also refreshes the usage record.
    pub fn audio_cache_stats(&self) -> AudioCacheStats {
        let usage = audio_cache::scan(&self.audio_dir);
        self.audio_record.save(usage);
        self.stats(usage)
    }

    /// New audio cache limit (Settings): applies right away, pruning least recently played files
    /// beyond it. The caller persists it and passes it to the next constructor.
    pub fn set_audio_cache_limit(&self, bytes: u64) -> Result<AudioCacheStats, CoreError> {
        let old = self.audio_limit.swap(bytes, Ordering::SeqCst);
        let before = audio_cache::scan(&self.audio_dir);
        let res = self.cache.set_size_limit(bytes);
        let after = audio_cache::scan(&self.audio_dir);
        self.audio_record.save(after);
        if let Err(e) = res {
            log::warn!("audio cache: limit {} -> {} MB: prune failed: {e}", old >> 20, bytes >> 20);
            return Err(CoreError::other(format!("prune failed: {e}")));
        }
        log::info!(
            "audio cache limit {} -> {} MB: {} files removed, now {} files, {} MB",
            old >> 20,
            bytes >> 20,
            before.files.saturating_sub(after.files),
            after.files,
            after.mb()
        );
        Ok(self.stats(after))
    }

    /// Deletes every cached audio file (keys stay: tracks refetch the file only).
    pub fn clear_audio_cache(&self) -> Result<AudioCacheStats, CoreError> {
        let cleared = audio_cache::clear(&self.audio_dir).inspect_err(|e| {
            log::warn!("audio cache: clearing {:?} failed: {e}", self.audio_dir)
        })?;
        // Rescan so the limiter forgets the deleted files.
        if let Err(e) = self.cache.set_size_limit(self.audio_limit.load(Ordering::SeqCst)) {
            log::warn!("audio cache: rescan after clear failed: {e}");
        }
        let after = audio_cache::scan(&self.audio_dir);
        self.audio_record.save(after);
        log::info!(
            "audio cache cleared: {} files, {} MB removed",
            cleared.files,
            cleared.mb()
        );
        Ok(self.stats(after))
    }

    /// Metadata for track ids (e.g. local play history), in order.
    pub async fn tracks(
        self: Arc<Self>,
        track_ids: Vec<String>,
    ) -> Result<Vec<TrackInfo>, CoreError> {
        self.with_session(|s| async move { library::hydrate_tracks(&s, &track_ids).await })
            .await
    }

    /// True when the track can start without any network (audio file and key on disk).
    pub fn is_track_cached(&self, track_id: String) -> bool {
        self.keys
            .get(&track_id)
            .and_then(|e| self.cache.file_path(e.file_id()))
            .is_some_and(|p| p.exists())
    }

    /// Open a decrypted, seekable Ogg stream for a track. Blocking: call from a worker thread
    /// (ExoPlayer's loader thread). Cache hits need no session at all.
    pub fn open_track(&self, track_id: String) -> Result<Arc<TrackStream>, CoreError> {
        let started = std::time::Instant::now();
        if let Some(stream) = self.open_cached(&track_id)? {
            log::debug!("{track_id}: open from cache in {} ms", started.elapsed().as_millis());
            return Ok(Arc::new(stream));
        }
        let handle = self.rt.handle().clone();
        let stream = handle.block_on(async {
            let session = self.session().await?;
            let entry = self.resolve(&session, &track_id).await?;
            let file = AudioFile::open(&session, entry.file_id(), entry.bytes_per_second())
                .await
                .map_err(CoreError::from)?;
            // librespot may find it in its cache although open_cached missed (key not stored yet).
            let cached = file.is_cached();
            TrackStream::new(&track_id, file, entry.key(), entry.bytes_per_second(), cached)
        })?;
        log::debug!(
            "{track_id}: open {} in {} ms",
            if stream.is_cached() { "from cache (librespot)" } else { "streaming, cache miss" },
            started.elapsed().as_millis()
        );
        Ok(Arc::new(stream))
    }

    /// Download a whole track into the cache in the background. Returns once fully cached.
    pub async fn prefetch(self: Arc<Self>, track_id: String) -> Result<(), CoreError> {
        if self.is_track_cached(track_id.clone()) {
            return Ok(());
        }
        let this = self.clone();
        self.rt
            .spawn(async move {
                let session = this.session().await?;
                let entry = this.resolve(&session, &track_id).await?;
                let file = AudioFile::open(&session, entry.file_id(), entry.bytes_per_second())
                    .await
                    .map_err(CoreError::from)?;
                if file.is_cached() {
                    return Ok(());
                }
                if let Ok(ctl) = file.get_stream_loader_controller() {
                    ctl.set_stream_mode();
                }
                // Reading to the end makes librespot finish the download and commit it to the cache.
                tokio::task::spawn_blocking(move || {
                    let mut reader = AudioDecrypt::new(Some(entry.key()), file);
                    std::io::copy(&mut reader, &mut std::io::sink()).map(|_| ())
                })
                .await
                .map_err(CoreError::other)?
                .map_err(CoreError::other)?;
                // The cache write happens in a spawned task right after completion.
                tokio::time::sleep(Duration::from_millis(200)).await;
                this.audio_record.save(audio_cache::scan(&this.audio_dir));
                Ok(())
            })
            .await
            .map_err(CoreError::other)?
    }
}

impl FastifyCore {
    /// Run `f` with a live session on the core runtime (UniFFI futures run on a foreign executor).
    /// with_session + the Connect device registered (Jam calls name it and its connection).
    async fn with_jam<T, F, Fut>(self: Arc<Self>, f: F) -> Result<T, CoreError>
    where
        T: Send + 'static,
        F: FnOnce(Session) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<T, CoreError>> + Send + 'static,
    {
        let this = self.clone();
        self.rt
            .spawn(async move {
                let session = this.session().await?;
                this.connect.ensure(&session);
                f(session).await
            })
            .await
            .map_err(CoreError::other)?
    }

    async fn with_session<T, F, Fut>(self: Arc<Self>, f: F) -> Result<T, CoreError>
    where
        T: Send + 'static,
        F: FnOnce(Session) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<T, CoreError>> + Send + 'static,
    {
        let this = self.clone();
        self.rt
            .spawn(async move { f(this.session().await?).await })
            .await
            .map_err(CoreError::other)?
    }

    /// Probe only: every audio file of a track (all formats) with its audio key result.
    pub async fn debug_track_files(self: Arc<Self>, track_id: String) -> Result<Vec<String>, CoreError> {
        self.with_session(move |session| async move {
            let id = SpotifyId::from_base62(&track_id).map_err(|_| CoreError::NotFound {
                msg: format!("invalid track id {track_id}"),
            })?;
            let track = Track::get(&session, &SpotifyUri::Track { id }).await.map_err(CoreError::from)?;
            let mut out = vec![format!(
                "{} | album {:?} label {:?} date {:?} | alternatives {} | restrictions {:?}",
                track.name, track.album.name, track.album.label, track.album.date,
                track.alternatives.len(), track.restrictions
            )];
            for (format, file_id) in track.files.iter() {
                let key = session.audio_key().request(id, *file_id).await;
                out.push(format!("{format:?} {file_id}: key {}", match key {
                    Ok(_) => "OK".to_string(),
                    Err(e) => format!("ERR {e}"),
                }));
            }
            Ok(out)
        })
        .await
    }

    fn cache_credentials_path(&self) -> Option<PathBuf> {
        // Mirrors librespot's layout: <credentials dir>/credentials.json
        self.keys
            .root()
            .parent()
            .map(|p| p.join("credentials").join("credentials.json"))
    }

    fn open_cached(&self, track_id: &str) -> Result<Option<TrackStream>, CoreError> {
        let Some(entry) = self.keys.get(track_id) else {
            return Ok(None);
        };
        // Missing (evicted, or cleared by Android): a miss, open_track streams it again.
        let Some(file) = audio_cache::open_played(&self.cache, entry.file_id()) else {
            log::debug!("{track_id}: key known, audio file not cached");
            return Ok(None);
        };
        TrackStream::new(track_id, AudioFile::Cached(file), entry.key(), entry.bytes_per_second(), true).map(Some)
    }

    fn stats(&self, usage: audio_cache::Usage) -> AudioCacheStats {
        AudioCacheStats {
            files: usage.files,
            bytes: usage.bytes,
            limit_bytes: self.audio_limit.load(Ordering::SeqCst),
        }
    }

    /// Old pinned downloads (files/downloads) -> audio cache, once. Failures only cost the
    /// files (they refetch when played); the app starts either way.
    fn migrate_downloads(downloads: &std::path::Path, audio: &std::path::Path, keys: &KeyStore) {
        if !downloads.exists() {
            return;
        }
        let paths = match Cache::new(None, None, Some(audio), None) {
            Ok(c) => c,
            Err(e) => {
                log::warn!("downloads migration: no cache at {audio:?}: {e}");
                return;
            }
        };
        match audio_cache::migrate_downloads(downloads, keys, |f| paths.file_path(f)) {
            Ok(m) => log::info!(
                "downloads migrated into the audio cache: {} moved, {} already cached, {} dropped (no key/unfinished)",
                m.moved,
                m.duplicate,
                m.dropped
            ),
            Err(e) => log::warn!("downloads migration failed (retried next start): {e}"),
        }
    }

    /// Live session, connecting with stored credentials if needed (on demand: user actions,
    /// playback, library). The lock is held while connecting so there is one attempt in flight;
    /// callers that waited for a failed one get its error instead of each trying again. Fails
    /// fast without a network.
    async fn session(&self) -> Result<Session, CoreError> {
        let seen = self.reconnect.failure_gen();
        let mut guard = self.session.lock().await;
        if let Some(s) = live(&mut guard).await {
            return Ok(s);
        }
        if self.reconnect.failure_gen() != seen {
            return Err(CoreError::Network {
                msg: self.reconnect.last_error(),
            });
        }
        if self.reconnect.offline() {
            return Err(CoreError::Network {
                msg: "offline: no network".into(),
            });
        }
        let creds = self.cache.credentials().ok_or(CoreError::NotLoggedIn)?;
        self.attempt(&mut guard, creds).await
    }

    /// Live session for background watchers: never errors because of the network, waits for
    /// the reconnect coordinator (validated network, backoff) and shares the attempt in flight.
    async fn session_waiting(&self) -> Result<Session, CoreError> {
        loop {
            {
                let mut guard = self.session.lock().await;
                if let Some(s) = live(&mut guard).await {
                    return Ok(s);
                }
                if self.reconnect.gate() == reconnect::Gate::Attempt {
                    let creds = self.cache.credentials().ok_or(CoreError::NotLoggedIn)?;
                    match self.attempt(&mut guard, creds).await {
                        Ok(s) => return Ok(s),
                        Err(CoreError::Auth { msg }) => return Err(CoreError::Auth { msg }),
                        Err(_) => {}
                    }
                }
            }
            self.reconnect.changed().await;
        }
    }

    async fn connect_with(&self, creds: Credentials) -> Result<Session, CoreError> {
        let mut guard = self.session.lock().await;
        self.attempt(&mut guard, creds).await
    }

    async fn attempt(
        &self,
        slot: &mut Option<Session>,
        creds: Credentials,
    ) -> Result<Session, CoreError> {
        match self.connect_locked(slot, creds).await {
            Ok(s) => {
                self.reconnect.succeeded();
                Ok(s)
            }
            Err(e) => {
                self.reconnect.failed(&e.to_string());
                Err(e)
            }
        }
    }

    /// Runs `f` on the core runtime; dropping the returned future (Kotlin cancelled the call)
    /// aborts it, so long waits don't pile up.
    pub(crate) async fn spawn_abortable<T: Send + 'static>(
        &self,
        f: impl std::future::Future<Output = Result<T, CoreError>> + Send + 'static,
    ) -> Result<T, CoreError> {
        struct Abort<T>(tokio::task::JoinHandle<T>);
        impl<T> Drop for Abort<T> {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let mut task = Abort(self.rt.spawn(f));
        (&mut task.0).await.map_err(CoreError::other)?
    }

    async fn connect_locked(
        &self,
        slot: &mut Option<Session>,
        creds: Credentials,
    ) -> Result<Session, CoreError> {
        let config = SessionConfig {
            client_id: KEYMASTER_CLIENT_ID.to_owned(),
            device_id: self.device_id.clone(),
            ..SessionConfig::default()
        };
        let session = Session::new(config, Some(self.cache.clone()));
        session
            .connect(creds, true)
            .await
            .map_err(CoreError::from)?;
        if let Some(old) = slot.replace(session.clone()) {
            retire(old).await;
        }
        Ok(session)
    }

    /// Track id -> playable file + key. Uses the key index first, then metadata and the AP.
    async fn resolve(&self, session: &Session, track_id: &str) -> Result<KeyEntry, CoreError> {
        if let Some(e) = self.keys.get(track_id) {
            return Ok(e);
        }
        let id = SpotifyId::from_base62(track_id).map_err(|_| CoreError::NotFound {
            msg: format!("invalid track id {track_id}"),
        })?;
        let uri = SpotifyUri::Track { id };
        let track = Track::get(session, &uri).await.map_err(CoreError::from)?;

        // Region-locked tracks list playable alternatives.
        let mut candidates = vec![track];
        for alt in candidates[0].alternatives.0.clone() {
            if let Ok(t) = Track::get(session, &alt).await {
                candidates.push(t);
            }
        }
        for t in &candidates {
            for format in FORMAT_PREFERENCE {
                if let Some(file_id) = t.files.get(&format) {
                    let SpotifyUri::Track { id: play_id } = t.id else {
                        continue;
                    };
                    let key = session
                        .audio_key()
                        .request(play_id, *file_id)
                        .await
                        .map_err(CoreError::from)?;
                    let entry = KeyEntry::new(*file_id, key, format);
                    self.keys.put(track_id, &entry)?;
                    return Ok(entry);
                }
            }
        }
        Err(CoreError::Unplayable {
            msg: format!("no Ogg Vorbis file for {track_id}"),
        })
    }
}

/// The slot's session if still valid; an invalid one is retired (and its dealer closed).
async fn live(slot: &mut Option<Session>) -> Option<Session> {
    match slot.as_ref() {
        Some(s) if !s.is_invalid() => Some(s.clone()),
        Some(_) => {
            retire(slot.take()?).await;
            None
        }
        None => None,
    }
}

/// Ends a replaced/lost session for good. shutdown() leaves its dealer running, which kept
/// reconnecting every 10 s forever: one more loop per session ever created.
async fn retire(session: Session) {
    session.shutdown();
    session.dealer().close().await;
}

// FileId is needed by keystore.
pub(crate) fn file_id_from_hex(hex_str: &str) -> Option<FileId> {
    let raw = hex::decode(hex_str).ok()?;
    (raw.len() == 20).then(|| FileId::from_raw(&raw))
}


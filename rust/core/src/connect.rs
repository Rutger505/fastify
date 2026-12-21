//! Spotify Connect over one dealer connection per session:
//! - follows the account's device cluster, to show and control other devices (desktop app), and
//! - once the playback service attaches its player (`set_player`), registers Fastify as a real
//!   Connect device: other devices list it, transfer playback here and control it. Their
//!   commands go to Kotlin (`next_request` / `reply`); the local player state is PUT back on
//!   every change.
//!
//! Reference: librespot-connect's spirc.rs + state.rs (not used directly: it drives
//! librespot-playback, ExoPlayer plays here).

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use futures_util::stream::BoxStream;
use http::{HeaderMap, HeaderValue, Method, header};
use librespot_core::dealer::manager::{Reply, RequestReply};
use librespot_core::dealer::protocol::{Command, Message, PayloadValue, PlayCommand, Request};
use librespot_core::{Session, version};
use librespot_protocol::connect::{
    Capabilities, Cluster, ClusterUpdate, ClusterUpdateReason, Device, DeviceInfo, MemberType, PutStateReason,
    PutStateRequest, SetVolumeCommand,
};
use librespot_protocol::devices::DeviceType;
use librespot_protocol::player::{ContextPlayerOptions, PlayOrigin, PlayerState, ProvidedTrack};
use librespot_protocol::transfer_state::TransferState;
use protobuf::{Enum as _, EnumOrUnknown, Message as _, MessageField};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinHandle;

use crate::playback::rules::track_uri;

use crate::CoreError;
use crate::library::{self, TrackInfo};

/// Spotify's clients cap these; more overloads the web player.
pub(crate) const MAX_PREV: usize = 10;
pub(crate) const MAX_NEXT: usize = 80;
/// Kotlin must answer a command within this, else the sender gets a failure.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// We PUT is_active but another device stays active this long: it took over meanwhile.
const PENDING_GRACE_MS: u64 = 5_000;
/// Contexts up to this size are hydrated before replying; bigger ones hydrate a window around
/// the start track first (the sender waits for the reply) and fill the rest in afterwards.
const HYDRATE_ALL_UP_TO: usize = 300;
const HYDRATE_BEFORE: usize = 10;
const HYDRATE_AFTER: usize = 150;
const FILL_BATCH: usize = 500;
/// Registration (NEW_DEVICE PUT) failed: try again after this.
const REGISTER_RETRY: Duration = Duration::from_secs(5);
/// Registration keeps failing on a malformed track uri in the cluster (fastify#24): back off up
/// to this, only another client's valid state clears it.
const REGISTER_RETRY_MAX: Duration = Duration::from_secs(300);

#[derive(uniffi::Record, Clone, Debug, Default)]
pub struct RemoteDevice {
    pub id: String,
    pub name: String,
    /// Lowercase devices.DeviceType, e.g. "computer", "smartphone", "speaker".
    pub kind: String,
    /// 0..=65535.
    pub volume: u32,
    /// Volume steps the device has (volume keys move one step), 0 = fixed volume.
    pub volume_steps: u32,
    pub can_play: bool,
}

#[derive(uniffi::Record, Clone, Debug, Default)]
pub struct RemoteTrack {
    pub uri: String,
    pub uid: String,
    /// "context", "queue" (hand-queued) or "autoplay".
    pub provider: String,
    /// Queued tracks: Spotify user (username or id) who added it in a Jam, "" = unknown.
    pub added_by: String,
    /// Queued tracks: Spotify's track metadata (minus is_queued), published back unchanged so
    /// other clients keep e.g. who added it. Empty for other tracks.
    pub metadata: HashMap<String, String>,
}

#[derive(uniffi::Record, Clone, Debug, Default)]
pub struct RemoteState {
    /// Bumped on every change; pass it back to connect_watch.
    pub version: u64,
    /// The observer is registered and receiving cluster updates.
    pub ready: bool,
    /// Last setup/stream error, shown in the UI.
    pub error: Option<String>,
    /// Other devices on the account (Fastify itself excluded).
    pub devices: Vec<RemoteDevice>,
    /// Device currently owning playback, None when nothing is active (or it's us).
    pub active_device_id: Option<String>,
    /// This phone is the active device: the cluster names it, or the server confirmed our
    /// activation and no other device took over since (survives blips like "active none" while
    /// the old device disappears).
    pub active_is_me: bool,
    pub track: Option<RemoteTrack>,
    pub is_playing: bool,
    /// Position at position_at_ms (local epoch ms). Extrapolate while is_playing.
    pub position_ms: u64,
    pub position_at_ms: u64,
    pub duration_ms: u64,
    pub shuffle: bool,
    pub repeat_context: bool,
    pub repeat_track: bool,
    pub context_uri: Option<String>,
    pub prev_tracks: Vec<RemoteTrack>,
    pub next_tracks: Vec<RemoteTrack>,
    pub queue_revision: String,
}

#[derive(uniffi::Enum, Clone, Debug)]
pub enum RemoteCommand {
    Pause,
    Resume,
    SkipNext,
    SkipPrev,
    SeekTo { position_ms: u64 },
    SetShuffle { on: bool },
    SetRepeat { context: bool, track: bool },
    /// Jump forward to a track in the queue.
    SkipTo { track: RemoteTrack },
    AddToQueue { track_id: String },
    /// Replace upcoming/previous tracks (e.g. remove one). revision from the state.
    SetQueue { next: Vec<RemoteTrack>, prev: Vec<RemoteTrack>, revision: String },
    /// Start track_ids[start_index] at position_ms. With context_uri the device plays that
    /// context (its own order); without, just this list.
    Play {
        context_uri: Option<String>,
        track_ids: Vec<String>,
        start_index: u32,
        position_ms: u64,
        shuffle: Option<bool>,
    },
    /// 0..=65535.
    Volume { volume: u32 },
}


/// The phone's player as other devices should see it. Published by the playback service.
#[derive(uniffi::Record, Clone, Debug, Default)]
pub struct LocalPlayer {
    /// Name in other devices' pickers.
    pub name: String,
    pub track: Option<RemoteTrack>,
    pub is_playing: bool,
    pub is_buffering: bool,
    pub position_ms: u64,
    /// Local epoch ms at which position_ms was read.
    pub position_at_ms: u64,
    pub duration_ms: u64,
    pub shuffle: bool,
    pub repeat_context: bool,
    pub repeat_track: bool,
    pub context_uri: Option<String>,
    /// Play order; uids must identify queue items (SkipNext/SetQueue refer to them).
    pub prev_tracks: Vec<RemoteTrack>,
    pub next_tracks: Vec<RemoteTrack>,
    /// 0..=65535.
    pub volume: u32,
}

/// A command from another device for the local player.
#[derive(uniffi::Enum, Clone, Debug)]
pub enum ConnectRequest {
    /// Replace the queue (play or transfer). start_index -1: from the top (random when
    /// shuffling). queued: hand-queued tracks that go right after the start track.
    Load {
        tracks: Vec<TrackInfo>,
        start_index: i32,
        position_ms: u64,
        paused: bool,
        context_uri: Option<String>,
        shuffle: Option<bool>,
        repeat_context: Option<bool>,
        repeat_track: Option<bool>,
        queued: Vec<TrackInfo>,
        /// The sender's queue entries (uri, added_by, metadata) in order; match `queued` by uri.
        queued_meta: Vec<RemoteTrack>,
    },
    Pause,
    Resume,
    /// Next track, or jump forward to track (match by uid, then uri).
    SkipNext { track: Option<RemoteTrack> },
    SkipPrev,
    SeekTo { position_ms: u64 },
    SetOptions { shuffle: Option<bool>, repeat_context: Option<bool>, repeat_track: Option<bool> },
    /// meta: the sender's queue entry (added_by, metadata).
    AddToQueue { track: TrackInfo, meta: RemoteTrack },
    /// New upcoming list (order, removals, additions), uids as published. Covers at most the
    /// published window (MAX_NEXT): items past it are kept. added: metadata for tracks in next
    /// we never published (a Jam guest's "add to queue" arrives like this).
    SetQueue { next: Vec<RemoteTrack>, added: Vec<TrackInfo> },
    /// Event: metadata for tracks a big Load sent as stubs (id only, empty title). missing:
    /// ids without metadata (unavailable), drop them.
    Metadata { tracks: Vec<TrackInfo>, missing: Vec<String> },
    /// 0..=65535.
    Volume { volume: u32 },
    /// Another device took playback over: pause, keep the queue.
    Deactivated,
}

#[derive(uniffi::Record, Clone, Debug)]
pub struct IncomingRequest {
    /// Pass to reply(). Events (Volume, Deactivated, Metadata) need no reply.
    pub id: u64,
    pub from_device_id: String,
    pub command: ConnectRequest,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Activity {
    Inactive,
    /// We PUT is_active; the server hasn't named us the active device yet.
    Pending { since_ms: u64 },
    /// The server has us as active device: another one in a cluster update took over.
    Confirmed { since_ms: u64 },
}

impl Activity {
    fn since_ms(self) -> Option<u64> {
        match self {
            Activity::Inactive => None,
            Activity::Pending { since_ms } | Activity::Confirmed { since_ms } => Some(since_ms),
        }
    }
}

/// Dealer reply channel, whether success makes us the active device, and the request's log
/// context (one INFO line per request, written when it's answered).
struct PendingReply {
    tx: mpsc::UnboundedSender<Reply>,
    activates: bool,
    log: RequestLog,
}

/// One incoming command, for the line that logs it with what we did and the reply.
#[derive(Clone)]
struct RequestLog {
    endpoint: String,
    /// Sender id + name if the cluster knows it.
    from: String,
    /// Our state when it arrived: active device or not, playing or not.
    we: String,
    started: Instant,
}

impl RequestLog {
    /// handled: "handled: ...", "ignored: why" or "failed: error". Every request ends here.
    fn done(&self, id: u64, handled: &str, reply: &Reply) {
        log::info!(
            "connect request #{id} {} from {} [we: {}] -> {handled}; reply {reply:?} after {} ms",
            self.endpoint,
            self.from,
            self.we,
            self.started.elapsed().as_millis(),
        );
    }
}

/// Last cluster as logged: the active device, its play state, the device list, the summary.
#[derive(Default)]
struct LastCluster {
    active: String,
    state: String,
    devices: Vec<String>,
    summary: String,
}

struct Shared {
    remote: watch::Sender<RemoteState>,
    /// The local player, None = observe only (hidden, can't be picked).
    local: watch::Sender<Option<LocalPlayer>>,
    activity: Mutex<Activity>,
    requests_tx: mpsc::UnboundedSender<IncomingRequest>,
    requests_rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<IncomingRequest>>,
    /// Request id -> dealer reply + whether success makes us the active device.
    pending: Mutex<HashMap<u64, PendingReply>>,
    next_id: AtomicU64,
    /// (message id, sender) of the last command, echoed in every PUT like spirc does.
    last_command: Mutex<(u32, String)>,
    /// The last PUT announced a player (vs. the hidden observer).
    put_as_player: AtomicBool,
    /// The last PUT had is_active.
    put_active: AtomicBool,
    /// PUT the current state again (cluster changed while we're active).
    kick: Notify,
    /// Jam push revision + its reason (session_update), bumped per push.
    jam_version: watch::Sender<(u64, String)>,
    /// Other social-connect pushes (broadcast status, join requests), latest of each.
    jam_social: watch::Sender<crate::jam::JamSocialEvent>,
    /// Last logged cluster: INFO for active device / play state / device list changes only.
    last_cluster: Mutex<LastCluster>,
    /// Device id -> name, from every cluster (also devices that left since), for the log.
    names: Mutex<HashMap<String, String>>,
    /// Device name -> epoch ms it last (re)connected (NEW_DEVICE_APPEARED/DEVICE_NEW_CONNECTION).
    connected_at: Mutex<HashMap<String, u64>>,
    /// The last cluster named us the active device.
    cluster_active_me: AtomicBool,
    /// Connect name of the phone's own Spotify app (= phone model), "" = unknown. See [claims_back].
    phone_app: Mutex<String>,
    /// Device type we announce as a player (default smartphone), see [Hub::set_device_type].
    device_type: Mutex<DeviceType>,
}

impl Shared {
    fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Hands a request to the player (Kotlin). With reply: the player answers via
    /// [Hub::reply], else the sender gets a failure after REPLY_TIMEOUT. id from [next_id].
    fn push(self: &Arc<Self>, id: u64, from: String, command: ConnectRequest, reply: Option<PendingReply>) {
        if let Some(r) = reply {
            self.pending.lock().unwrap().insert(id, r);
            let sh = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(REPLY_TIMEOUT).await;
                let pending = sh.pending.lock().unwrap().remove(&id);
                if let Some(p) = pending {
                    let reply = Reply::Failure;
                    let why = format!("failed: no answer from the player in {} s", REPLY_TIMEOUT.as_secs());
                    p.log.done(id, &why, &reply);
                    let _ = p.tx.send(reply);
                }
            });
        }
        if self.requests_tx.send(IncomingRequest { id, from_device_id: from, command }).is_err() {
            log::warn!("connect request #{id}: player queue closed, dropped");
        }
    }

    /// "id (name)" of a device, name from the latest clusters.
    fn device(&self, id: &str) -> String {
        if id.is_empty() {
            return "none".into();
        }
        match self.names.lock().unwrap().get(id) {
            Some(name) => format!("{id} ({name})"),
            None => id.to_owned(),
        }
    }

    /// Our Connect state for the log: activity, whether the cluster names us, local player.
    fn we(&self) -> String {
        let activity = match *self.activity.lock().unwrap() {
            Activity::Inactive => "inactive",
            Activity::Pending { .. } => "activating",
            Activity::Confirmed { .. } => "active",
        };
        let cluster = if self.cluster_active_me.load(Ordering::Relaxed) { "cluster: me" } else { "cluster: other" };
        let player = match self.local.borrow().as_ref() {
            None => "no player",
            Some(l) if l.is_playing => "playing",
            Some(_) => "paused",
        };
        format!("{activity}, {cluster}, {player}")
    }

    fn activate(&self) {
        {
            let mut a = self.activity.lock().unwrap();
            if self.local.borrow().is_none() {
                return;
            }
            match *a {
                Activity::Confirmed { .. } => return,
                // Not confirmed yet: claim it again (the PUT may have raced another device's).
                Activity::Pending { .. } => {}
                Activity::Inactive => *a = Activity::Pending { since_ms: now_ms() },
            }
        }
        log::info!("connect: becoming the active device ({})", self.we());
        self.kick.notify_one();
    }

    fn deactivate(&self) {
        {
            let mut a = self.activity.lock().unwrap();
            if *a == Activity::Inactive {
                return;
            }
            *a = Activity::Inactive;
        }
        log::info!("connect: giving up playback");
        self.kick.notify_one();
    }

    /// Logs cluster changes in one line: active device (old -> new), another active device's
    /// play state or the device list at INFO (who claimed playback, and whether it played);
    /// anything else (track, origin, our own play state: Playback logs it) at DEBUG. [why]: push
    /// reason or put.
    fn note_cluster(&self, c: &Cluster, me: &str, why: &str) {
        {
            let mut names = self.names.lock().unwrap();
            for (id, d) in &c.device {
                names.insert(id.clone(), if id == me { "me".into() } else { d.name.clone() });
            }
        }
        let summary = cluster_summary(c, me);
        let state = c.player_state.as_ref().map_or("no state", |p| match (p.is_playing, p.is_paused) {
            (true, false) => "playing",
            (true, true) => "paused",
            _ => "stopped",
        });
        let mut devices: Vec<String> = c.device.keys().cloned().collect();
        devices.sort();
        let mut last = self.last_cluster.lock().unwrap();
        // Each device that joined or left, with who caused the update: a Cast receiver dropping
        // out right after a transfer shows here with its details.
        if last.devices != devices {
            for id in devices.iter().filter(|d| !last.devices.contains(d)) {
                if let Some(d) = c.device.get(id).filter(|_| id != me) {
                    log::info!(
                        "device appeared: {id} ({}): type {:?}, {} {}, sw {:?}, client {}, group {}, offline {}, social {} ({why}); active {}",
                        d.name,
                        d.device_type.enum_value_or_default(),
                        d.brand,
                        d.model,
                        d.device_software_version,
                        d.client_id,
                        d.is_group,
                        d.is_offline,
                        d.is_social_connect,
                        self.device(&c.active_device_id),
                    );
                }
            }
            for id in last.devices.iter().filter(|d| !devices.contains(d) && d.as_str() != me) {
                log::info!(
                    "device left: {} ({why}); was active {}, active now {}",
                    self.device(id),
                    last.active == *id,
                    self.device(&c.active_device_id),
                );
            }
        }
        if last.summary == summary {
            return;
        }
        if last.active != c.active_device_id {
            log::info!(
                "active device: {} -> {} ({why}); {summary}",
                self.device(&last.active),
                self.device(&c.active_device_id),
            );
        } else if last.devices != devices || (last.state != state && c.active_device_id != me) {
            log::info!("cluster ({why}): {summary}");
        } else {
            log::debug!("cluster ({why}): {summary}");
        }
        *last = LastCluster { active: c.active_device_id.clone(), state: state.into(), devices, summary };
    }

    /// The server confirmed us as active device and nobody took over since.
    fn confirmed(&self) -> bool {
        matches!(*self.activity.lock().unwrap(), Activity::Confirmed { .. })
    }

    /// Cluster from the server (push or PUT response): confirm our activation, or notice that
    /// another device took over.
    fn on_cluster(self: &Arc<Self>, c: &Cluster, me: &str) {
        let mut a = self.activity.lock().unwrap();
        match *a {
            Activity::Pending { since_ms } if c.active_device_id == me => {
                log::info!("connect: active device confirmed");
                *a = Activity::Confirmed { since_ms };
            }
            // Confirmed, or pending for a while: another device playing now took over (else a
            // pending activation that lost the race would never resolve and both would play).
            Activity::Confirmed { .. } | Activity::Pending { .. }
                if !c.active_device_id.is_empty()
                    && c.active_device_id != me
                    && match *a {
                        Activity::Pending { since_ms } => {
                            now_ms().saturating_sub(since_ms) > PENDING_GRACE_MS
                        }
                        _ => true,
                    } =>
            {
                let other = &c.active_device_id;
                let name = c.device.get(other).map_or("?", |d| d.name.as_str());
                let state = c.player_state.as_ref();
                let playing = state.is_some_and(|p| p.is_playing && !p.is_paused);
                let we_play = self.local.borrow().as_ref().is_some_and(|l| l.is_playing);
                let phone_app = self.phone_app.lock().unwrap().clone();
                let state_str = state.map_or("none".into(), |p| format!("playing {} paused {}", p.is_playing, p.is_paused));
                if claims_back(name, playing, we_play, &phone_app) {
                    *a = Activity::Pending { since_ms: now_ms() };
                    drop(a);
                    log::info!(
                        "connect: {other} ({name}) = Spotify app on this phone, claimed active without playing (state: {state_str}) while we play: woken by Android, claiming back",
                    );
                    self.kick.notify_one();
                    return;
                }
                *a = Activity::Inactive;
                drop(a);
                if playing || !we_play {
                    log::info!("connect: {other} ({name}) took playback over (playing {playing})");
                } else {
                    log::info!(
                        "connect: {other} ({name}) took playback over without playing (state: {state_str}): paused transfer, not the Spotify app on this phone ({})",
                        if phone_app.is_empty() { "unknown" } else { phone_app.as_str() },
                    );
                }
                self.push(self.next_id(), other.clone(), ConnectRequest::Deactivated, None);
                self.kick.notify_one();
            }
            _ => {}
        }
    }
}

/// Owns the dealer task, the latest cluster state and the local player registration.
pub struct Hub {
    sh: Arc<Shared>,
    task: Mutex<Option<(String, JoinHandle<()>)>>,
}

impl Hub {
    pub fn new() -> Self {
        let (requests_tx, requests_rx) = mpsc::unbounded_channel();
        Self {
            sh: Arc::new(Shared {
                remote: watch::channel(RemoteState::default()).0,
                local: watch::channel(None).0,
                activity: Mutex::new(Activity::Inactive),
                requests_tx,
                requests_rx: tokio::sync::Mutex::new(requests_rx),
                pending: Mutex::new(HashMap::new()),
                next_id: AtomicU64::new(0),
                last_command: Mutex::new((0, String::new())),
                put_as_player: AtomicBool::new(false),
                put_active: AtomicBool::new(false),
                kick: Notify::new(),
                jam_version: watch::channel((0, String::new())).0,
                jam_social: watch::channel(Default::default()).0,
                last_cluster: Mutex::new(LastCluster::default()),
                names: Mutex::new(HashMap::new()),
                connected_at: Mutex::new(HashMap::new()),
                cluster_active_me: AtomicBool::new(false),
                phone_app: Mutex::new(String::new()),
                device_type: Mutex::new(DeviceType::SMARTPHONE),
            }),
            task: Mutex::new(None),
        }
    }

    /// Start the dealer task for session unless it already runs for it. Call inside the runtime.
    pub fn ensure(&self, session: &Session) {
        let mut task = self.task.lock().unwrap();
        let id = session.session_id();
        if let Some((sid, handle)) = task.as_ref() {
            if *sid == id && !handle.is_finished() {
                return;
            }
        }
        if let Some((_, old)) = task.take() {
            old.abort();
        }
        let sh = self.sh.clone();
        let s = session.clone();
        let handle = tokio::spawn(async move {
            if let Err(e) = run(&s, &sh).await {
                log::warn!("connect stopped: {e}");
                sh.remote.send_modify(|st| {
                    st.ready = false;
                    st.error = Some(e.to_string());
                    st.version += 1;
                });
            }
        });
        *task = Some((id, handle));
    }

    /// Jam push revision past after (or the current one after timeout) + the push's reason.
    pub async fn wait_jam(&self, after: u64, timeout: Duration) -> (u64, String) {
        let mut rx = self.sh.jam_version.subscribe();
        let _ = tokio::time::timeout(timeout, rx.wait_for(|(version, _)| *version != after)).await;
        rx.borrow().clone()
    }

    /// Social push state once its version is past after (or the current one after timeout).
    pub async fn wait_jam_social(&self, after: u64, timeout: Duration) -> crate::jam::JamSocialEvent {
        let mut rx = self.sh.jam_social.subscribe();
        let _ = tokio::time::timeout(timeout, rx.wait_for(|e| e.version != after)).await;
        rx.borrow().clone()
    }

    /// Our Connect name (the local player's, else "Fastify" like the hidden observer).
    pub fn device_name(&self) -> String {
        self.sh.local.borrow().as_ref().map_or_else(|| "Fastify".into(), |l| l.name.clone())
    }

    /// The remote state once its version is past after (or after timeout, whatever comes first).
    pub async fn wait(&self, after: u64, timeout: Duration) -> RemoteState {
        let mut rx = self.sh.remote.subscribe();
        let _ = tokio::time::timeout(timeout, rx.wait_for(|s| s.version > after)).await;
        rx.borrow().clone()
    }

    /// Attach/update (Some) or detach (None) the local player. Detaching gives up playback.
    pub fn set_player(&self, player: Option<LocalPlayer>) {
        if player.is_none() {
            *self.sh.activity.lock().unwrap() = Activity::Inactive;
        }
        self.sh.local.send_replace(player);
    }

    pub fn activate(&self) {
        self.sh.activate();
    }

    /// Device type announced as a player: lowercase devices.DeviceType name ("computer",
    /// "smartphone", "speaker", ...). Takes effect on the next PUT; unknown names are an error.
    pub fn set_device_type(&self, kind: &str) -> Result<(), CoreError> {
        let t = parse_device_type(kind)?;
        let old = std::mem::replace(&mut *self.sh.device_type.lock().unwrap(), t);
        if old != t {
            log::info!("connect: device type {old:?} -> {t:?}");
            self.sh.kick.notify_one();
        }
        Ok(())
    }

    /// Connect name of the phone's own Spotify app (the phone model), see [claims_back].
    pub fn set_phone_app(&self, name: &str) {
        *self.sh.phone_app.lock().unwrap() = name.to_owned();
    }

    /// The phone's own Spotify app ([set_phone_app]) (re)connected to Connect at most `within_ms`
    /// ago while we're still the active device: Android started it in the background.
    pub fn woke_while_active(&self, within_ms: u64) -> bool {
        let name = self.sh.phone_app.lock().unwrap().clone();
        if name.is_empty() {
            return false;
        }
        let at = self.sh.connected_at.lock().unwrap().get(&name).copied();
        at.is_some_and(|t| now_ms().saturating_sub(t) <= within_ms)
            && self.sh.cluster_active_me.load(Ordering::Relaxed)
            && *self.sh.activity.lock().unwrap() != Activity::Inactive
    }

    pub fn deactivate(&self) {
        self.sh.deactivate();
    }

    /// Next command for the local player, None after timeout.
    pub async fn next_request(&self, timeout: Duration) -> Option<IncomingRequest> {
        let mut rx = self.sh.requests_rx.lock().await;
        tokio::time::timeout(timeout, rx.recv()).await.ok().flatten()
    }

    /// Answer request id. A successful play/transfer makes this the active device. note: what
    /// the player did ("handled: ...", "ignored: why", "failed: error"), for the request's line.
    pub fn reply(&self, id: u64, ok: bool, note: &str) {
        let pending = self.sh.pending.lock().unwrap().remove(&id);
        let Some(p) = pending else {
            log::warn!("connect request #{id}: answered too late ({note}), the sender already got a failure");
            return;
        };
        let reply = if ok { Reply::Success } else { Reply::Failure };
        p.log.done(id, note, &reply);
        if p.tx.send(reply).is_err() {
            log::warn!("connect request #{id}: reply not sent, dealer request gone");
        }
        if ok && p.activates {
            self.sh.activate();
        }
    }

    /// Become the active device and PUT that right away (before transferring away from here:
    /// the server builds the transfer from our last PUT).
    pub async fn activate_now(&self, session: &Session) -> Result<(), CoreError> {
        if self.sh.local.borrow().is_none() {
            return Err(CoreError::Network { msg: "no local player attached".into() });
        }
        {
            let mut a = self.sh.activity.lock().unwrap();
            if *a == Activity::Inactive {
                *a = Activity::Pending { since_ms: now_ms() };
            }
        }
        put(session, &self.sh, PutStateReason::PLAYER_STATE_CHANGED).await
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn on_social_push(sh: &Shared, uri: &str, v: &Value, me: &str, unknown: &mut std::collections::HashSet<String>) {
    use crate::jam::{JamSocialKind, SocialPush};
    match crate::jam::social_push(uri, v, me) {
        // Any session push means "read the Jam again"; the payload only adds the reason.
        SocialPush::SessionUpdate => {
            let reason = crate::jam::push_reason(v);
            // Payload field names once per reason (no values): who started/changed a Jam may be in there.
            let keys = if unknown.len() < 50 && unknown.insert(format!("keys:{reason}")) {
                format!("; payload keys {}", crate::jam::payload_keys(v))
            } else {
                String::new()
            };
            log::info!("jam push {reason}: {}{keys}", crate::jam::describe_push_session(v, me));
            sh.jam_version.send_modify(|(version, r)| { *version = version.wrapping_add(1); *r = reason; });
        }
        SocialPush::Broadcast(b) => {
            let device = match (b.is_this_device, b.device_id.is_empty()) {
                (true, _) => "me".to_owned(),
                (false, true) => "none".to_owned(),
                (false, false) => format!("other: {} {}", if b.device_name.is_empty() { "?" } else { &b.device_name }, b.device_id),
            };
            log::info!("jam push broadcast_status_update: {:?} (device {device})", b.status);
            sh.jam_social.send_modify(|e| {
                e.version = e.version.wrapping_add(1);
                e.kind = JamSocialKind::BroadcastStatus;
                e.broadcast = Some(b);
            });
        }
        SocialPush::JoinRequests { status, requests } => {
            log::info!("jam push join_request_updates: status {status:?}, {} pending", requests.len());
            sh.jam_social.send_modify(|e| {
                e.version = e.version.wrapping_add(1);
                e.kind = JamSocialKind::JoinRequests;
                e.join_requests = Some(requests);
                e.join_request_status = status;
            });
        }
        SocialPush::Other(path) => {
            if unknown.len() < 50 && unknown.insert(path.clone()) {
                log::info!("jam push {path} -> ignored: not handled (logged once)");
            } else {
                log::debug!("jam push {path} -> ignored: not handled");
            }
        }
    }
}

async fn run(session: &Session, sh: &Arc<Shared>) -> Result<(), CoreError> {
    let dealer = session.dealer();
    let mut connection_ids = dealer.listen_for("hm://pusher/v1/connections/", |m: Message| {
        m.headers
            .get("Spotify-Connection-Id")
            .cloned()
            .ok_or_else(|| librespot_core::Error::invalid_argument("no Spotify-Connection-Id"))
    })?;
    let mut clusters =
        dealer.listen_for("hm://connect-state/v1/cluster", Message::from_raw::<ClusterUpdate>)?;
    let mut volumes = dealer.listen_for(
        "hm://connect-state/v1/connect/volume",
        Message::from_raw::<SetVolumeCommand>,
    )?;
    // Every social-connect push (session_update, broadcast_status_update, join_request_updates,
    // ...), with and without hm://; classified by jam::social_push.
    let social = |m: Message| {
        let value = match m.payload {
            PayloadValue::Json(text) => serde_json::from_str::<Value>(&text).unwrap_or_default(),
            PayloadValue::Raw(bytes) => serde_json::from_slice::<Value>(&bytes).unwrap_or_default(),
            PayloadValue::Empty => Value::Null,
        };
        Ok((m.uri, value))
    };
    let mut jam_updates = futures_util::stream::select(
        dealer.listen_for("hm://social-connect", social)?,
        dealer.listen_for("social-connect/", social)?,
    );
    let mut unknown_social: std::collections::HashSet<String> = Default::default();
    // One handler per uri per dealer: a restarted task on the same session can't register it
    // again. Carry on without commands then; the next session gets a fresh dealer.
    let mut commands: BoxStream<'static, RequestReply> =
        match dealer.handle_for("hm://connect-state/v1/player/command") {
            Ok(s) => s,
            Err(e) => {
                log::warn!("command handler: {e}");
                futures_util::stream::pending().boxed()
            }
        };
    // One dealer per session: start() consumes the builder, so a second task on the same
    // session just fails here and keeps the running dealer.
    if let Err(e) = dealer.start().await {
        log::debug!("dealer start: {e}");
    }
    let me = session.device_id().to_owned();
    // Bumped per connection id: the putter (re)registers.
    let (reg_tx, reg_rx) = watch::channel(0u64);
    // Commands run one at a time and in order, off this loop (loads resolve contexts).
    let (work_tx, mut work_rx) = mpsc::unbounded_channel::<RequestReply>();
    let _worker = AbortOnDrop({
        let (s, sh) = (session.clone(), sh.clone());
        tokio::spawn(async move {
            while let Some((req, reply)) = work_rx.recv().await {
                handle_command(&s, &sh, req, reply).await;
            }
        })
    });
    // PUTs run in their own task, one at a time: a slow one must not hold up commands and
    // cluster updates here.
    let _putter = AbortOnDrop(tokio::spawn(putter(session.clone(), sh.clone(), reg_rx)));
    let mut check = tokio::time::interval(Duration::from_secs(10));
    loop {
        tokio::select! {
            id = connection_ids.next() => match id {
                Some(Ok(id)) => {
                    log::debug!("dealer connected (new connection id)");
                    session.set_connection_id(&id);
                    reg_tx.send_modify(|g| *g += 1);
                }
                Some(Err(e)) => log::warn!("connection id: {e}"),
                None => return Err(CoreError::Network { msg: "dealer closed".into() }),
            },
            upd = clusters.next() => match upd {
                Some(Ok(upd)) => if let Some(c) = upd.cluster.as_ref() {
                    // Devices that left are gone from the cluster: name them from earlier clusters.
                    let changed: Vec<String> = upd.devices_that_changed.iter()
                        .map(|d| if *d == me { "me".into() } else { c.device.get(d).map_or_else(|| sh.device(d), |i| i.name.clone()) })
                        .collect();
                    let reason = upd.update_reason.enum_value_or_default();
                    sh.note_cluster(c, &me, &format!("{reason:?} by {}", changed.join(", ")));
                    if matches!(reason, ClusterUpdateReason::DEVICE_NEW_CONNECTION | ClusterUpdateReason::NEW_DEVICE_APPEARED) {
                        let mut at = sh.connected_at.lock().unwrap();
                        for d in upd.devices_that_changed.iter().filter(|d| **d != me) {
                            if let Some(i) = c.device.get(d) { at.insert(i.name.clone(), now_ms()); }
                        }
                    }
                    sh.cluster_active_me.store(c.active_device_id == me, Ordering::Relaxed);
                    sh.on_cluster(c, &me);
                    publish(&sh.remote, c, &me, sh.confirmed());
                    // Like spirc: another device changed the cluster while we're active, PUT our
                    // state again, else their view of our position drifts. Not for our own PUTs.
                    if c.active_device_id == me && upd.devices_that_changed.iter().any(|d| *d != me) {
                        sh.kick.notify_one();
                    }
                },
                Some(Err(e)) => log::warn!("cluster update: {e}"),
                None => return Err(CoreError::Network { msg: "dealer closed".into() }),
            },
            rr = commands.next() => match rr {
                Some(rr) => if let Err(e) = work_tx.send(rr) {
                    // Dropping the reply channel answers the sender with a failure.
                    log::warn!("connect command {} dropped: command worker stopped", e.0.0.command);
                },
                None => return Err(CoreError::Network { msg: "dealer command handler closed".into() }),
            },
            update = jam_updates.next() => match update {
                Some(Ok((uri, v))) => on_social_push(sh, &uri, &v, &me, &mut unknown_social),
                Some(Err(e)) => log::warn!("Jam update: {e}"),
                None => return Err(CoreError::Network { msg: "dealer closed".into() }),
            },
            vol = volumes.next() => match vol {
                Some(Ok(v)) => {
                    let volume = v.volume.clamp(0, 65535) as u32;
                    if sh.local.borrow().is_some() {
                        log::info!("connect volume {volume}/65535 [we: {}] -> to the player", sh.we());
                        sh.local.send_if_modified(|l| match l {
                            Some(l) if l.volume != volume => { l.volume = volume; true }
                            _ => false,
                        });
                        sh.push(sh.next_id(), String::new(), ConnectRequest::Volume { volume }, None);
                    } else {
                        log::info!("connect volume {volume}/65535 -> ignored: no local player (observer only)");
                    }
                }
                Some(Err(e)) => log::warn!("volume: {e}"),
                None => return Err(CoreError::Network { msg: "dealer closed".into() }),
            },
            _ = check.tick() => if session.is_invalid() {
                return Err(CoreError::Network { msg: "session closed".into() });
            },
        }
    }
}

/// Registers on every new connection id, then PUTs the state on every local change or kick.
async fn putter(session: Session, sh: Arc<Shared>, mut reg: watch::Receiver<u64>) {
    let mut local_rx = sh.local.subscribe();
    let mut registered = false;
    let mut retry_register = false;
    let mut retry_delay = REGISTER_RETRY;
    loop {
        let register = tokio::select! {
            r = reg.changed() => { if r.is_err() { return; } true }
            r = local_rx.changed() => { if r.is_err() { return; } false }
            () = sh.kick.notified() => false,
            () = tokio::time::sleep(retry_delay), if retry_register => true,
        };
        local_rx.borrow_and_update();
        if register {
            reg.borrow_and_update();
            // (Re)connecting while paused: don't claim playback back, another device may have
            // taken over meanwhile.
            if !sh.local.borrow().as_ref().is_some_and(|l| l.is_playing) {
                *sh.activity.lock().unwrap() = Activity::Inactive;
            }
            match put(&session, &sh, PutStateReason::NEW_DEVICE).await {
                Ok(()) => {
                    registered = true;
                    retry_register = false;
                    retry_delay = REGISTER_RETRY;
                    log::info!("connect registered (player: {})", sh.local.borrow().is_some());
                }
                Err(e) if is_invalid_track_uri(&e) => {
                    if retry_delay == REGISTER_RETRY {
                        log::error!(
                            "connect register: {e}: the cluster holds a malformed track uri from an earlier state; \
                             player registration fails until another client publishes a valid state \
                             (play anything in the official Spotify app)"
                        );
                    } else {
                        log::debug!("connect register still rejected (INVALID_TRACK_URI), next try in {retry_delay:?}");
                    }
                    retry_register = true;
                    retry_delay = (retry_delay * 2).min(REGISTER_RETRY_MAX);
                }
                Err(e) => {
                    retry_register = true;
                    retry_delay = REGISTER_RETRY;
                    log::warn!("connect register: {e}");
                }
            }
            continue;
        }
        if !registered {
            continue;
        }
        // Attaching/detaching the player changes the device itself.
        let player = sh.local.borrow().is_some();
        let reason = if player != sh.put_as_player.load(Ordering::Relaxed) {
            PutStateReason::NEW_DEVICE
        } else {
            PutStateReason::PLAYER_STATE_CHANGED
        };
        if let Err(e) = put(&session, &sh, reason).await {
            log::warn!("connect put state: {e}");
        }
    }
}

/// 400 INVALID_TRACK_URI: the server validates the cluster's stale player state, not our PUT.
fn is_invalid_track_uri(e: &CoreError) -> bool {
    e.to_string().contains("INVALID_TRACK_URI")
}

/// PUT our device + player state; the response is the cluster as the server sees it now.
async fn put(session: &Session, sh: &Arc<Shared>, reason: PutStateReason) -> Result<(), CoreError> {
    let req = state_request(session, sh, reason);
    let player = req.device.device_info.capabilities.can_be_player;
    // Giving up playback: tell the server explicitly, like spirc, else other clients can keep
    // showing this device as the one playing.
    if !req.is_active && sh.put_active.load(Ordering::Relaxed) {
        if let Err(e) = session.spclient().put_connect_state_inactive(false).await {
            log::warn!("connect inactive: {e}");
        }
    }
    let bytes = session.spclient().put_connect_state_request(&req).await?;
    sh.put_as_player.store(player, Ordering::Relaxed);
    sh.put_active.store(req.is_active, Ordering::Relaxed);
    let cluster = Cluster::parse_from_bytes(&bytes).map_err(CoreError::other)?;
    let me = session.device_id();
    sh.note_cluster(&cluster, me, &format!("put {reason:?}"));
    sh.on_cluster(&cluster, me);
    publish(&sh.remote, &cluster, me, sh.confirmed());
    Ok(())
}

fn state_request(session: &Session, sh: &Shared, reason: PutStateReason) -> PutStateRequest {
    let local = sh.local.borrow().clone();
    let activity = *sh.activity.lock().unwrap();
    let (last_id, last_from) = sh.last_command.lock().unwrap().clone();
    let active = local.is_some() && activity != Activity::Inactive;
    let player_state = match &local {
        Some(l) if active => player_state(session, l),
        _ => PlayerState {
            session_id: session.session_id(),
            is_system_initiated: true,
            ..Default::default()
        },
    };
    PutStateRequest {
        member_type: EnumOrUnknown::new(MemberType::CONNECT_STATE),
        put_state_reason: EnumOrUnknown::new(reason),
        is_active: active,
        client_side_timestamp: now_ms(),
        started_playing_at: if active { activity.since_ms().unwrap_or_default() } else { 0 },
        last_command_message_id: last_id,
        last_command_sent_by_device_id: last_from,
        device: MessageField::some(Device {
            device_info: MessageField::some(device_info(session, *sh.device_type.lock().unwrap(), local.as_ref())),
            player_state: MessageField::some(player_state),
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Player: listed and controllable, like spirc's. No player: hidden observer.
fn device_info(session: &Session, device_type: DeviceType, local: Option<&LocalPlayer>) -> DeviceInfo {
    let player = local.is_some();
    DeviceInfo {
        can_play: player,
        volume: local.map_or(65535, |l| l.volume.min(65535)),
        name: local.map_or_else(|| "Fastify".into(), |l| l.name.clone()),
        device_id: session.device_id().to_owned(),
        device_type: EnumOrUnknown::new(device_type),
        device_software_version: version::SEMVER.into(),
        spirc_version: version::SPOTIFY_SPIRC_VERSION.into(),
        client_id: session.client_id(),
        capabilities: MessageField::some(Capabilities {
            gaia_eq_connect_id: true,
            can_be_player: player,
            is_observable: true,
            is_controllable: player,
            hidden: !player,
            needs_full_player_state: player,
            supports_gzip_pushes: true,
            supports_command_request: true,
            supports_transfer_command: player,
            supports_set_options_command: player,
            supports_playlist_v2: player,
            command_acks: player,
            volume_steps: if player { 16 } else { 0 },
            supported_types: if player { vec!["audio/track".into()] } else { vec![] },
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Uri safe to send to Connect: track uris normalised, malformed ones None (skipped with a
/// warning, never published). Other `spotify:` uris pass unchanged.
fn connect_uri(uri: &str) -> Option<String> {
    if uri.starts_with("spotify:") && !uri.starts_with("spotify:track:") {
        return Some(uri.to_owned());
    }
    let valid = track_uri(uri);
    if valid.is_none() {
        log::warn!("connect: skipping malformed track uri {uri:?}");
    }
    valid
}

fn provided(t: &RemoteTrack) -> Option<ProvidedTrack> {
    let mut p = ProvidedTrack {
        uri: connect_uri(&t.uri)?,
        uid: t.uid.clone(),
        provider: t.provider.clone(),
        ..Default::default()
    };
    if t.provider == "queue" {
        p.metadata.extend(t.metadata.iter().map(|(k, v)| (k.clone(), v.clone())));
        p.metadata.insert("is_queued".into(), "true".into());
    }
    Some(p)
}

fn player_state(session: &Session, l: &LocalPlayer) -> PlayerState {
    // Never leave the context empty: the other clients treat that as "nothing playing".
    let track = l.track.as_ref().and_then(provided);
    let ctx = l
        .context_uri
        .as_deref()
        .and_then(connect_uri)
        .or_else(|| track.as_ref().map(|t| t.uri.clone()))
        .unwrap_or_default();
    let prev: Vec<ProvidedTrack> = l.prev_tracks
        [l.prev_tracks.len().saturating_sub(MAX_PREV)..]
        .iter()
        .filter_map(provided)
        .collect();
    let next: Vec<ProvidedTrack> = l.next_tracks.iter().take(MAX_NEXT).filter_map(provided).collect();
    let mut revision = DefaultHasher::new();
    next.iter().for_each(|t| t.uid.hash(&mut revision));
    let playing = l.is_playing;
    PlayerState {
        timestamp: l.position_at_ms as i64,
        context_uri: ctx.clone(),
        context_url: format!("context://{ctx}"),
        play_origin: MessageField::some(PlayOrigin {
            feature_identifier: "fastify".into(),
            ..Default::default()
        }),
        // Like spirc: paused = playing + paused + buffering, else the desktop greys out play.
        is_playing: track.is_some(),
        track: track.into(),
        playback_speed: if playing { 1.0 } else { 0.0 },
        position_as_of_timestamp: l.position_ms as i64,
        duration: l.duration_ms as i64,
        // Like spirc: paused = playing + paused + buffering, else the desktop greys out play.
        is_paused: !playing,
        is_buffering: !playing || l.is_buffering,
        is_system_initiated: true,
        options: MessageField::some(ContextPlayerOptions {
            shuffling_context: l.shuffle,
            repeating_context: l.repeat_context,
            repeating_track: l.repeat_track,
            ..Default::default()
        }),
        prev_tracks: prev,
        next_tracks: next,
        queue_revision: revision.finish().to_string(),
        session_id: session.session_id(),
        ..Default::default()
    }
}

// ---- Incoming commands ----

async fn handle_command(
    session: &Session,
    sh: &Arc<Shared>,
    req: Request,
    reply: mpsc::UnboundedSender<Reply>,
) {
    *sh.last_command.lock().unwrap() = (req.message_id, req.sent_by_device_id.clone());
    let from = req.sent_by_device_id.clone();
    let id = sh.next_id();
    let mut endpoint = req.command.to_string().trim_start_matches("endpoint: ").to_owned();
    endpoint.truncate(200);
    let log = RequestLog { endpoint, from: sh.device(&from), we: sh.we(), started: Instant::now() };
    log::debug!("connect request #{id} {} from {} [we: {}]", log.endpoint, log.from, log.we);
    let answer = |handled: &str, r: Reply| {
        log.done(id, handled, &r);
        if reply.send(r).is_err() {
            log::warn!("connect request #{id}: reply not sent, dealer request gone");
        }
    };
    if sh.local.borrow().is_none() {
        answer("ignored: no local player (playback service not running, observer only)", Reply::Failure);
        return;
    }
    match to_request(session, sh, req.command).await {
        Ok(Some((cmd, activates, stubs))) => {
            let log = log.clone();
            sh.push(id, from.clone(), cmd, Some(PendingReply { tx: reply, activates, log }));
            if !stubs.is_empty() {
                tokio::spawn(fill_stubs(session.clone(), sh.clone(), from, stubs));
            }
        }
        Ok(None) => answer("ignored: nothing for the player to do", Reply::Success),
        Err(e) => answer(&format!("failed: {e}"), Reply::Failure),
    }
}

/// Ids a Load sent as stubs: hydrate them in batches and send their metadata after the Load.
async fn fill_stubs(session: Session, sh: Arc<Shared>, from: String, ids: Vec<String>) {
    for chunk in ids.chunks(FILL_BATCH) {
        match library::hydrate_tracks(&session, chunk).await {
            Ok(tracks) => {
                let found: std::collections::HashSet<&str> =
                    tracks.iter().map(|t| t.id.as_str()).collect();
                let missing = chunk.iter().filter(|id| !found.contains(id.as_str())).cloned().collect();
                sh.push(sh.next_id(), from.clone(), ConnectRequest::Metadata { tracks, missing }, None);
            }
            Err(e) => log::warn!("connect: metadata for {} queued tracks: {e}", chunk.len()),
        }
    }
}

/// Dealer command -> request for the player, whether success makes us the active device, and
/// stub ids to fill in afterwards (fill_stubs). None: nothing for the player to do
/// (acknowledged right away).
async fn to_request(
    session: &Session,
    sh: &Arc<Shared>,
    command: Command,
) -> Result<Option<(ConnectRequest, bool, Vec<String>)>, CoreError> {
    use ConnectRequest as R;
    let none = |shuffle, repeat_context, repeat_track| R::SetOptions { shuffle, repeat_context, repeat_track };
    let r = match command {
        Command::Transfer(t) => {
            let data = t.data.ok_or_else(|| CoreError::NotFound { msg: "transfer without data".into() })?;
            let (load, stubs) = load_from_transfer(session, data).await?;
            return Ok(Some((load, true, stubs)));
        }
        Command::Play(p) => {
            let (load, stubs) = load_from_play(session, *p).await?;
            return Ok(Some((load, true, stubs)));
        }
        Command::Pause(_) => (R::Pause, false),
        Command::Resume(_) => (R::Resume, true),
        Command::SeekTo(s) => (R::SeekTo { position_ms: s.value as u64 }, false),
        Command::SetShufflingContext(v) => (none(Some(v.value), None, None), false),
        Command::SetRepeatingContext(v) => (none(None, Some(v.value), None), false),
        Command::SetRepeatingTrack(v) => (none(None, None, Some(v.value)), false),
        Command::SetOptions(o) => {
            (none(o.shuffling_context, o.repeating_context, o.repeating_track), false)
        }
        Command::AddToQueue(a) => {
            let meta = queue_entry(&a.track.uri, &a.track.uid, "queue", a.track.metadata.iter());
            (add_to_queue(session, meta).await?, false)
        }
        Command::SetQueue(q) => {
            (set_queue(session, sh, q.next_tracks.iter().map(remote_track).collect()).await?, false)
        }
        Command::SkipNext(s) => (R::SkipNext { track: s.track.as_ref().map(remote_track) }, false),
        Command::SkipPrev(_) => (R::SkipPrev, false),
        Command::UpdateContext(_) => return Ok(None),
        // Strict parsing failed (e.g. set_queue without queue_revision): read what we need.
        Command::Unknown(v) => match v.get("endpoint").and_then(Value::as_str) {
            Some("add_to_queue") => {
                let meta = v.get("track").map(|t| json_queue_track(t, Some("queue"))).unwrap_or_default();
                (add_to_queue(session, meta).await?, false)
            }
            Some("set_queue") => {
                let next = v
                    .get("next_tracks")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(json_track).collect())
                    .unwrap_or_default();
                (set_queue(session, sh, next).await?, false)
            }
            _ => return Err(CoreError::NotFound { msg: format!("unsupported command {v}") }),
        },
    };
    Ok(Some((r.0, r.1, Vec::new())))
}

fn json_track(t: &Value) -> RemoteTrack {
    json_queue_track(t, None)
}

/// provider: override (add_to_queue items are queued whatever they say).
fn json_queue_track(t: &Value, provider: Option<&str>) -> RemoteTrack {
    let s = |k: &str| t.get(k).and_then(Value::as_str).unwrap_or_default().to_owned();
    let meta = t.get("metadata").and_then(Value::as_object);
    let pairs = meta.into_iter().flatten().filter_map(|(k, v)| Some((k, v.as_str()?)));
    queue_entry(&s("uri"), &s("uid"), provider.unwrap_or(&s("provider")), pairs)
}

/// Metadata keys that may name who queued a track in a Jam. Unverified: no Jam queue state was
/// captured yet, so read the plausible ones (first non-empty wins) and log queued tracks'
/// metadata at DEBUG ([log_queue_metadata]) to find the real one on device.
const ADDED_BY_KEYS: &[&str] = &[
    "added_by_username",
    "added_by_user_id",
    "added_by_user",
    "added_by",
    "queued_by_username",
    "queued_by_user_id",
    "queued_by",
    "provider_username",
    "user_id",
    "username",
];
const MAX_META_ENTRIES: usize = 32;
const MAX_META_LEN: usize = 512;

/// Spotify user from a metadata value: plain username/id or `spotify:user:<u>`.
fn user_of(value: &str) -> Option<String> {
    let v = value.trim();
    let v = v.strip_prefix("spotify:user:").unwrap_or(v);
    let ok = !v.is_empty() && v.len() <= 128 && !v.contains(':') && !v.chars().any(char::is_whitespace);
    ok.then(|| v.to_owned())
}

/// Queue entry with added_by + metadata kept for queued tracks (others: none, like before).
fn queue_entry<K, V>(uri: &str, uid: &str, provider: &str, meta: impl Iterator<Item = (K, V)>) -> RemoteTrack
where
    K: AsRef<str>,
    V: AsRef<str>,
{
    let mut t = RemoteTrack { uri: uri.to_owned(), uid: uid.to_owned(), provider: provider.to_owned(), ..Default::default() };
    if provider != "queue" {
        return t;
    }
    t.metadata = meta
        .filter(|(k, v)| k.as_ref() != "is_queued" && k.as_ref().len() <= 64 && v.as_ref().len() <= MAX_META_LEN)
        .take(MAX_META_ENTRIES)
        .map(|(k, v)| (k.as_ref().to_owned(), v.as_ref().to_owned()))
        .collect();
    t.added_by = ADDED_BY_KEYS
        .iter()
        .find_map(|k| t.metadata.get(*k).and_then(|v| user_of(v)))
        .unwrap_or_default();
    log_queue_metadata(&t);
    t
}

/// DEBUG once per queued uid (cluster updates repeat the same queue): the metadata Spotify
/// sends with queued tracks, to verify which key names who added it in a Jam.
fn log_queue_metadata(t: &RemoteTrack) {
    static SEEN: Mutex<std::collections::VecDeque<String>> = Mutex::new(std::collections::VecDeque::new());
    let key = format!("{}|{}", t.uid, t.uri);
    {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if seen.contains(&key) {
            return;
        }
        if seen.len() >= 200 {
            seen.pop_front();
        }
        seen.push_back(key);
    }
    let mut keys: Vec<_> = t.metadata.iter().map(|(k, v)| format!("{k}={v}")).collect();
    keys.sort();
    log::debug!(
        "connect: queued {} (uid {}) added_by {:?}, metadata {{{}}}",
        t.uri, t.uid, t.added_by, keys.join(", ")
    );
}

async fn add_to_queue(session: &Session, meta: RemoteTrack) -> Result<ConnectRequest, CoreError> {
    let uri = &meta.uri;
    let id = library::id_from_uri(uri, "track")
        .ok_or_else(|| CoreError::NotFound { msg: format!("can't queue {uri}") })?
        .to_owned();
    let track = library::hydrate_tracks(session, &[id.clone()])
        .await?
        .pop()
        .ok_or_else(|| CoreError::NotFound { msg: format!("track {id}") })?;
    if !meta.added_by.is_empty() {
        log::debug!("add_to_queue {id} added by {}", meta.added_by);
    }
    Ok(ConnectRequest::AddToQueue { track, meta })
}

/// Tracks in next we never published (no or unknown uid) are additions: Jam guests queue by
/// sending set_queue with the new track in it. Hydrate those for the player.
async fn set_queue(session: &Session, sh: &Arc<Shared>, next: Vec<RemoteTrack>) -> Result<ConnectRequest, CoreError> {
    let known: std::collections::HashSet<String> = sh
        .local
        .borrow()
        .as_ref()
        .map(|l| l.track.iter().chain(&l.prev_tracks).chain(&l.next_tracks).map(|t| t.uid.clone()).collect())
        .unwrap_or_default();
    let mut new_ids: Vec<String> = next
        .iter()
        .filter(|t| t.uid.is_empty() || !known.contains(&t.uid))
        .filter_map(|t| library::id_from_uri(&t.uri, "track").map(str::to_owned))
        .collect();
    new_ids.sort();
    new_ids.dedup();
    let added = if new_ids.is_empty() {
        Vec::new()
    } else {
        log::info!("set_queue adds {} track(s)", new_ids.len());
        library::hydrate_tracks(session, &new_ids).await?
    };
    Ok(ConnectRequest::SetQueue { next, added })
}

/// Context uri; the desktop sends "-" in autoplay, the original context is in reporting.uri.
fn context_uri_of(ctx: &librespot_protocol::context::Context) -> Option<String> {
    let valid = |u: &String| u.starts_with("spotify:");
    Some(ctx.uri().to_owned())
        .filter(valid)
        .or_else(|| ctx.metadata.get("reporting.uri").cloned().filter(valid))
}

/// Track ids of a context: inline pages when complete, else resolved by uri.
async fn context_ids(session: &Session, ctx: &librespot_protocol::context::Context) -> Vec<String> {
    let mut ids = Vec::new();
    for page in &ctx.pages {
        library::page_track_ids(&page.tracks, &mut ids);
    }
    let partial = ctx
        .pages
        .iter()
        .any(|p| p.has_next_page_url() || (p.tracks.is_empty() && p.has_page_url()));
    if ids.is_empty() || partial {
        if let Some(uri) = context_uri_of(ctx) {
            // Autoplay sessions name a station: resolve the context it's based on.
            let base = uri.replace("station:", "");
            for u in [uri.as_str(), base.as_str()] {
                match library::context_track_ids(session, u).await {
                    Ok(v) if !v.is_empty() => return v,
                    Ok(_) => log::warn!("context {u}: no tracks"),
                    Err(e) => log::warn!("context {u}: {e}"),
                }
            }
        }
    }
    ids
}

fn stub(id: &str) -> TrackInfo {
    TrackInfo {
        id: id.to_owned(),
        title: String::new(),
        artists: String::new(),
        album: String::new(),
        image_url: None,
        duration_ms: 0,
        artist_refs: Vec::new(),
        album_id: None,
    }
}

/// Hydrate ids and find the start: start_id (put in front when not in the list), else -1.
/// Big contexts: only a window around the start is hydrated now (the sender waits for the
/// reply), the rest come back as stubs (returned ids) for fill_stubs.
async fn hydrate_with_start(
    session: &Session,
    mut ids: Vec<String>,
    start_id: Option<String>,
) -> Result<(Vec<TrackInfo>, i32, Vec<String>), CoreError> {
    if let Some(id) = &start_id {
        if !ids.contains(id) {
            ids.insert(0, id.clone());
        }
    }
    let at = start_id.as_ref().and_then(|id| ids.iter().position(|i| i == id)).unwrap_or(0);
    let window = if ids.len() <= HYDRATE_ALL_UP_TO {
        0..ids.len()
    } else {
        at.saturating_sub(HYDRATE_BEFORE)..(at + HYDRATE_AFTER).min(ids.len())
    };
    let hydrated = library::hydrate_tracks(session, &ids[window.clone()]).await?;
    let mut by_id: HashMap<String, TrackInfo> =
        hydrated.into_iter().map(|t| (t.id.clone(), t)).collect();
    let mut stubs = Vec::new();
    let mut tracks = Vec::with_capacity(ids.len());
    for (i, id) in ids.iter().enumerate() {
        if window.contains(&i) {
            // No metadata: unavailable, drop it.
            if let Some(t) = by_id.remove(id) {
                tracks.push(t);
            }
        } else {
            stubs.push(id.clone());
            tracks.push(stub(id));
        }
    }
    if tracks.is_empty() {
        return Err(CoreError::NotFound { msg: "nothing playable in this context".into() });
    }
    let start = start_id.and_then(|id| tracks.iter().position(|t| t.id == id));
    Ok((tracks, start.map_or(-1, |i| i as i32), stubs))
}

fn track_id(uri: &str) -> Option<String> {
    library::id_from_uri(uri.split('?').next().unwrap_or(""), "track").map(str::to_owned)
}

async fn load_from_play(
    session: &Session,
    p: PlayCommand,
) -> Result<(ConnectRequest, Vec<String>), CoreError> {
    let ids = context_ids(session, &p.context).await;
    let skip = p.options.skip_to.clone().unwrap_or_default();
    // skip_to names the start by uri, uid (of a context page track) or index; resolve it to an
    // id before hydrating, which drops unavailable tracks and so shifts indices.
    let start_id = skip
        .track_uri
        .as_deref()
        .and_then(track_id)
        .or_else(|| {
            let uid = skip.track_uid.as_deref().filter(|u| !u.is_empty())?;
            p.context.pages.iter().flat_map(|pg| pg.tracks.iter()).find(|t| t.uid() == uid).and_then(library::context_track_id)
        })
        .or_else(|| skip.track_index.and_then(|i| ids.get(i as usize).cloned()));
    let (tracks, start_index, stubs) = hydrate_with_start(session, ids, start_id).await?;
    let over = p.options.player_options_override.as_ref();
    Ok((ConnectRequest::Load {
        tracks,
        start_index,
        position_ms: p.options.seek_to.unwrap_or_default() as u64,
        paused: p.options.initially_paused.unwrap_or_default(),
        context_uri: context_uri_of(&p.context),
        shuffle: over.and_then(|o| o.shuffling_context),
        repeat_context: over.and_then(|o| o.repeating_context),
        repeat_track: over.and_then(|o| o.repeating_track),
        queued: Vec::new(),
        queued_meta: Vec::new(),
    }, stubs))
}

/// A transfer from a Fastify core client carries only its published window (current + MAX_NEXT
/// next, queued ones included) as a complete-looking page, so a page that fills the window may be
/// a cut-off context. Only kinds whose full track list can be resolved by uri qualify.
fn may_be_window(inline: &[String], queued: usize, uri: &str) -> bool {
    let resolvable = ["playlist", "album", "artist"].iter().any(|k| library::id_from_uri(uri, k).is_some())
        || uri.ends_with(":collection")
        || uri == "spotify:collection:tracks";
    resolvable && inline.len() + queued >= MAX_NEXT
}

/// Full context by uri, falling back to the inline tracks when resolving fails or the current
/// track isn't in it. A shuffled sender's page is in its shuffle order; the receiver reshuffles.
async fn resolve_full_context(session: &Session, uri: &str, inline: Vec<String>, start_id: Option<&str>) -> Vec<String> {
    match library::context_track_ids(session, uri).await {
        Ok(full) => pick_full_context(uri, inline, full, start_id),
        Err(e) => {
            log::warn!("transfer: resolving {uri} failed, keeping {} inline track(s): {e}", inline.len());
            inline
        }
    }
}

fn pick_full_context(uri: &str, inline: Vec<String>, full: Vec<String>, start_id: Option<&str>) -> Vec<String> {
    if full.len() <= inline.len() {
        log::debug!("transfer: {uri} resolves to {} track(s), inline page ({}) was complete", full.len(), inline.len());
        return inline;
    }
    if start_id.is_some_and(|id| !full.iter().any(|f| f == id)) {
        log::warn!("transfer: current track not in resolved {uri} ({} tracks), keeping {} inline", full.len(), inline.len());
        return inline;
    }
    log::info!("transfer: inline page of {} track(s) was a window, resolved {uri} to {}", inline.len(), full.len());
    full
}

async fn load_from_transfer(
    session: &Session,
    t: TransferState,
) -> Result<(ConnectRequest, Vec<String>), CoreError> {
    let ctx = t.current_session.context.clone().unwrap_or_default();
    let playing_queue = t.queue.is_playing_queue();
    let current = if playing_queue { t.queue.tracks.first() } else { t.playback.current_track.as_ref() };
    let start_id = current.and_then(library::context_track_id);
    log::info!(
        "transfer: context {:?}, track {:?}, {} queued, paused {}",
        ctx.uri, start_id, t.queue.tracks.len(), t.playback.is_paused()
    );
    let mut ids = context_ids(session, &ctx).await;
    if let Some(uri) = context_uri_of(&ctx).filter(|u| may_be_window(&ids, t.queue.tracks.len(), u)) {
        ids = resolve_full_context(session, &uri, ids, start_id.as_deref()).await;
    }
    let (tracks, start_index, stubs) = hydrate_with_start(session, ids, start_id).await?;
    let queued_ids: Vec<String> = t
        .queue
        .tracks
        .iter()
        .skip(usize::from(playing_queue))
        .filter_map(library::context_track_id)
        .collect();
    let queued_meta: Vec<RemoteTrack> = t
        .queue
        .tracks
        .iter()
        .skip(usize::from(playing_queue))
        .map(|q| queue_entry(q.uri(), q.uid(), "queue", q.metadata.iter()))
        .collect();
    let queued = if queued_ids.is_empty() {
        Vec::new()
    } else {
        library::hydrate_tracks(session, &queued_ids).await.unwrap_or_default()
    };
    let paused = t.playback.is_paused();
    let mut position = t.playback.position_as_of_timestamp().max(0) as u64;
    // timestamp: when the track was at position_as_of_timestamp (the desktop sends 0 + start time).
    if !paused && t.playback.timestamp() > 0 {
        position += now_ms().saturating_sub(t.playback.timestamp() as u64);
    }
    let opts = t.options.as_ref();
    Ok((ConnectRequest::Load {
        tracks,
        start_index,
        position_ms: position,
        paused,
        context_uri: context_uri_of(&ctx),
        shuffle: Some(opts.is_some_and(|o| o.shuffling_context())),
        repeat_context: Some(opts.is_some_and(|o| o.repeating_context())),
        repeat_track: Some(opts.is_some_and(|o| o.repeating_track())),
        queued,
        queued_meta,
    }, stubs))
}

// ---- Cluster -> RemoteState, remote control ----

fn remote_track(t: &ProvidedTrack) -> RemoteTrack {
    queue_entry(&t.uri, &t.uid, &t.provider, t.metadata.iter())
}

/// One line: active device + its play state and origin, then all devices.
/// Another device became active without playing while we play: claim it back only when it's the
/// phone's own Spotify app (Connect name = phone model). Android wakes that app on Bluetooth/car
/// connect and it grabs the active device silently, which would pause the phone on every connect.
/// Any other device (e.g. a paused transfer from the PC) takes over like a playing one.
fn parse_device_type(kind: &str) -> Result<DeviceType, CoreError> {
    let wanted = kind.to_ascii_uppercase();
    DeviceType::VALUES
        .iter()
        .copied()
        .find(|t| format!("{t:?}") == wanted)
        .ok_or_else(|| CoreError::Other { msg: format!("unknown Connect device type {kind:?}") })
}

fn claims_back(name: &str, other_playing: bool, we_play: bool, phone_app: &str) -> bool {
    !other_playing && we_play && !phone_app.is_empty() && name == phone_app
}

fn cluster_summary(c: &Cluster, me: &str) -> String {
    let name = |id: &str| {
        if id == me {
            "me".to_owned()
        } else {
            c.device.get(id).map_or_else(|| format!("{id} (gone)"), |d| d.name.clone())
        }
    };
    let active = if c.active_device_id.is_empty() { "none".to_owned() } else { name(&c.active_device_id) };
    let state = c.player_state.as_ref().map_or("no state".to_owned(), |p| {
        let o = p.play_origin.as_ref();
        format!(
            "{}, track {}, origin {}/{}",
            match (p.is_playing, p.is_paused) {
                (true, false) => "playing",
                (true, true) => "paused",
                _ => "stopped",
            },
            p.track.as_ref().map_or("-", |t| t.uri.as_str()),
            o.map_or("-", |o| o.feature_identifier.as_str()),
            o.map_or("-", |o| o.device_identifier.as_str()),
        )
    });
    let mut devices: Vec<String> = c.device.keys().map(|id| name(id)).collect();
    devices.sort();
    format!("active {active}: {state}; devices: {}", devices.join(", "))
}

fn publish(tx: &watch::Sender<RemoteState>, c: &Cluster, me: &str, confirmed: bool) {
    let mut devices: Vec<RemoteDevice> = c
        .device
        .iter()
        .filter(|(id, d)| id.as_str() != me && !d.capabilities.hidden)
        .map(|(id, d)| RemoteDevice {
            id: id.clone(),
            name: d.name.clone(),
            kind: format!("{:?}", d.device_type.enum_value_or_default()).to_lowercase(),
            volume: d.volume,
            volume_steps: match (d.capabilities.disable_volume, d.capabilities.volume_steps) {
                (true, _) => 0,
                (false, n) if n > 0 => n as u32,
                _ => 16,
            },
            can_play: d.can_play,
        })
        .collect();
    devices.sort_by(|a, b| a.name.cmp(&b.name));
    let active = Some(c.active_device_id.clone()).filter(|a| !a.is_empty() && a != me);
    let mut next = RemoteState {
        ready: true,
        devices,
        active_device_id: active.clone(),
        active_is_me: c.active_device_id == me || (c.active_device_id.is_empty() && confirmed),
        ..Default::default()
    };
    if let (Some(_), Some(p)) = (active, c.player_state.as_ref()) {
        let playing = p.is_playing && !p.is_paused;
        // Position is reported at p.timestamp; the server stamps the push with its own clock.
        let mut pos = p.position_as_of_timestamp.max(0) as u64;
        if playing && p.timestamp > 0 && c.server_timestamp_ms > p.timestamp {
            pos += ((c.server_timestamp_ms - p.timestamp) as f64 * p.playback_speed.max(0.0)) as u64;
        }
        let duration = p.duration.max(0) as u64;
        let opts = p.options.as_ref();
        next.track = p.track.as_ref().map(remote_track);
        next.is_playing = playing;
        next.position_ms = if duration > 0 { pos.min(duration) } else { pos };
        next.position_at_ms = now_ms();
        next.duration_ms = duration;
        next.shuffle = opts.is_some_and(|o| o.shuffling_context);
        next.repeat_context = opts.is_some_and(|o| o.repeating_context);
        next.repeat_track = opts.is_some_and(|o| o.repeating_track);
        next.context_uri = Some(p.context_uri.clone()).filter(|u| !u.is_empty());
        // Unfiltered (delimiters, episodes too): set_queue sends them back as they were.
        next.prev_tracks = p.prev_tracks.iter().map(remote_track).collect();
        next.next_tracks = p.next_tracks.iter().map(remote_track).collect();
        next.queue_revision = p.queue_revision.clone();
    }
    tx.send_modify(|st| {
        next.version = st.version + 1;
        *st = next;
    });
}

fn track_json(t: &RemoteTrack) -> Option<Value> {
    let mut v = json!({ "uri": connect_uri(&t.uri)?, "uid": t.uid, "provider": t.provider });
    if t.provider == "queue" {
        let mut meta: serde_json::Map<String, Value> =
            t.metadata.iter().map(|(k, v)| (k.clone(), Value::from(v.as_str()))).collect();
        meta.insert("is_queued".into(), "true".into());
        v["metadata"] = Value::Object(meta);
    }
    Some(v)
}

fn invalid_track(id_or_uri: &str) -> CoreError {
    CoreError::other(format!("invalid track id or uri {id_or_uri:?}"))
}

pub(crate) fn command_json(cmd: &RemoteCommand) -> Result<Value, CoreError> {
    let mut c = match cmd {
        RemoteCommand::Pause => json!({ "endpoint": "pause" }),
        RemoteCommand::Resume => json!({ "endpoint": "resume" }),
        RemoteCommand::SkipNext => json!({ "endpoint": "skip_next" }),
        RemoteCommand::SkipPrev => json!({ "endpoint": "skip_prev" }),
        RemoteCommand::SeekTo { position_ms } => {
            json!({ "endpoint": "seek_to", "value": position_ms, "position": 0 })
        }
        RemoteCommand::SetShuffle { on } => {
            json!({ "endpoint": "set_shuffling_context", "value": on })
        }
        RemoteCommand::SetRepeat { context, track } => json!({
            "endpoint": "set_options", "repeating_context": context, "repeating_track": track,
        }),
        RemoteCommand::SkipTo { track } => {
            json!({ "endpoint": "skip_next", "track": track_json(track).ok_or_else(|| invalid_track(&track.uri))? })
        }
        RemoteCommand::AddToQueue { track_id } => json!({
            "endpoint": "add_to_queue",
            "track": {
                "uri": track_uri(track_id).ok_or_else(|| invalid_track(track_id))?,
                "metadata": { "is_queued": "true" },
                "provider": "queue",
            },
        }),
        RemoteCommand::SetQueue { next, prev, revision } => json!({
            "endpoint": "set_queue",
            "next_tracks": next.iter().filter_map(track_json).collect::<Vec<_>>(),
            "prev_tracks": prev.iter().filter_map(track_json).collect::<Vec<_>>(),
            "queue_revision": revision,
        }),
        RemoteCommand::Play { context_uri, track_ids, start_index, position_ms, shuffle } => {
            // Reject instead of skipping: dropping an id would shift start_index.
            let uris = track_ids
                .iter()
                .map(|id| track_uri(id).ok_or_else(|| invalid_track(id)))
                .collect::<Result<Vec<_>, _>>()?;
            let start = uris.get(*start_index as usize).cloned();
            let context = match context_uri {
                Some(uri) => json!({ "uri": uri, "url": format!("context://{uri}") }),
                // No context: hand the list over as one page, named after the start track.
                None => json!({
                    "uri": start.clone().unwrap_or_default(),
                    "pages": [{ "tracks": uris.iter().map(|u| json!({ "uri": u })).collect::<Vec<_>>() }],
                }),
            };
            let mut options = json!({});
            if let Some(uri) = start {
                options["skip_to"] = json!({ "track_uri": uri, "track_index": start_index });
            }
            if *position_ms > 0 {
                options["seek_to"] = json!(position_ms);
            }
            if let Some(on) = shuffle {
                options["player_options_override"] = json!({ "shuffling_context": on });
            }
            json!({
                "endpoint": "play",
                "context": context,
                "play_origin": { "feature_identifier": "fastify" },
                "options": options,
            })
        }
        RemoteCommand::Volume { .. } => unreachable!("volume has its own endpoint"),
    };
    c["logging_params"] = json!({
        "command_id": uuid::Uuid::new_v4().simple().to_string(),
        "command_initiated_time": now_ms(),
    });
    Ok(json!({ "command": c }))
}

fn json_headers() -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    h
}

/// Send cmd to device to.
pub async fn command(session: &Session, to: &str, cmd: &RemoteCommand) -> Result<(), CoreError> {
    let from = session.device_id().to_owned();
    let (method, path, body) = match cmd {
        RemoteCommand::Volume { volume } => (
            Method::PUT,
            format!("/connect-state/v1/connect/volume/from/{from}/to/{to}"),
            json!({ "volume": (*volume).min(65535) }),
        ),
        _ => (
            Method::POST,
            format!("/connect-state/v1/player/command/from/{from}/to/{to}"),
            command_json(cmd)?,
        ),
    };
    let body = serde_json::to_vec(&body).map_err(CoreError::other)?;
    log::info!("connect {path}: {}", String::from_utf8_lossy(&body));
    session.spclient().request(&method, &path, Some(json_headers()), Some(&body)).await?;
    Ok(())
}

/// Move playback from device from to device to.
pub async fn transfer(session: &Session, from: &str, to: &str) -> Result<(), CoreError> {
    let body = serde_json::to_vec(&json!({
        "transfer_options": { "restore_paused": "restore" },
        "command_id": uuid::Uuid::new_v4().simple().to_string(),
    }))
    .map_err(CoreError::other)?;
    let path = format!("/connect-state/v1/connect/transfer/from/{from}/to/{to}");
    log::info!("connect {path}");
    session.spclient().request(&Method::POST, &path, Some(json_headers()), Some(&body)).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn device_type_parses_lowercase_names() {
        assert_eq!(super::parse_device_type("computer").unwrap(), super::DeviceType::COMPUTER);
        assert_eq!(super::parse_device_type("Speaker").unwrap(), super::DeviceType::SPEAKER);
        assert!(super::parse_device_type("toaster").is_err());
    }

    use super::*;

    const ME: &str = "me-id";

    fn ids(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("t{i}")).collect()
    }

    #[test]
    fn transfer_page_filling_the_window_may_be_cut_off() {
        let pl = "spotify:playlist:abc";
        assert!(may_be_window(&ids(80), 1, pl));
        assert!(may_be_window(&ids(79), 1, pl));
        assert!(!may_be_window(&ids(40), 1, pl));
        assert!(may_be_window(&ids(80), 0, "spotify:user:u:collection"));
        assert!(may_be_window(&ids(80), 0, "spotify:album:x"));
        assert!(!may_be_window(&ids(80), 0, "spotify:station:playlist:abc"));
        assert!(!may_be_window(&ids(80), 0, "spotify:track:abc"));
    }

    #[test]
    fn full_context_replaces_window_only_when_it_has_the_current_track() {
        let uri = "spotify:playlist:abc";
        let inline: Vec<String> = ids(890)[500..580].to_vec();
        assert_eq!(pick_full_context(uri, inline.clone(), ids(890), Some("t500")).len(), 890);
        assert_eq!(pick_full_context(uri, inline.clone(), ids(890), None).len(), 890);
        assert_eq!(pick_full_context(uri, inline.clone(), ids(890), Some("gone")), inline);
        assert_eq!(pick_full_context(uri, inline.clone(), ids(80), Some("t500")), inline);
    }

    fn hub_playing(phone_app: &str) -> Hub {
        let hub = Hub::new();
        hub.set_phone_app(phone_app);
        hub.sh.local.send_replace(Some(LocalPlayer {
            name: "Fastify (Pixel 9)".into(),
            track: None,
            is_playing: true,
            is_buffering: false,
            position_ms: 0,
            position_at_ms: 0,
            duration_ms: 0,
            shuffle: false,
            repeat_context: false,
            repeat_track: false,
            context_uri: None,
            prev_tracks: vec![],
            next_tracks: vec![],
            volume: 0,
        }));
        *hub.sh.activity.lock().unwrap() = Activity::Confirmed { since_ms: 0 };
        hub
    }

    /// Cluster where device "other-id" named `name` is active and paused.
    fn other_active_paused(name: &str) -> Cluster {
        let mut c = Cluster::new();
        c.active_device_id = "other-id".into();
        let mut d = DeviceInfo::new();
        d.name = name.into();
        c.device.insert("other-id".into(), d);
        let mut p = PlayerState::new();
        p.is_playing = true;
        p.is_paused = true;
        c.player_state = MessageField::some(p);
        c
    }

    fn deactivated(hub: &Hub) -> bool {
        let mut rx = hub.sh.requests_rx.try_lock().unwrap();
        std::iter::from_fn(|| rx.try_recv().ok()).any(|r| matches!(r.command, ConnectRequest::Deactivated))
    }

    #[test]
    fn claims_back_only_the_phones_own_spotify_app() {
        assert!(claims_back("Pixel 9", false, true, "Pixel 9"));
        assert!(!claims_back("spotatui", false, true, "Pixel 9"));
        assert!(!claims_back("Pixel 9", true, true, "Pixel 9"));
        assert!(!claims_back("Pixel 9", false, false, "Pixel 9"));
        assert!(!claims_back("Pixel 9", false, true, ""));
    }

    #[test]
    fn phone_app_grabbing_active_silently_is_claimed_back() {
        let hub = hub_playing("Pixel 9");
        hub.sh.on_cluster(&other_active_paused("Pixel 9"), ME);
        assert!(matches!(*hub.sh.activity.lock().unwrap(), Activity::Pending { .. }));
        assert!(!deactivated(&hub));
    }

    #[test]
    fn paused_transfer_from_another_device_takes_over() {
        let hub = hub_playing("Pixel 9");
        hub.sh.on_cluster(&other_active_paused("spotatui"), ME);
        assert_eq!(*hub.sh.activity.lock().unwrap(), Activity::Inactive);
        assert!(deactivated(&hub));
    }

    #[test]
    fn queued_track_keeps_metadata_and_added_by() {
        let t = json_track(&json!({
            "uri": "spotify:track:4uLU6hMCjMI75M1A2tKUQC", "uid": "q1", "provider": "queue",
            "metadata": {"is_queued": "true", "added_by_username": "spotify:user:alice", "x": "1"},
        }));
        assert_eq!(t.added_by, "alice");
        assert_eq!(t.metadata.get("x").map(String::as_str), Some("1"));
        assert!(!t.metadata.contains_key("is_queued"));
        let back = track_json(&t).unwrap();
        assert_eq!(back["metadata"]["added_by_username"], "spotify:user:alice");
        assert_eq!(back["metadata"]["is_queued"], "true");
    }

    #[test]
    fn context_track_has_no_queue_metadata() {
        let t = json_track(&json!({"uri": "spotify:track:abc", "provider": "context", "metadata": {"added_by": "bob"}}));
        assert!(t.added_by.is_empty() && t.metadata.is_empty());
        let q = json_queue_track(&json!({"uri": "spotify:track:abc", "metadata": {"queued_by": "bob"}}), Some("queue"));
        assert_eq!(q.added_by, "bob");
    }

    const ID: &str = "4uLU6hMCjMI75M1A2tKUQC";

    #[test]
    fn malformed_track_uris_are_never_sent() {
        let doubled = format!("spotify:track:spotify:track:{ID}");
        let fixed = RemoteTrack { uri: doubled.clone(), provider: "queue".into(), ..Default::default() };
        assert_eq!(provided(&fixed).unwrap().uri, format!("spotify:track:{ID}"));
        let bad = RemoteTrack { uri: "spotify:track:spotify:track:abc".into(), ..Default::default() };
        assert!(provided(&bad).is_none());
        assert_eq!(connect_uri("spotify:episode:x").as_deref(), Some("spotify:episode:x"));

        assert!(command_json(&RemoteCommand::AddToQueue { track_id: "abc".into() }).is_err());
        let q = command_json(&RemoteCommand::AddToQueue { track_id: doubled.clone() }).unwrap();
        assert_eq!(q["command"]["track"]["uri"], format!("spotify:track:{ID}"));
        let play = |ids: Vec<String>| RemoteCommand::Play { context_uri: None, track_ids: ids, start_index: 0, position_ms: 0, shuffle: None };
        assert!(command_json(&play(vec![ID.into(), "abc".into()])).is_err());
        let p = command_json(&play(vec![doubled])).unwrap();
        assert_eq!(p["command"]["options"]["skip_to"]["track_uri"], format!("spotify:track:{ID}"));
        let set = RemoteCommand::SetQueue { next: vec![fixed, bad], prev: Vec::new(), revision: String::new() };
        assert_eq!(command_json(&set).unwrap()["command"]["next_tracks"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn invalid_track_uri_register_error_is_recognised() {
        let e = CoreError::other(r#"400 {"error_type":"INVALID_TRACK_URI","message":"Could not create gid from track uri"}"#);
        assert!(is_invalid_track_uri(&e));
        assert!(!is_invalid_track_uri(&CoreError::other("503")));
    }
}

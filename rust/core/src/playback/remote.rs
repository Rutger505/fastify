//! Controlling playback on another Spotify Connect device (phone, PC, speaker) or in a Jam, shared
//! by the Android app and fastui.
//!
//! [`Remote`] is pure: the account's device cluster, which [`Target`] the playback controls act on,
//! optimistic updates, position extrapolation, and the [`RemoteCommand`]s a [`RemoteAction`]
//! becomes plus where they go. [`super::remote_control`] sends them.
//!
//! Transfers: [`Remote::transfer`] starts a switch; it ends when the cluster names the new device,
//! playback arrived here ([`Remote::taken_over`]), the server refuses, or [`SWITCH_TIMEOUT`]
//! passes. No playback commands in between.
//!
//! The cluster excludes this client's own device (`active_is_me`), so targets are always other
//! devices. Jams: guest in CONTROL mode only (`listen_here = false`); commands are plain Connect
//! commands to the host's device (`JamInfo::host_device_id`), now playing comes from the cluster
//! like for any device (`jam_command` is only for listening here).

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use log::{debug, info, warn};

use super::rules::{self, Origin};
use crate::{JamInfo, RemoteCommand, RemoteDevice, RemoteState, RemoteTrack, TrackInfo};

/// Upcoming remote tracks whose metadata is fetched (titles, covers).
const META_AHEAD: usize = 50;
/// Metadata cache size before it's dropped (long sessions).
const META_MAX: usize = 3000;
/// Connect volume range.
const VOLUME_MAX: u32 = 65_535;
/// Play without a context hands the device the whole list up to this many tracks, else this many
/// from the start one.
const PLAY_LIST_MAX: usize = 200;
/// A transfer not completed within this failed.
pub const SWITCH_TIMEOUT: Duration = Duration::from_secs(8);
/// Spotify can keep naming a Jam as current for a while after it ended for this account.
const ENDED_JAM_TTL: Duration = Duration::from_secs(30);
/// Spotify clients restart the track on skip_prev once it played this long.
const RESTART_MS: u64 = 3000;

/// What the playback keys control.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Local,
    /// Connect device id.
    Device(String),
    /// Session id of the Jam this account is a guest in.
    Jam(String),
}

#[derive(Debug, Clone)]
pub struct Outgoing {
    /// Connect device id the commands go to (a Jam's host device for a Jam).
    pub device: String,
    /// Relay through this Jam session instead of commanding `device`.
    pub jam: Option<String>,
    /// Sent in order; the first failure stops the rest.
    pub cmds: Vec<RemoteCommand>,
    pub label: String,
    /// Device name / Jam for logs and notices.
    pub to: String,
}

/// A playback action from the UI, independent of where it goes.
#[derive(uniffi::Enum, Debug, Clone)]
pub enum RemoteAction {
    PlayPause,
    Pause,
    Resume,
    Next,
    /// Always the previous track, also late in the current one.
    Previous,
    /// The device's own "previous": restarts the track after a few seconds.
    RestartOrPrevious,
    SeekBy { ms: i64 },
    SeekTo { position_ms: u64 },
    ToggleShuffle,
    SetShuffle { on: bool },
    /// Off -> context -> track -> off, like Spotify.
    CycleRepeat,
    SetRepeat { context: bool, track: bool },
    /// Percent points.
    VolumeBy { percent: i32 },
    Queue { track: TrackInfo },
    /// Index into [`Remote::queue`]'s upcoming list.
    SkipTo { index: u32 },
    /// This many tracks back (1 = the previous one).
    SkipBack { count: u32 },
    /// Index into [`Remote::queue`]'s upcoming list.
    Remove { index: u32 },
    /// Indices into [`Remote::queue`]'s upcoming list, `to` after the move; `origin`: the section
    /// it goes to ([`rules::moved_origin`]).
    Move { from: u32, to: u32, origin: Origin },
    /// `start: None` = the whole context: first track, or a random one when the device shuffles.
    /// `shuffle: None` keeps the device's.
    Play { context_uri: Option<String>, tracks: Vec<TrackInfo>, start: Option<u32>, shuffle: Option<bool> },
}

/// A Connect transfer to send; None = this client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transfer {
    pub id: u64,
    pub from: Option<String>,
    pub to: Option<String>,
    /// Names for logs.
    pub from_name: String,
    pub to_name: String,
}

/// What picking a device comes down to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pick {
    Transfer(Transfer),
    /// Playback is there already: only the controls move.
    Control,
    /// Nothing plays anywhere, so there is nothing to move. [`Remote::attach`] still controls it.
    Idle,
}

/// A transfer in progress.
#[derive(Debug, Clone)]
struct Switch {
    transfer: Transfer,
    deadline: Instant,
}

/// Playback on this client, for the auto-attach and transfer decisions.
#[derive(uniffi::Record, Debug, Clone, Copy, Default)]
pub struct LocalPlay {
    pub playing: bool,
    pub has_track: bool,
    /// Listed as a Connect device: without that nothing can be transferred from/to here.
    pub listed: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueueEntry {
    pub track: TrackInfo,
    /// "context", "queue" (hand-queued) or "autoplay".
    pub provider: String,
    pub added_by: String,
}

/// Delimiters, episodes etc. stay in the state (set_queue sends them back), not in the UI.
fn playable(t: &RemoteTrack) -> bool {
    t.uri.starts_with("spotify:track:")
}

fn track_id(t: &RemoteTrack) -> &str {
    t.uri.trim_start_matches("spotify:track:")
}

fn remote_track(id: &str, provider: &str) -> RemoteTrack {
    RemoteTrack { uri: format!("spotify:track:{id}"), provider: provider.into(), ..Default::default() }
}

/// Position at `now` (epoch ms), extrapolated while playing, clamped to the duration.
pub fn extrapolate(s: &RemoteState, now: u64) -> u64 {
    let mut p = s.position_ms;
    if s.is_playing {
        p += now.saturating_sub(s.position_at_ms);
    }
    if s.duration_ms > 0 { p.min(s.duration_ms) } else { p }
}

#[derive(Default)]
pub struct Remote {
    /// Last cluster state from the core.
    server: Option<RemoteState>,
    /// `server` plus optimistic changes from our own commands (reset by the next state).
    view: Option<RemoteState>,
    /// Device the keys control (follows the active device).
    device: Option<String>,
    /// The user chose local while this device was active: don't auto-attach to it until
    /// another device (or none) is active.
    local_for: Option<String>,
    /// The account's Jam (from jam_get). As a guest the keys always control it.
    jam: Option<JamInfo>,
    /// Jam that just ended for us, see [`ENDED_JAM_TTL`].
    ended_jam: Option<(String, Instant)>,
    switch: Option<Switch>,
    switch_id: u64,
    meta: HashMap<String, TrackInfo>,
    meta_pending: HashSet<String>,
    /// Last failed command, shown in the bar until one succeeds.
    pub error: Option<String>,
    /// This client in notices ("this phone").
    here: String,
    /// Tests: commands and transfers only to/from this Connect device (also a Jam's host device).
    only: Option<String>,
    /// A switch that can't start its transfer yet: (placeholder id, name), see [`Self::begin_pending`].
    pending: Option<(String, String)>,
}

impl Remote {
    pub fn new(here: &str, only: Option<String>) -> Self {
        Self { here: here.to_owned(), only, ..Default::default() }
    }

    pub fn target(&self) -> Target {
        if let Some(j) = self.guest_jam() {
            return Target::Jam(j.session_id.clone());
        }
        match &self.device {
            Some(d) => Target::Device(d.clone()),
            None => Target::Local,
        }
    }

    pub fn is_remote(&self) -> bool {
        self.target() != Target::Local
    }

    /// The Connect device the keys' commands go to: the target device, or for a Jam its host
    /// device (the account's own device when that one listens along).
    /// None: local, or a Jam without a known host device.
    pub fn control_device(&self) -> Option<String> {
        match self.target() {
            Target::Local => None,
            Target::Device(id) => Some(id),
            Target::Jam(_) => {
                let j = self.guest_jam()?;
                // Listening along: volume and pause are our own device's.
                let own = if j.listening_here { self.active_elsewhere() } else { None };
                own.or_else(|| Some(j.host_device_id.clone()).filter(|id| !id.is_empty()))
            }
        }
    }

    pub fn state(&self) -> Option<&RemoteState> {
        self.view.as_ref()
    }

    pub fn devices(&self) -> &[RemoteDevice] {
        self.view.as_ref().map(|s| s.devices.as_slice()).unwrap_or(&[])
    }

    pub fn active_device(&self) -> Option<&str> {
        self.view.as_ref()?.active_device_id.as_deref()
    }

    pub fn jam(&self) -> Option<&JamInfo> {
        self.jam.as_ref()
    }

    fn guest_jam(&self) -> Option<&JamInfo> {
        self.jam.as_ref().filter(|j| !j.is_host)
    }

    pub fn device_name(&self, id: &str) -> String {
        [self.view.as_ref(), self.server.as_ref()]
            .into_iter()
            .flatten()
            .flat_map(|s| s.devices.iter())
            .find(|d| d.id == id)
            .map(|d| d.name.clone())
            .unwrap_or_else(|| "another device".into())
    }

    /// What the keys control, for the indicator; None = local.
    pub fn label(&self) -> Option<String> {
        match self.target() {
            Target::Local => None,
            Target::Device(id) => Some(self.device_name(&id)),
            Target::Jam(_) => {
                let j = self.jam.as_ref()?;
                let host = if j.host_name.is_empty() { "?" } else { &j.host_name };
                Some(if j.host_device_name.is_empty() { format!("Jam · {host}") } else { format!("Jam · {host} on {}", j.host_device_name) })
            }
        }
    }

    /// New cluster state: follow playback moves, attach to a device that plays while local
    /// doesn't, detach when nothing is active. Returns a notice for a target change. During a
    /// transfer the target only changes once playback arrived.
    pub fn on_state(&mut self, s: RemoteState, local: LocalPlay) -> Option<String> {
        self.server = Some(s.clone());
        self.view = Some(s);
        let Some(sw) = &self.switch else {
            let moved = self.follow(local);
            if let (Some(n), Some(_)) = (&moved, self.guest_jam()) {
                debug!("in a Jam, its keys stay: {n}");
                return None;
            }
            if moved.is_some() {
                // An error about the previous target (or a transfer that arrived late after all).
                self.error = None;
            }
            return moved;
        };
        let arrived = match &sw.transfer.to {
            Some(to) => self.active_elsewhere().as_ref() == Some(to),
            None => self.view.as_ref().is_some_and(|s| s.active_is_me),
        };
        if !arrived {
            debug!("transfer to {}: active is {:?}, waiting", sw.transfer.to_name, self.active_elsewhere());
            return None;
        }
        self.arrived()
    }

    /// Playback here changed without a new cluster state (paused by a takeover, cleared).
    pub fn local_changed(&mut self, local: LocalPlay) -> Option<String> {
        if self.switch.is_some() || self.guest_jam().is_some() {
            return None;
        }
        self.follow(local)
    }

    /// The active device unless that's this client.
    fn active_elsewhere(&self) -> Option<String> {
        self.view.as_ref().filter(|s| !s.active_is_me)?.active_device_id.clone()
    }

    fn arrived(&mut self) -> Option<String> {
        let t = self.switch.take()?.transfer;
        // The cluster may still name the old device for a moment: don't re-attach to it.
        self.local_for = if t.to.is_none() { t.from } else { None };
        self.device = t.to;
        self.error = None;
        Some(format!("playback moved from {} to {}", t.from_name, t.to_name))
    }

    /// Set the target from the cluster state (see [`Self::on_state`]).
    fn follow(&mut self, local: LocalPlay) -> Option<String> {
        let s = self.view.clone()?;
        let active = self.active_elsewhere();
        if self.local_for.is_some() && self.local_for != active {
            debug!("local choice for {:?} ends: active is now {active:?}", self.local_for);
            self.local_for = None;
        }
        let name_in = |id: &str| s.devices.iter().find(|d| d.id == id).map(|d| d.name.clone());
        match (self.device.clone(), &active) {
            (Some(t), Some(a)) if &t != a => {
                self.device = Some(a.clone());
                Some(format!("playback moved to {}: keys control it", name_in(a).unwrap_or_else(|| "another device".into())))
            }
            (Some(t), None) => {
                let name = self.device_name(&t);
                self.device = None;
                Some(format!("{name} is no longer active: keys control local playback"))
            }
            (None, Some(a))
                if s.track.is_some()
                    && self.local_for.as_deref() != Some(a.as_str())
                    && ((s.is_playing && !local.playing) || !local.has_track) =>
            {
                self.device = Some(a.clone());
                Some(format!("{} is playing: keys control it", name_in(a).unwrap_or_else(|| "another device".into())))
            }
            _ => None,
        }
    }

    /// Control `id` without moving playback.
    pub fn attach(&mut self, id: &str) {
        self.local_for = None;
        self.device = Some(id.to_owned());
    }

    /// Playback started here: a transfer to here is done, else the controls come back.
    pub fn playing_here(&mut self) -> Option<String> {
        if self.switch.as_ref().is_some_and(|s| s.transfer.to.is_none()) {
            return self.arrived();
        }
        let name = self.device_name(&self.device.clone()?);
        self.choose_local();
        Some(format!("playing here: {name} is no longer controlled"))
    }

    /// The switch to `name` can't start its transfer yet (a Chromecast still launching Spotify):
    /// shown under the placeholder `key` until a transfer replaces it or [`Self::end_pending`].
    pub fn begin_pending(&mut self, key: &str, name: &str) {
        self.pending = Some((key.to_owned(), name.to_owned()));
    }

    /// Ends the pending switch `key`, unless another replaced it.
    pub fn end_pending(&mut self, key: &str) {
        self.pending.take_if(|(k, _)| k == key);
    }

    /// The switch to show: (device id, None = here; name).
    pub fn shown_switch(&self) -> Option<(Option<String>, String)> {
        match &self.switch {
            Some(s) => Some((s.transfer.to.clone(), s.transfer.to_name.clone())),
            None => self.pending.clone().map(|(key, name)| (Some(key), name)),
        }
    }

    /// Controls back to local playback (the remote device keeps playing).
    pub fn choose_local(&mut self) {
        self.local_for = self.active_device().map(str::to_owned);
        self.device = None;
    }

    /// Move playback to `to` (None = here). The source is what the bar shows: the
    /// controlled device, else local playback when something is loaded, else the active device.
    pub fn transfer(&mut self, to: Option<&str>, local: LocalPlay, now: Instant) -> Result<Pick, String> {
        if let Some(to) = self.switching() {
            return Err(format!("still switching to {to}"));
        }
        if let Some(j) = self.guest_jam() {
            return Err(format!("in {}'s Jam: leave it first to move playback", j.host_name));
        }
        let active = self.active_elsewhere();
        let has_track = self.view.as_ref().is_some_and(|s| s.track.is_some());
        let from = match to {
            None => {
                if active.is_none() || !has_track {
                    debug!("pick {}: nothing to move (active {active:?}, has track {has_track})", self.here);
                    self.choose_local();
                    return Ok(Pick::Control);
                }
                active
            }
            Some(to) => {
                if active.as_deref() == Some(to) {
                    self.device = Some(to.to_owned());
                    self.local_for = None;
                    return Ok(Pick::Control);
                }
                let Some(d) = self.devices().iter().find(|d| d.id == to) else {
                    return Err("that device is gone".into());
                };
                if !d.can_play {
                    return Err(format!("{} can't play", d.name));
                }
                if local.has_track && self.device.is_none() {
                    None
                } else if active.is_some() && has_track {
                    active
                } else {
                    return Ok(Pick::Idle);
                }
            }
        };
        if (from.is_none() || to.is_none()) && !local.listed {
            return Err(format!("{} isn't a Connect device", self.here));
        }
        if let Some(only) = &self.only
            && let Some(id) = [from.as_deref(), to].into_iter().flatten().find(|id| id != only)
        {
            return Err(format!("only {only} may be controlled: refusing a transfer involving {}", self.device_name(id)));
        }
        self.switch_id += 1;
        let name = |id: Option<&str>| id.map_or_else(|| self.here.clone(), |id| self.device_name(id));
        let t = Transfer {
            id: self.switch_id,
            from_name: name(from.as_deref()),
            to_name: name(to),
            from,
            to: to.map(str::to_owned),
        };
        self.error = None;
        self.local_for = None;
        self.pending = None;
        self.switch = Some(Switch { transfer: t.clone(), deadline: now + SWITCH_TIMEOUT });
        Ok(Pick::Transfer(t))
    }

    /// Name of the device a transfer is moving playback to.
    pub fn switching(&self) -> Option<&str> {
        self.switch.as_ref().map(|s| s.transfer.to_name.as_str())
    }

    pub fn switch_deadline(&self) -> Option<Instant> {
        self.switch.as_ref().map(|s| s.deadline)
    }

    /// Our own receiver answered a load: a transfer to here is done, or failed with `result`'s
    /// error. Returns a notice (Err: an error).
    pub fn taken_over(&mut self, result: Result<(), String>, local: LocalPlay) -> Option<Result<String, String>> {
        if self.switch.as_ref()?.transfer.to.is_some() {
            return None;
        }
        match result {
            Ok(()) => self.arrived().map(Ok),
            Err(e) => self.switch_failed(&e, local).map(Err),
        }
    }

    /// The server answered transfer `id`. Accepted: the devices still have to follow.
    pub fn transfer_answered(&mut self, id: u64, result: Result<(), String>, local: LocalPlay) -> Option<String> {
        if self.switch.as_ref().is_none_or(|s| s.transfer.id != id) {
            debug!("transfer #{id} answered after it ended: {result:?}");
            return None;
        }
        self.switch_failed(&result.err()?, local)
    }

    /// Give up on a transfer past its deadline; returns the error.
    pub fn check_switch(&mut self, now: Instant, local: LocalPlay) -> Option<String> {
        let sw = self.switch.as_ref().filter(|s| s.deadline <= now)?;
        let gone = sw.transfer.to.as_ref().is_some_and(|to| !self.devices().iter().any(|d| d.id == *to));
        let why = if gone { "the device is gone".into() } else { format!("it didn't take over within {} s", SWITCH_TIMEOUT.as_secs()) };
        self.switch_failed(&why, local)
    }

    fn switch_failed(&mut self, why: &str, local: LocalPlay) -> Option<String> {
        let t = self.switch.take()?.transfer;
        let e = format!("moving playback to {} failed: {why}", t.to_name);
        self.error = Some(e.clone());
        if let Some(n) = self.follow(local) {
            info!("after the failed transfer: {n}");
        }
        Some(e)
    }

    /// The account's Jam from jam_get (None: not in one). Returns a notice when the keys move to
    /// or from a Jam.
    pub fn set_jam(&mut self, jam: Option<JamInfo>, now: Instant) -> Option<String> {
        let jam = match (&self.ended_jam, jam) {
            (Some((id, at)), Some(j)) if *id == j.session_id && now.duration_since(*at) < ENDED_JAM_TTL => {
                debug!("Jam {id} ended, ignoring a read that still has it");
                None
            }
            (_, jam) => {
                self.ended_jam = None;
                jam
            }
        };
        let was = self.guest_jam().map(|j| (j.session_id.clone(), j.host_name.clone()));
        self.jam = jam;
        let is = self.guest_jam().map(|j| j.session_id.clone());
        if was.as_ref().map(|(id, _)| id) == is.as_ref() {
            return None;
        }
        self.error = None;
        let on = self.label().unwrap_or_else(|| "local playback".into());
        match (was, is) {
            (Some((_, host)), None) => Some(format!("left {host}'s Jam: keys control {on}")),
            _ => Some(format!("in a Jam: keys control {on}")),
        }
    }

    /// The Jam ended for this account (left, kicked, deleted).
    pub fn end_jam(&mut self, now: Instant) -> Option<String> {
        let ended = self.jam.as_ref().map(|j| (j.session_id.clone(), now)).or_else(|| self.ended_jam.take());
        let notice = self.set_jam(None, now);
        self.ended_jam = ended;
        notice
    }

    pub fn position(&self, now: u64) -> u64 {
        self.view.as_ref().map(|s| extrapolate(s, now)).unwrap_or(0)
    }

    fn track_of(&self, r: &RemoteTrack) -> TrackInfo {
        let id = track_id(r);
        self.meta.get(id).cloned().unwrap_or_else(|| TrackInfo {
            id: id.to_owned(),
            title: "(loading)".into(),
            artists: String::new(),
            album: String::new(),
            album_id: None,
            image_url: None,
            duration_ms: 0,
            artist_refs: Vec::new(),
        })
    }

    pub fn current_track(&self) -> Option<TrackInfo> {
        let t = self.view.as_ref()?.track.as_ref()?;
        playable(t).then(|| self.track_of(t))
    }

    /// Now playing + upcoming (playable only).
    pub fn queue(&self) -> (Option<QueueEntry>, Vec<QueueEntry>) {
        let Some(s) = &self.view else { return (None, Vec::new()) };
        let entry = |t: &RemoteTrack| QueueEntry { track: self.track_of(t), provider: t.provider.clone(), added_by: t.added_by.clone() };
        let current = s.track.as_ref().filter(|t| playable(t)).map(entry);
        (current, s.next_tracks.iter().filter(|t| playable(t)).map(entry).collect())
    }

    /// TrackInfo ids needing metadata (marked pending).
    pub fn missing_meta(&mut self) -> Vec<String> {
        let Some(s) = &self.view else { return Vec::new() };
        let ids: Vec<String> = s
            .track
            .iter()
            .chain(s.next_tracks.iter().filter(|t| playable(t)).take(META_AHEAD))
            .chain(s.prev_tracks.iter().rev().filter(|t| playable(t)).take(3))
            .filter(|t| playable(t))
            .map(|t| track_id(t).to_owned())
            .filter(|id| !self.meta.contains_key(id) && !self.meta_pending.contains(id))
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        self.meta_pending.extend(ids.iter().cloned());
        ids
    }

    pub fn meta_loaded(&mut self, ids: &[String], tracks: Vec<TrackInfo>) {
        for id in ids {
            self.meta_pending.remove(id);
        }
        if self.meta.len() > META_MAX {
            debug!("remote metadata cache full ({}), dropping it", self.meta.len());
            self.meta.clear();
        }
        for t in tracks {
            self.meta.insert(t.id.clone(), t);
        }
    }

    pub fn meta_failed(&mut self, ids: &[String]) {
        for id in ids {
            self.meta_pending.remove(id);
        }
    }

    pub fn command_done(&mut self, result: Result<(), String>, label: &str) {
        match result {
            Ok(()) => self.error = None,
            Err(e) => {
                // Undo the optimistic change.
                self.view = self.server.clone();
                self.error = Some(format!("{label}: {e}"));
            }
        }
    }

    /// The commands for `a` on the current target, with the optimistic change applied.
    pub fn command(&mut self, a: RemoteAction, now: u64) -> Result<Outgoing, String> {
        if let Some(to) = self.switching() {
            return Err(format!("switching to {to}, one moment"));
        }
        let (device, jam, to) = match self.target() {
            Target::Local => return Err("keys control local playback".into()),
            Target::Device(id) => {
                let to = self.device_name(&id);
                (id, None, to)
            }
            Target::Jam(s) => {
                let to = self.label().unwrap_or_else(|| "Jam".into());
                let listening = self.guest_jam().is_some_and(|j| j.listening_here);
                // Skipping on the listening device itself would pull it out of sync with the Jam.
                let relayed = listening && !matches!(a, RemoteAction::PlayPause | RemoteAction::Pause | RemoteAction::Resume | RemoteAction::VolumeBy { .. });
                let Some(id) = self.control_device() else {
                    warn!("Jam {s}: host device unknown, command refused");
                    return Err(format!("{to}: the host's device is unknown (nothing playing in the Jam?)"));
                };
                (id, relayed.then_some(s), to)
            }
        };
        if let Some(only) = &self.only
            && only != &device
        {
            return Err(format!("only {only} may be controlled: refusing a command to {to}"));
        }
        let pos = self.position(now);
        let mut meta_add = Vec::new();
        let s = self.view.as_mut();
        let (cmds, label): (Vec<RemoteCommand>, String) = match a {
            RemoteAction::PlayPause | RemoteAction::Pause | RemoteAction::Resume => {
                let s = s.ok_or("nothing playing there")?;
                let play = match a {
                    RemoteAction::PlayPause => !s.is_playing,
                    _ => matches!(a, RemoteAction::Resume),
                };
                s.is_playing = play;
                (s.position_ms, s.position_at_ms) = (pos, now);
                (vec![if play { RemoteCommand::Resume } else { RemoteCommand::Pause }], if play { "resume" } else { "pause" }.into())
            }
            RemoteAction::Next => {
                if let Some(s) = s
                    && let Some(i) = s.next_tracks.iter().position(playable)
                {
                    let next = s.next_tracks.remove(i);
                    if let Some(cur) = s.track.replace(next) {
                        s.prev_tracks.push(cur);
                    }
                    (s.position_ms, s.position_at_ms) = (0, now);
                }
                (vec![RemoteCommand::SkipNext], "next".into())
            }
            RemoteAction::Previous => {
                if let Some(s) = s {
                    step_back(s, now);
                }
                // The seek first, else skip_prev may only restart the track.
                (vec![RemoteCommand::SeekTo { position_ms: 0 }, RemoteCommand::SkipPrev], "previous".into())
            }
            RemoteAction::RestartOrPrevious => {
                if let Some(s) = s {
                    if pos > RESTART_MS {
                        (s.position_ms, s.position_at_ms) = (0, now);
                    } else {
                        step_back(s, now);
                    }
                }
                (vec![RemoteCommand::SkipPrev], "restart or previous".into())
            }
            RemoteAction::SkipBack { count } => {
                let s = s.ok_or("nothing playing there")?;
                let n = count as usize;
                if n == 0 || s.prev_tracks.iter().filter(|t| playable(t)).count() < n {
                    return Err("not in the queue anymore".into());
                }
                // No "jump back to" command: one track at a time.
                let mut cmds = vec![RemoteCommand::SeekTo { position_ms: 0 }];
                for _ in 0..n {
                    step_back(s, now);
                    cmds.push(RemoteCommand::SkipPrev);
                }
                (cmds, format!("skip {n} back"))
            }
            RemoteAction::SeekBy { .. } | RemoteAction::SeekTo { .. } => {
                let s = s.ok_or("nothing playing there")?;
                let mut to = match a {
                    RemoteAction::SeekBy { ms } => (pos as i64).saturating_add(ms).max(0) as u64,
                    RemoteAction::SeekTo { position_ms } => position_ms,
                    _ => unreachable!("matched above"),
                };
                if s.duration_ms > 0 {
                    to = to.min(s.duration_ms.saturating_sub(500));
                }
                (s.position_ms, s.position_at_ms) = (to, now);
                (vec![RemoteCommand::SeekTo { position_ms: to }], format!("seek to {} s", to / 1000))
            }
            RemoteAction::ToggleShuffle | RemoteAction::SetShuffle { .. } => {
                let s = s.ok_or("nothing playing there")?;
                s.shuffle = if let RemoteAction::SetShuffle { on } = a { on } else { !s.shuffle };
                (vec![RemoteCommand::SetShuffle { on: s.shuffle }], format!("shuffle {}", if s.shuffle { "on" } else { "off" }))
            }
            RemoteAction::CycleRepeat | RemoteAction::SetRepeat { .. } => {
                let s = s.ok_or("nothing playing there")?;
                let (context, track) = match (&a, s.repeat_context, s.repeat_track) {
                    (RemoteAction::SetRepeat { context, track }, ..) => (*context, *track),
                    (_, _, true) => (false, false),
                    (_, true, false) => (true, true),
                    (_, false, false) => (true, false),
                };
                (s.repeat_context, s.repeat_track) = (context, track);
                let name = if track { "one" } else if context { "all" } else { "off" };
                (vec![RemoteCommand::SetRepeat { context, track }], format!("repeat {name}"))
            }
            RemoteAction::VolumeBy { percent } => {
                let s = s.ok_or("no device state yet")?;
                let d = s.devices.iter_mut().find(|d| d.id == device).ok_or("device not in the cluster")?;
                if d.volume_steps == 0 {
                    return Err(format!("{} has a fixed volume", d.name));
                }
                let v = (d.volume as i64 + percent as i64 * VOLUME_MAX as i64 / 100).clamp(0, VOLUME_MAX as i64) as u32;
                d.volume = v;
                (vec![RemoteCommand::Volume { volume: v }], format!("volume {}%", (v as u64 * 100 + VOLUME_MAX as u64 / 2) / VOLUME_MAX as u64))
            }
            RemoteAction::Queue { track: t } => {
                if let Some(s) = s {
                    // After the hand-queued tracks, before the context continues.
                    let at = s.next_tracks.iter().take_while(|n| n.provider == "queue").count();
                    s.next_tracks.insert(at, remote_track(&t.id, "queue"));
                }
                let cmd = RemoteCommand::AddToQueue { track_id: t.id.clone() };
                let label = format!("queue {}", t.title);
                meta_add.push(t);
                (vec![cmd], label)
            }
            RemoteAction::SkipTo { index: i } => {
                let s = s.ok_or("nothing playing there")?;
                let idx = s.next_tracks.iter().enumerate().filter(|(_, t)| playable(t)).nth(i as usize).map(|(j, _)| j).ok_or("not in the queue anymore")?;
                let t = s.next_tracks[idx].clone();
                let skipped: Vec<RemoteTrack> = s.next_tracks.drain(..=idx).collect();
                if let Some(cur) = s.track.replace(t.clone()) {
                    s.prev_tracks.push(cur);
                }
                s.prev_tracks.extend(skipped.into_iter().take(idx));
                (s.position_ms, s.position_at_ms) = (0, now);
                (vec![RemoteCommand::SkipTo { track: t }], format!("skip to upcoming track {i}"))
            }
            RemoteAction::Remove { index: i } => {
                let s = s.ok_or("nothing playing there")?;
                let idx = s.next_tracks.iter().enumerate().filter(|(_, t)| playable(t)).nth(i as usize).map(|(j, _)| j).ok_or("not in the queue anymore")?;
                s.next_tracks.remove(idx);
                let cmd = RemoteCommand::SetQueue { next: s.next_tracks.clone(), prev: s.prev_tracks.clone(), revision: s.queue_revision.clone() };
                (vec![cmd], format!("remove upcoming track {i}"))
            }
            RemoteAction::Move { from, to: at, origin } => {
                let s = s.ok_or("nothing playing there")?;
                let origins = s.next_tracks.iter().filter(|t| playable(t)).map(|t| Origin::of_provider(&t.provider)).collect();
                let origin = rules::moved_origin(origins, from, at, origin).ok_or("not in the queue anymore")?;
                let nth = |tracks: &[RemoteTrack], n: u32| tracks.iter().enumerate().filter(|(_, t)| playable(t)).nth(n as usize).map(|(j, _)| j);
                let mut t = s.next_tracks.remove(nth(&s.next_tracks, from).ok_or("not in the queue anymore")?);
                // Next to the track it was dropped on, so it stays on that side of a delimiter.
                let idx = if at > from { nth(&s.next_tracks, at - 1).map(|j| j + 1) } else { nth(&s.next_tracks, at) };
                if Origin::of_provider(&t.provider) != origin {
                    t.provider = origin.provider().into();
                    t.added_by.clear();
                    t.metadata.clear();
                }
                s.next_tracks.insert(idx.unwrap_or(s.next_tracks.len()), t);
                let cmd = RemoteCommand::SetQueue { next: s.next_tracks.clone(), prev: s.prev_tracks.clone(), revision: s.queue_revision.clone() };
                (vec![cmd], format!("move upcoming track {from} to {at} ({})", origin.provider()))
            }
            RemoteAction::Play { context_uri, tracks, start, shuffle } => {
                let shuffling = shuffle.unwrap_or_else(|| s.as_ref().is_some_and(|s| s.shuffle));
                let start = play_start(start.map(|i| i as usize), shuffling, tracks.len());
                // Keep the shuffle the bar shows: receivers fall back to their own default
                // (fastui: shuffle per context) when the play carries none.
                let shuffle = shuffle.or_else(|| s.as_ref().map(|s| s.shuffle));
                let first = tracks.get(start).ok_or("nothing to play")?.clone();
                // A context plays in the device's own order (index for skip_to); a plain list
                // goes over as one page.
                let (ids, index): (Vec<String>, usize) = if context_uri.is_some() || tracks.len() <= PLAY_LIST_MAX {
                    (tracks.iter().map(|t| t.id.clone()).collect(), start)
                } else {
                    (tracks.iter().skip(start).take(PLAY_LIST_MAX).map(|t| t.id.clone()).collect(), 0)
                };
                if let Some(s) = s {
                    s.track = Some(remote_track(&first.id, "context"));
                    s.next_tracks = tracks.iter().skip(start + 1).take(META_AHEAD).map(|t| remote_track(&t.id, "context")).collect();
                    s.prev_tracks = tracks.iter().take(start).map(|t| remote_track(&t.id, "context")).collect();
                    if let Some(on) = shuffle {
                        s.shuffle = on;
                    }
                    s.is_playing = true;
                    (s.position_ms, s.position_at_ms) = (0, now);
                    s.duration_ms = first.duration_ms;
                    s.context_uri = context_uri.clone();
                }
                let label = format!("play {}{}", first.title, context_uri.as_deref().map(|c| format!(" in {c}")).unwrap_or_default());
                meta_add.extend(tracks.iter().skip(start).take(META_AHEAD + 1).cloned());
                (vec![RemoteCommand::Play { context_uri, track_ids: ids, start_index: index as u32, position_ms: 0, shuffle }], label)
            }
        };
        for t in meta_add {
            self.meta.insert(t.id.clone(), t);
        }
        Ok(Outgoing { device, jam, cmds, label, to })
    }
}

/// Optimistic: one playable track back.
fn step_back(s: &mut RemoteState, now: u64) {
    if let Some(i) = s.prev_tracks.iter().rposition(playable) {
        let prev = s.prev_tracks.remove(i);
        if let Some(cur) = s.track.replace(prev) {
            s.next_tracks.insert(0, cur);
        }
    }
    (s.position_ms, s.position_at_ms) = (0, now);
}

/// Start index for a remote play: the picked track, else (whole context) a random one when the
/// device shuffles, like local playback (`queue.rs`), so `P` doesn't always open on track 1.
fn play_start(start: Option<usize>, shuffling: bool, n: usize) -> usize {
    let last = n.saturating_sub(1);
    let start = match start {
        Some(i) => i.min(last),
        None if shuffling && n > 1 => rand::random_range(0..n),
        None => 0,
    };
    debug!("remote play: start at track {} of {n} (shuffle {shuffling})", start + 1);
    start
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt(id: &str, provider: &str) -> RemoteTrack {
        remote_track(id, provider)
    }

    fn dev(id: &str, name: &str) -> RemoteDevice {
        RemoteDevice { id: id.into(), name: name.into(), kind: "smartphone".into(), volume: 32_768, volume_steps: 16, can_play: true }
    }

    fn state(version: u64, active: Option<&str>, playing: bool) -> RemoteState {
        RemoteState {
            version,
            ready: true,
            devices: vec![dev("phone", "Pixel 9"), dev("pc", "Desktop")],
            active_device_id: active.map(Into::into),
            track: Some(rt("cur", "context")),
            is_playing: playing,
            position_ms: 10_000,
            position_at_ms: 1_000_000,
            duration_ms: 200_000,
            prev_tracks: vec![rt("p1", "context"), rt("p2", "context")],
            next_tracks: vec![rt("q1", "queue"), RemoteTrack { uri: "spotify:delimiter".into(), ..Default::default() }, rt("n1", "context"), rt("n2", "autoplay")],
            queue_revision: "rev1".into(),
            ..Default::default()
        }
    }

    const IDLE: LocalPlay = LocalPlay { playing: false, has_track: false, listed: true };
    const LOCAL_PLAYING: LocalPlay = LocalPlay { playing: true, has_track: true, listed: true };

    fn jam(host: bool) -> JamInfo {
        JamInfo {
            session_id: "s1".into(),
            host_name: "Sam".into(),
            host_device_id: "pc".into(),
            host_device_name: "Kitchen".into(),
            is_host: host,
            ..Default::default()
        }
    }

    fn track(id: &str) -> TrackInfo {
        TrackInfo { id: id.into(), title: format!("T {id}"), artists: "A".into(), album: "B".into(), album_id: None, image_url: None, duration_ms: 1000, artist_refs: vec![] }
    }

    #[test]
    fn attaches_to_a_playing_device_unless_local_plays() {
        let mut r = Remote::new("this client", None);
        assert!(r.on_state(state(1, Some("phone"), true), LOCAL_PLAYING).is_none());
        assert_eq!(r.target(), Target::Local);
        let msg = r.on_state(state(2, Some("phone"), true), IDLE).unwrap();
        assert!(msg.contains("Pixel 9"), "{msg}");
        assert_eq!(r.target(), Target::Device("phone".into()));
        assert_eq!(r.label().as_deref(), Some("Pixel 9"));
        // A paused remote doesn't take the keys from local's loaded track.
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), false), LocalPlay { playing: false, has_track: true, listed: true });
        assert_eq!(r.target(), Target::Local);
    }

    #[test]
    fn follows_moves_and_detaches_when_nothing_is_active() {
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        r.on_state(state(2, Some("pc"), true), IDLE);
        assert_eq!(r.target(), Target::Device("pc".into()));
        let msg = r.on_state(state(3, None, false), IDLE).unwrap();
        assert!(msg.contains("Desktop"), "{msg}");
        assert_eq!(r.target(), Target::Local);
    }

    #[test]
    fn local_choice_sticks_until_the_active_device_changes() {
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        r.choose_local();
        assert_eq!(r.target(), Target::Local);
        r.on_state(state(2, Some("phone"), true), IDLE);
        assert_eq!(r.target(), Target::Local, "no re-attach to the same device");
        r.on_state(state(3, Some("pc"), true), IDLE);
        assert_eq!(r.target(), Target::Device("pc".into()));
        // Picking the active device moves only the keys.
        r.choose_local();
        assert_eq!(r.transfer(Some("pc"), IDLE, Instant::now()), Ok(Pick::Control));
        assert_eq!(r.target(), Target::Device("pc".into()));
    }

    fn started(p: Result<Pick, String>) -> Transfer {
        match p {
            Ok(Pick::Transfer(t)) => t,
            p => panic!("no transfer: {p:?}"),
        }
    }

    fn active_me(version: u64) -> RemoteState {
        RemoteState { active_is_me: true, ..state(version, None, false) }
    }

    #[test]
    fn transfer_out_moves_the_keys_once_the_device_is_active() {
        let mut r = Remote::new("this client", None);
        r.on_state(active_me(1), LOCAL_PLAYING);
        let t = started(r.transfer(Some("pc"), LOCAL_PLAYING, Instant::now()));
        assert_eq!((t.from, t.to.as_deref()), (None, Some("pc")));
        assert_eq!(r.switching(), Some("Desktop"));
        assert!(r.command(RemoteAction::Next, 0).is_err(), "no commands halfway");
        assert!(r.transfer(Some("phone"), LOCAL_PLAYING, Instant::now()).is_err(), "one at a time");
        assert!(r.transfer_answered(t.id, Ok(()), LOCAL_PLAYING).is_none());
        assert!(r.switching().is_some(), "accepted isn't arrived");
        r.on_state(active_me(2), LOCAL_PLAYING);
        assert_eq!(r.target(), Target::Local);
        // Paused playback moves too.
        let n = r.on_state(state(3, Some("pc"), false), LOCAL_PLAYING).unwrap();
        assert!(n.contains("this client to Desktop"), "{n}");
        assert_eq!(r.target(), Target::Device("pc".into()));
        assert_eq!(r.switching(), None);
    }

    #[test]
    fn transfer_between_devices_ignores_the_gap() {
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        let t = started(r.transfer(Some("pc"), LocalPlay { has_track: true, ..IDLE }, Instant::now()));
        assert_eq!(t.from.as_deref(), Some("phone"), "the controlled device, not the paused local queue");
        assert!(r.on_state(state(2, None, false), IDLE).is_none());
        assert!(r.switching().is_some());
        r.on_state(state(3, Some("pc"), true), IDLE);
        assert_eq!(r.target(), Target::Device("pc".into()));
    }

    #[test]
    fn transfer_in_takes_the_keys_and_keeps_them() {
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        let t = started(r.transfer(None, IDLE, Instant::now()));
        assert_eq!((t.from.as_deref(), t.to), (Some("phone"), None));
        assert!(matches!(r.taken_over(Ok(()), IDLE), Some(Ok(_))));
        assert_eq!(r.target(), Target::Local);
        r.on_state(state(2, Some("phone"), true), LocalPlay { has_track: true, ..IDLE });
        assert_eq!(r.target(), Target::Local, "late cluster state: no re-attach to the old device");
        r.on_state(active_me(3), LOCAL_PLAYING);
        assert_eq!(r.target(), Target::Local);
        assert!(r.taken_over(Ok(()), LOCAL_PLAYING).is_none(), "a load without a transfer");
    }

    #[test]
    fn failed_transfers_report_and_fall_back_to_the_real_target() {
        let now = Instant::now();
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        let t = started(r.transfer(Some("pc"), IDLE, now));
        let e = r.transfer_answered(t.id, Err("403".into()), IDLE).unwrap();
        assert!(e.contains("Desktop") && e.contains("403"), "{e}");
        assert_eq!(r.error, Some(e));
        assert_eq!(r.target(), Target::Device("phone".into()));

        // Timeout, with the source gone meanwhile; a late answer changes nothing.
        let t = started(r.transfer(Some("pc"), IDLE, now));
        assert!(r.error.is_none());
        r.on_state(RemoteState { devices: vec![], ..state(2, None, false) }, IDLE);
        assert!(r.check_switch(now, IDLE).is_none());
        let e = r.check_switch(now + SWITCH_TIMEOUT, IDLE).unwrap();
        assert!(e.contains("gone"), "{e}");
        assert_eq!(r.target(), Target::Local);
        assert!(r.transfer_answered(t.id, Err("late".into()), IDLE).is_none());

        r.on_state(state(3, Some("phone"), true), IDLE);
        assert!(r.error.is_none(), "stale after the target moved");
        started(r.transfer(None, IDLE, now));
        assert!(matches!(r.taken_over(Err("no tracks".into()), IDLE), Some(Err(e)) if e.contains("no tracks")));
        assert_eq!(r.target(), Target::Device("phone".into()));
    }

    #[test]
    fn refused_transfers() {
        let now = Instant::now();
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, None, false), IDLE);
        assert_eq!(r.transfer(Some("pc"), IDLE, now), Ok(Pick::Idle));
        assert_eq!(r.target(), Target::Local, "only on attach");
        assert!(r.transfer(Some("tv"), LOCAL_PLAYING, now).unwrap_err().contains("gone"));
        assert!(r.transfer(Some("pc"), LocalPlay { listed: false, ..LOCAL_PLAYING }, now).unwrap_err().contains("Connect device"));
        assert_eq!(r.transfer(None, IDLE, now), Ok(Pick::Control), "nothing plays elsewhere");
        let mut s = state(2, None, false);
        s.devices[1].can_play = false;
        r.on_state(s, IDLE);
        assert!(r.transfer(Some("pc"), LOCAL_PLAYING, now).unwrap_err().contains("can't play"));

        // Someone else's Jam plays on "pc".
        r.on_state(state(3, Some("pc"), true), IDLE);
        r.set_jam(Some(jam(false)), now);
        assert!(r.transfer(None, IDLE, now).unwrap_err().contains("Jam"));

        // Test override: both ends must be allowed.
        let mut r = Remote::new("this client", Some("pc".into()));
        r.on_state(state(1, Some("phone"), true), IDLE);
        assert!(r.transfer(None, IDLE, now).unwrap_err().contains("may be controlled"));
        assert!(r.transfer(Some("pc"), IDLE, now).unwrap_err().contains("may be controlled"));
        assert_eq!(r.switching(), None);
    }

    #[test]
    fn position_extrapolates_while_playing_and_clamps() {
        let s = state(1, Some("phone"), true);
        assert_eq!(extrapolate(&s, 1_002_500), 12_500);
        assert_eq!(extrapolate(&s, 9_999_999), 200_000);
        assert_eq!(extrapolate(&s, 0), 10_000, "clock behind: no negative time");
        let paused = RemoteState { is_playing: false, ..s };
        assert_eq!(extrapolate(&paused, 1_002_500), 10_000);
    }

    #[test]
    fn previous_goes_back_even_late_in_the_track() {
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        let out = r.command(RemoteAction::Previous, 1_050_000).unwrap();
        assert!(matches!(out.cmds[..], [RemoteCommand::SeekTo { position_ms: 0 }, RemoteCommand::SkipPrev]));
        let s = r.state().unwrap();
        assert_eq!(s.track.as_ref().unwrap().uri, "spotify:track:p2");
        assert_eq!(s.next_tracks[0].uri, "spotify:track:cur");
        assert_eq!(r.position(1_050_000), 0);
    }

    #[test]
    fn commands_route_to_the_device_with_optimistic_state() {
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        let out = r.command(RemoteAction::PlayPause, 1_001_000).unwrap();
        assert_eq!(out.device, "phone");
        assert_eq!(out.to, "Pixel 9");
        assert!(matches!(out.cmds[..], [RemoteCommand::Pause]));
        let s = r.state().unwrap();
        assert!(!s.is_playing);
        assert_eq!(r.position(5_000_000), 11_000, "frozen at the pause position");
        // A failure reverts to the server state.
        r.command_done(Err("403".into()), "pause");
        assert!(r.state().unwrap().is_playing);
        assert!(r.error.as_deref().unwrap().contains("403"));
        r.command_done(Ok(()), "x");
        assert!(r.error.is_none());

        let out = r.command(RemoteAction::Next, 1_001_000).unwrap();
        assert!(matches!(out.cmds[..], [RemoteCommand::SkipNext]));
        assert_eq!(r.current_track().unwrap().id, "q1");
        assert_eq!(r.position(1_001_000), 0);
    }

    #[test]
    fn queue_skip_and_remove_use_playable_indices() {
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        let (cur, next) = r.queue();
        assert_eq!(cur.unwrap().track.id, "cur");
        assert_eq!(next.iter().map(|e| e.track.id.as_str()).collect::<Vec<_>>(), ["q1", "n1", "n2"]);
        assert_eq!(next[0].provider, "queue");
        assert_eq!(next[0].track.title, "(loading)");

        // Remove "n1" (index 1): the delimiter stays in what's sent back.
        let out = r.command(RemoteAction::Remove { index: 1 }, 0).unwrap();
        match &out.cmds[..] {
            [RemoteCommand::SetQueue { next, prev, revision }] => {
                assert_eq!(next.iter().map(|t| t.uri.as_str()).collect::<Vec<_>>(), ["spotify:track:q1", "spotify:delimiter", "spotify:track:n2"]);
                assert_eq!(prev.len(), 2);
                assert_eq!(revision, "rev1");
            }
            c => panic!("{c:?}"),
        }

        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        let out = r.command(RemoteAction::SkipTo { index: 2 }, 0).unwrap();
        match &out.cmds[..] {
            [RemoteCommand::SkipTo { track }] => assert_eq!(track.uri, "spotify:track:n2"),
            c => panic!("{c:?}"),
        }
        assert_eq!(r.current_track().unwrap().id, "n2");
        assert!(r.queue().1.is_empty());
        assert!(r.command(RemoteAction::SkipTo { index: 5 }, 0).is_err());
    }

    #[test]
    fn queue_move_sends_the_new_order_and_section() {
        let sent = |from, to, origin| {
            let mut r = Remote::new("this client", None);
            r.on_state(state(1, Some("phone"), true), IDLE);
            let out = r.command(RemoteAction::Move { from, to, origin }, 0).unwrap();
            match &out.cmds[..] {
                [RemoteCommand::SetQueue { next, prev, revision }] => {
                    assert_eq!((prev.len(), revision.as_str()), (2, "rev1"));
                    assert_eq!(r.queue().1.len(), 3);
                    next.iter().map(|t| format!("{} {}", t.uri.rsplit(':').next().unwrap(), t.provider)).collect::<Vec<_>>()
                }
                c => panic!("{c:?}"),
            }
        };
        assert_eq!(sent(1, 0, Origin::Context), ["n1 queue", "q1 queue", "delimiter ", "n2 autoplay"]);
        assert_eq!(sent(0, 1, Origin::Context), ["delimiter ", "n1 context", "q1 context", "n2 autoplay"]);
        assert_eq!(sent(1, 2, Origin::Autoplay), ["q1 queue", "delimiter ", "n2 autoplay", "n1 autoplay"]);
        assert_eq!(sent(1, 1, Origin::Context), ["q1 queue", "delimiter ", "n1 context", "n2 autoplay"]);

        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        assert!(r.command(RemoteAction::Move { from: 3, to: 0, origin: Origin::Queued }, 0).is_err());
        assert_eq!(r.queue().1.len(), 3);
    }

    #[test]
    fn queue_add_goes_after_hand_queued_tracks_with_metadata() {
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        let out = r.command(RemoteAction::Queue { track: track("new") }, 0).unwrap();
        match &out.cmds[..] {
            [RemoteCommand::AddToQueue { track_id }] => assert_eq!(track_id, "new"),
            c => panic!("{c:?}"),
        }
        let next = r.queue().1;
        assert_eq!(next.iter().map(|e| e.track.id.as_str()).collect::<Vec<_>>(), ["q1", "new", "n1", "n2"]);
        assert_eq!(next[1].track.title, "T new");
    }

    #[test]
    fn shuffle_repeat_volume_and_seek() {
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), false), IDLE);
        assert_eq!(r.transfer(Some("phone"), IDLE, Instant::now()), Ok(Pick::Control));
        assert!(matches!(r.command(RemoteAction::ToggleShuffle, 0).unwrap().cmds[..], [RemoteCommand::SetShuffle { on: true }]));
        let reps: Vec<(bool, bool)> = (0..3)
            .map(|_| match r.command(RemoteAction::CycleRepeat, 0).unwrap().cmds[..] {
                [RemoteCommand::SetRepeat { context, track }] => (context, track),
                _ => panic!(),
            })
            .collect();
        assert_eq!(reps, [(true, false), (true, true), (false, false)]);
        let out = r.command(RemoteAction::VolumeBy { percent: 5 }, 0).unwrap();
        assert!(matches!(out.cmds[..], [RemoteCommand::Volume { volume: 36_044 }]), "{:?}", out.cmds);
        let out = r.command(RemoteAction::SeekBy { ms: -20_000 }, 0).unwrap();
        assert!(matches!(out.cmds[..], [RemoteCommand::SeekTo { position_ms: 0 }]));
        let out = r.command(RemoteAction::SeekBy { ms: 500_000 }, 0).unwrap();
        assert!(matches!(out.cmds[..], [RemoteCommand::SeekTo { position_ms: 199_500 }]));
    }

    #[test]
    fn play_sends_context_or_a_window_of_tracks() {
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        let tracks: Vec<TrackInfo> = (0..5).map(|i| track(&format!("t{i}"))).collect();
        let out = r.command(RemoteAction::Play { context_uri: Some("spotify:album:x".into()), tracks: tracks.clone(), start: Some(3), shuffle: None }, 0).unwrap();
        match &out.cmds[..] {
            [RemoteCommand::Play { context_uri, track_ids, start_index, shuffle, .. }] => {
                assert_eq!(context_uri.as_deref(), Some("spotify:album:x"));
                assert_eq!(*shuffle, Some(false), "the play keeps the device's shuffle");
                assert_eq!(track_ids.len(), 5);
                assert_eq!(*start_index, 3);
            }
            c => panic!("{c:?}"),
        }
        assert_eq!(r.current_track().unwrap().title, "T t3");
        let out = r.command(RemoteAction::Play { context_uri: None, tracks, start: Some(3), shuffle: None }, 0).unwrap();
        match &out.cmds[..] {
            [RemoteCommand::Play { context_uri: None, track_ids, start_index: 3, .. }] => assert_eq!(track_ids.len(), 5),
            c => panic!("{c:?}"),
        }
        let many: Vec<TrackInfo> = (0..300).map(|i| track(&format!("t{i}"))).collect();
        let out = r.command(RemoteAction::Play { context_uri: None, tracks: many, start: Some(250), shuffle: Some(true) }, 0).unwrap();
        match &out.cmds[..] {
            [RemoteCommand::Play { track_ids, start_index: 0, shuffle: Some(true), .. }] => {
                assert_eq!((track_ids.len(), track_ids[0].as_str()), (50, "t250"));
            }
            c => panic!("{c:?}"),
        }
        assert!(r.state().unwrap().shuffle);
    }

    #[test]
    fn absolute_actions_set_what_they_say() {
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        let one = |r: &mut Remote, a| r.command(a, 1_000_000).unwrap().cmds.remove(0);
        for _ in 0..2 {
            assert!(matches!(one(&mut r, RemoteAction::Pause), RemoteCommand::Pause));
            assert!(matches!(one(&mut r, RemoteAction::SetShuffle { on: true }), RemoteCommand::SetShuffle { on: true }));
            assert!(matches!(one(&mut r, RemoteAction::SetRepeat { context: true, track: true }), RemoteCommand::SetRepeat { context: true, track: true }));
        }
        let s = r.state().unwrap();
        assert!(!s.is_playing && s.shuffle && s.repeat_track);
        assert!(matches!(one(&mut r, RemoteAction::Resume), RemoteCommand::Resume));
        assert!(matches!(one(&mut r, RemoteAction::SeekTo { position_ms: 42_000 }), RemoteCommand::SeekTo { position_ms: 42_000 }));
        assert_eq!(r.position(1_001_000), 43_000);
    }

    #[test]
    fn restart_or_previous_follows_the_position() {
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        let out = r.command(RemoteAction::RestartOrPrevious, 1_000_000).unwrap();
        assert!(matches!(out.cmds[..], [RemoteCommand::SkipPrev]));
        assert_eq!((r.current_track().unwrap().id.as_str(), r.position(1_000_000)), ("cur", 0));
        r.command(RemoteAction::RestartOrPrevious, 1_001_000).unwrap();
        assert_eq!(r.current_track().unwrap().id, "p2");
    }

    #[test]
    fn skips_back_one_track_at_a_time_in_one_batch() {
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        assert!(r.command(RemoteAction::SkipBack { count: 3 }, 0).is_err());
        let out = r.command(RemoteAction::SkipBack { count: 2 }, 0).unwrap();
        assert!(matches!(out.cmds[..], [RemoteCommand::SeekTo { position_ms: 0 }, RemoteCommand::SkipPrev, RemoteCommand::SkipPrev]));
        assert_eq!(r.current_track().unwrap().id, "p1");
        assert_eq!(r.queue().1[0].track.id, "p2");
    }

    #[test]
    fn playing_here_takes_the_controls() {
        let mut r = Remote::new("this phone", None);
        assert_eq!(r.playing_here(), None);
        r.on_state(state(1, Some("pc"), true), IDLE);
        assert!(r.playing_here().unwrap().contains("Desktop"));
        assert_eq!(r.target(), Target::Local);
        r.on_state(state(2, Some("pc"), true), LocalPlay { has_track: true, ..IDLE });
        assert_eq!(r.target(), Target::Local, "a late cluster state doesn't re-attach");
        // During a transfer to here it's the arrival, during one away it means nothing.
        r.on_state(state(3, Some("phone"), true), IDLE);
        started(r.transfer(None, IDLE, Instant::now()));
        assert!(r.playing_here().unwrap().contains("Pixel 9 to this phone"));
        assert_eq!((r.target(), r.switching()), (Target::Local, None));
        started(r.transfer(Some("pc"), LOCAL_PLAYING, Instant::now()));
        assert_eq!(r.playing_here(), None);
        assert_eq!(r.switching(), Some("Desktop"));
    }

    #[test]
    fn local_changes_attach_without_a_new_state() {
        let mut r = Remote::new("this phone", None);
        r.on_state(state(1, Some("pc"), true), LOCAL_PLAYING);
        assert_eq!(r.target(), Target::Local);
        assert!(r.local_changed(LocalPlay { playing: false, ..LOCAL_PLAYING }).is_some());
        assert_eq!(r.target(), Target::Device("pc".into()));
        started(r.transfer(Some("phone"), IDLE, Instant::now()));
        assert_eq!(r.local_changed(IDLE), None, "not during a transfer");
    }

    #[test]
    fn pending_switch_shows_until_replaced() {
        let mut r = Remote::new("this phone", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        r.begin_pending("cast:1", "TV");
        assert_eq!(r.shown_switch(), Some((Some("cast:1".into()), "TV".into())));
        assert!(r.command(RemoteAction::Next, 0).is_ok(), "nothing moves yet");
        r.end_pending("cast:2");
        assert!(r.shown_switch().is_some(), "someone else's");
        started(r.transfer(Some("pc"), IDLE, Instant::now()));
        assert_eq!(r.shown_switch(), Some((Some("pc".into()), "Desktop".into())));
        r.end_pending("cast:1");
        assert!(r.shown_switch().is_some());
        r.on_state(state(2, Some("pc"), true), IDLE);
        assert_eq!(r.shown_switch(), None);
    }

    #[test]
    fn attaches_to_an_idle_device_until_the_next_state() {
        let mut r = Remote::new("this phone", None);
        r.on_state(state(1, None, false), IDLE);
        r.attach("pc");
        let out = r.command(RemoteAction::Play { context_uri: None, tracks: vec![track("a")], start: None, shuffle: None }, 0).unwrap();
        assert_eq!(out.device, "pc");
        r.on_state(state(2, Some("pc"), true), IDLE);
        assert_eq!(r.target(), Target::Device("pc".into()));
    }

    #[test]
    fn play_start_is_random_only_for_a_whole_shuffled_context() {
        assert_eq!(play_start(Some(3), true, 5), 3);
        assert_eq!(play_start(Some(9), false, 5), 4);
        assert_eq!(play_start(None, false, 5), 0);
        assert_eq!(play_start(None, true, 1), 0);
        assert_eq!(play_start(None, true, 0), 0);
        let starts: HashSet<usize> = (0..200).map(|_| play_start(None, true, 5)).collect();
        assert!(starts.len() > 1 && starts.iter().all(|&i| i < 5), "{starts:?}");
    }

    #[test]
    fn jam_routes_commands_to_the_host_device() {
        let now = Instant::now();
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), LOCAL_PLAYING);
        assert_eq!(r.set_jam(Some(jam(true)), now), None);
        assert_eq!(r.target(), Target::Local, "hosting: the keys follow the device instead");
        r.set_jam(None, now);
        let msg = r.set_jam(Some(jam(false)), now).unwrap();
        assert!(msg.contains("keys control Jam · Sam on Kitchen"), "{msg}");
        assert_eq!(r.set_jam(Some(jam(false)), now), None, "a re-read is no news");
        assert_eq!(r.target(), Target::Jam("s1".into()));
        assert_eq!(r.label().as_deref(), Some("Jam · Sam on Kitchen"));
        // Plain Connect commands to the host's device, not jam_command.
        assert_eq!(r.control_device().as_deref(), Some("pc"));
        let out = r.command(RemoteAction::Queue { track: track("x") }, 0).unwrap();
        assert_eq!((out.device.as_str(), &out.jam), ("pc", &None));
        assert_eq!(out.to, "Jam · Sam on Kitchen");
        let out = r.command(RemoteAction::VolumeBy { percent: 5 }, 0).unwrap();
        assert_eq!(out.device, "pc");
        assert!(matches!(out.cmds[..], [RemoteCommand::Volume { volume: 36_044 }]), "{:?}", out.cmds);
        // No host device known: refused, no optimistic change.
        r.set_jam(Some(JamInfo { host_device_id: String::new(), ..jam(false) }), now);
        assert_eq!(r.control_device(), None);
        assert!(r.command(RemoteAction::Next, 0).unwrap_err().contains("host's device is unknown"));
        assert_eq!(r.current_track().unwrap().id, "cur", "refused: no optimistic next");
        // The Jam ends: back to the device/local.
        let msg = r.set_jam(None, now).unwrap();
        assert!(msg.contains("Sam"), "{msg}");
        assert_eq!(r.target(), Target::Local);
    }

    #[test]
    fn listening_along_relays_through_the_jam() {
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        r.set_jam(Some(JamInfo { listening_here: true, ..jam(false) }), Instant::now());
        for a in [RemoteAction::Next, RemoteAction::SeekBy { ms: 5000 }, RemoteAction::Queue { track: track("x") }, RemoteAction::Remove { index: 0 }] {
            assert_eq!(r.command(a, 0).unwrap().jam.as_deref(), Some("s1"));
        }
        // Not Jam commands: the phone's own.
        for a in [RemoteAction::VolumeBy { percent: 5 }, RemoteAction::PlayPause] {
            let out = r.command(a, 0).unwrap();
            assert_eq!((out.device.as_str(), out.jam), ("phone", None));
        }
    }

    #[test]
    fn jam_keeps_the_keys_until_left() {
        let now = Instant::now();
        let mut r = Remote::new("this client", None);
        r.set_jam(Some(jam(false)), now);
        assert_eq!(r.on_state(state(1, Some("phone"), true), IDLE), None);
        assert_eq!(r.target(), Target::Jam("s1".into()));
        for to in [None, Some("phone"), Some("pc")] {
            assert!(r.transfer(to, LOCAL_PLAYING, now).unwrap_err().contains("leave it first"));
        }
        assert!(r.end_jam(now).unwrap().contains("keys control Pixel 9"));
        assert_eq!(r.end_jam(now), None);
        assert_eq!(r.set_jam(Some(jam(false)), now + Duration::from_secs(5)), None, "stale read");
        assert_eq!(r.target(), Target::Device("phone".into()));
        // Joined again: a read without it in between, or long enough after.
        let mut again = Remote::new("this client", None);
        again.set_jam(Some(jam(false)), now);
        again.end_jam(now);
        again.set_jam(None, now);
        assert!(again.set_jam(Some(jam(false)), now).is_some());
        assert!(r.set_jam(Some(jam(false)), now + ENDED_JAM_TTL).is_some());
    }

    #[test]
    fn only_override_refuses_other_targets() {
        let mut r = Remote::new("this client", Some("pc".into()));
        r.on_state(state(1, Some("phone"), true), IDLE);
        assert!(r.command(RemoteAction::Next, 0).unwrap_err().contains("may be controlled"));
        assert_eq!(r.current_track().unwrap().id, "cur", "refused: no optimistic change");
        r.on_state(state(2, Some("pc"), true), IDLE);
        assert!(r.command(RemoteAction::Next, 0).is_ok());
        // A Jam: the guard applies to the host's device.
        r.set_jam(Some(jam(false)), Instant::now());
        assert_eq!(r.command(RemoteAction::Next, 0).unwrap().device, "pc");
        r.set_jam(Some(JamInfo { host_device_id: "phone".into(), ..jam(false) }), Instant::now());
        assert!(r.command(RemoteAction::Next, 0).unwrap_err().contains("may be controlled"));
    }

    #[test]
    fn metadata_fetch_once_per_id() {
        let mut r = Remote::new("this client", None);
        r.on_state(state(1, Some("phone"), true), IDLE);
        let mut ids = r.missing_meta();
        ids.sort();
        assert_eq!(ids, ["cur", "n1", "n2", "p1", "p2", "q1"]);
        assert!(r.missing_meta().is_empty(), "pending ones aren't asked again");
        r.meta_loaded(&ids, vec![track("cur")]);
        assert_eq!(r.current_track().unwrap().title, "T cur");
        assert_eq!(r.missing_meta().len(), 5, "not returned: asked again");
    }
}

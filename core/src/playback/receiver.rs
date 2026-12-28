//! Spotify Connect receiver: this device as a player other clients list, play on and control.
//!
//! The client loops over [`ConnectReceiver::next_request`], runs each request on its player,
//! publishes the new state, then calls [`ConnectReceiver::complete`] (the reply/activation PUTs
//! the state right away, so it must be in first, else the sender sees the old track). It also
//! publishes after every local change; playback starting here makes this the account's active
//! device, nothing left to play gives that up.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use crate::connect::{ConnectRequest, IncomingRequest, LocalPlayer, RemoteTrack};
use crate::{CoreError, FastifyCore};

/// Position change that counts as a seek (published) rather than playback moving on.
pub const POSITION_DRIFT_MS: u64 = 1_500;
const VOLUME_MAX: u64 = 65535;

/// `volume` steps out of `max` as Spotify's 0..=65535.
fn volume_out(volume: u32, max: u32) -> u32 {
    let max = u64::from(max.max(1));
    (u64::from(volume).min(max) * VOLUME_MAX / max) as u32
}

/// Spotify's 0..=65535 as the nearest of `max` steps.
fn volume_in(volume: u32, max: u32) -> u32 {
    ((u64::from(volume).min(VOLUME_MAX) * u64::from(max) + VOLUME_MAX / 2) / VOLUME_MAX) as u32
}

fn same_track(a: &RemoteTrack, b: &RemoteTrack) -> bool {
    a.uri == b.uri && a.uid == b.uid && a.provider == b.provider && a.added_by == b.added_by && a.metadata == b.metadata
}

fn same_tracks(a: &[RemoteTrack], b: &[RemoteTrack]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same_track(x, y))
}

/// Worth a PUT: anything but the position changed, or the position jumped (seek).
pub fn needs_publish(last: &LocalPlayer, new: &LocalPlayer) -> bool {
    let track = match (&last.track, &new.track) {
        (Some(a), Some(b)) => same_track(a, b),
        (None, None) => true,
        _ => false,
    };
    if !track
        || last.name != new.name
        || last.is_playing != new.is_playing
        || last.is_buffering != new.is_buffering
        || last.duration_ms != new.duration_ms
        || last.shuffle != new.shuffle
        || last.repeat_context != new.repeat_context
        || last.repeat_track != new.repeat_track
        || last.context_uri != new.context_uri
        || last.volume != new.volume
        || !same_tracks(&last.prev_tracks, &new.prev_tracks)
        || !same_tracks(&last.next_tracks, &new.next_tracks)
    {
        return true;
    }
    let moving = last.is_playing && !last.is_buffering;
    let expected = last.position_ms + if moving { new.position_at_ms.saturating_sub(last.position_at_ms) } else { 0 };
    expected.abs_diff(new.position_ms) > POSITION_DRIFT_MS
}

fn describe(cmd: &ConnectRequest) -> String {
    match cmd {
        ConnectRequest::Load { tracks, start_index, position_ms, paused, context_uri, queued, .. } => format!(
            "load {} ({} tracks, {} queued) at {start_index} @{position_ms} ms{}",
            context_uri.as_deref().unwrap_or("-"),
            tracks.len(),
            queued.len(),
            if *paused { ", paused" } else { "" }
        ),
        ConnectRequest::SkipNext { track: Some(t) } => format!("skip to {} ({})", t.uri, t.uid),
        ConnectRequest::AddToQueue { track, .. } => format!("add to queue {}", track.id),
        ConnectRequest::SetQueue { next, added } => format!("set queue ({} next, {} added)", next.len(), added.len()),
        ConnectRequest::Metadata { tracks, missing } => format!("metadata ({} tracks, {} missing)", tracks.len(), missing.len()),
        other => format!("{other:?}"),
    }
}

/// Events need no reply.
fn is_event(cmd: &ConnectRequest) -> bool {
    matches!(cmd, ConnectRequest::Volume { .. } | ConnectRequest::Deactivated | ConnectRequest::Metadata { .. })
}

struct InFlight {
    what: String,
    from: String,
    event: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Actions {
    publish: bool,
    activate: bool,
    deactivate: bool,
}

struct State {
    last: Option<LocalPlayer>,
    was_playing: bool,
    was_idle: bool,
    /// Last volume another device set: (our step, theirs). Echoed back while ours is unchanged,
    /// else their slider snaps to our step.
    echo: Option<(u32, u32)>,
    in_flight: HashMap<u64, InFlight>,
}

impl State {
    fn new() -> Self {
        Self { last: None, was_playing: false, was_idle: true, echo: None, in_flight: HashMap::new() }
    }

    fn update(&mut self, player: &LocalPlayer, playing: bool, idle: bool, force: bool) -> Actions {
        let actions = Actions {
            publish: force || self.last.as_ref().is_none_or(|l| needs_publish(l, player)),
            activate: playing && !self.was_playing,
            deactivate: idle && !self.was_idle,
        };
        if actions.publish {
            self.last = Some(player.clone());
        }
        self.was_playing = playing;
        self.was_idle = idle;
        actions
    }
}

#[derive(uniffi::Object)]
pub struct ConnectReceiver {
    core: Arc<FastifyCore>,
    state: Mutex<State>,
}

impl ConnectReceiver {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[uniffi::export]
impl ConnectReceiver {
    #[uniffi::constructor]
    pub fn new(core: Arc<FastifyCore>) -> Arc<Self> {
        Arc::new(Self { core, state: Mutex::new(State::new()) })
    }

    /// The next request, however long that takes; keeps the Connect registration alive. Failed
    /// polls are logged and retried after 2 s, doubling up to 32 s. An error means the core is gone.
    pub async fn next_request(self: Arc<Self>) -> Result<IncomingRequest, CoreError> {
        let core = self.core.clone();
        let req = self
            .core
            .spawn_abortable(async move {
                let mut failures = 0u32;
                loop {
                    match core.clone().connect_next_request().await {
                        Ok(Some(req)) => return Ok(req),
                        Ok(None) => failures = 0,
                        Err(e) => {
                            let wait = Duration::from_secs(2 << failures.min(4));
                            log::warn!("connect: polling requests failed (retry in {} s): {e}", wait.as_secs());
                            tokio::time::sleep(wait).await;
                            failures += 1;
                        }
                    }
                }
            })
            .await?;
        let entry = InFlight { what: describe(&req.command), from: req.from_device_id.clone(), event: is_event(&req.command) };
        self.state().in_flight.insert(req.id, entry);
        Ok(req)
    }

    /// Answer a request, after publishing what it changed. `note`: what the player did or why it
    /// failed, for the log.
    pub fn complete(&self, request_id: u64, ok: bool, note: String) {
        let note = format!("{}: {note}", if ok { "handled" } else { "failed" });
        let Some(r) = self.state().in_flight.remove(&request_id) else {
            log::warn!("connect request #{request_id} completed twice or never handed out ({note})");
            return;
        };
        let from = if r.from.is_empty() { "server" } else { &r.from };
        if r.event {
            log::info!("connect event #{request_id} {} from {from} -> {note}", r.what);
        } else {
            // connect.rs logs the request line with this note.
            self.core.connect_reply(request_id, ok, note);
        }
    }

    /// The player's state now. `playing`: playback runs here (takes over from the active device
    /// when it starts); `idle`: nothing left to play (gives up the active device). Set in the
    /// core when it changed, `force`: always.
    pub fn publish(&self, player: LocalPlayer, playing: bool, idle: bool, force: bool) {
        let actions = self.state().update(&player, playing, idle, force);
        if actions.publish {
            log::debug!(
                "connect: publish {} {} @{} ms{}, {} next",
                player.track.as_ref().map_or("-", |t| t.uri.as_str()),
                if player.is_playing { "playing" } else { "paused" },
                player.position_ms,
                if player.is_buffering { " (buffering)" } else { "" },
                player.next_tracks.len()
            );
            self.core.connect_set_player(Some(player));
        }
        if actions.activate {
            log::debug!("connect: playing here, becoming the active device");
            self.core.connect_activate();
        }
        if actions.deactivate {
            log::debug!("connect: nothing to play, giving up the active device");
            self.core.connect_deactivate();
        }
    }

    /// Back to a hidden observer: the device can't be reached any more. Gives up playback.
    pub fn detach(&self) {
        *self.state() = State::new();
        self.core.connect_set_player(None);
    }

    /// A remote set `volume` (0..=65535): the step (of `max`) to set here.
    pub fn volume_in(&self, volume: u32, max: u32) -> u32 {
        let step = volume_in(volume, max);
        self.state().echo = Some((step, volume));
        step
    }

    /// Our volume `step` (of `max`) to publish; exactly what the remote set while still on it.
    pub fn volume_out(&self, step: u32, max: u32) -> u32 {
        match self.state().echo {
            Some((ours, theirs)) if ours == step => theirs,
            _ => volume_out(step, max),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player(uri: &str, position_ms: u64, at: u64) -> LocalPlayer {
        LocalPlayer {
            name: "x".into(),
            track: Some(RemoteTrack { uri: uri.into(), uid: "1".into(), ..Default::default() }),
            is_playing: true,
            position_ms,
            position_at_ms: at,
            ..Default::default()
        }
    }

    const NOTHING: Actions = Actions { publish: false, activate: false, deactivate: false };

    #[test]
    fn publishes_on_changes_and_seeks_not_on_ticks() {
        let mut s = State::new();
        assert!(s.update(&player("a", 10_000, 0), true, false, false).publish);
        assert_eq!(s.update(&player("a", 10_500, 500), true, false, false), NOTHING);
        assert!(s.update(&player("a", 10_600, 600), true, false, true).publish, "forced");
        assert!(s.update(&player("a", 60_000, 700), true, false, false).publish, "seek");
        assert!(s.update(&player("b", 60_000, 700), true, false, false).publish, "track");
        let mut quieter = player("b", 60_000, 700);
        quieter.volume = 100;
        assert!(s.update(&quieter, true, false, false).publish, "volume");
    }

    #[test]
    fn ticks_are_measured_from_the_last_published_state() {
        let mut s = State::new();
        s.update(&player("a", 0, 0), true, false, false);
        for i in 1..20 {
            // Playing at half speed: each step is small, the drift adds up.
            let published = s.update(&player("a", i * 250, i * 500), true, false, false).publish;
            assert_eq!(published, i == 7 || i == 14, "step {i}");
        }
    }

    #[test]
    fn activates_when_playback_starts_and_gives_up_when_idle() {
        let mut s = State::new();
        let p = player("a", 0, 0);
        let restored = s.update(&p, false, false, false);
        assert!(!restored.activate && !restored.deactivate, "a restored, paused queue takes nothing over");
        assert!(s.update(&p, true, false, false).activate);
        assert!(!s.update(&p, true, false, false).activate, "only on the edge");
        s.update(&p, false, false, false);
        assert!(s.update(&p, true, false, false).activate, "resumed");
        assert!(s.update(&LocalPlayer::default(), false, true, false).deactivate);
        assert!(!s.update(&LocalPlayer::default(), false, true, false).deactivate);
    }

    #[test]
    fn volume_mapping_round_trips() {
        for max in [1, 15, 25, 100] {
            assert_eq!((volume_out(0, max), volume_out(max, max)), (0, 65535));
            for v in 0..=max {
                assert_eq!(volume_in(volume_out(v, max), max), v);
            }
        }
        assert_eq!(volume_in(32768, 100), 50);
        assert_eq!(volume_in(70000, 100), 100);
        assert_eq!(volume_out(3, 0), 65535);
    }

    #[test]
    fn events_need_no_reply() {
        assert!(is_event(&ConnectRequest::Deactivated));
        assert!(is_event(&ConnectRequest::Volume { volume: 1 }));
        assert!(!is_event(&ConnectRequest::Pause));
    }
}

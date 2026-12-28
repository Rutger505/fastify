//! Sending for [`super::remote`]: following the cluster, commands and transfers.
//!
//! [`RemoteControl`] is the complete thing for a client that renders what it says (Android): the
//! model plus one serial queue, so two quick taps arrive in order. The TUI has the model in its own
//! event loop and uses the functions.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use log::{debug, info, warn};
use tokio::sync::Notify;

use super::remote::{LocalPlay, Outgoing, Pick, Remote, RemoteAction, SWITCH_TIMEOUT, Target, Transfer};
use crate::{CoreError, FastifyCore, RemoteState};

/// Longest wait between two failed polls of the cluster is 2 s << this.
const MAX_BACKOFF_SHIFT: u32 = 4;

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// The first cluster state past `version`, however long that takes. Failed polls are logged and
/// retried with backoff.
pub async fn next_state(core: &Arc<FastifyCore>, version: u64) -> RemoteState {
    let mut failures = 0u32;
    loop {
        match core.clone().connect_watch(version).await {
            Ok(s) if s.version == version => failures = 0,
            Ok(s) => {
                if let Some(e) = &s.error {
                    warn!("connect observer: {e}");
                }
                return s;
            }
            Err(e) => {
                let wait = Duration::from_secs(2 << failures.min(MAX_BACKOFF_SHIFT));
                warn!("connect watch failed, retrying in {} s: {e}", wait.as_secs());
                failures += 1;
                tokio::time::sleep(wait).await;
            }
        }
    }
}

/// Send `out`'s commands in order; the first failure stops the rest.
pub async fn send_commands(core: &Arc<FastifyCore>, out: &Outgoing) -> Result<(), String> {
    let started = Instant::now();
    for cmd in &out.cmds {
        let sent = match &out.jam {
            Some(session) => core.clone().jam_command(session.clone(), cmd.clone()).await,
            None => core.clone().connect_command(out.device.clone(), cmd.clone()).await,
        };
        if let Err(e) = sent {
            warn!("remote {} on {} failed: {e}", out.label, out.to);
            return Err(e.to_string());
        }
    }
    debug!("remote {} on {} done in {} ms", out.label, out.to, started.elapsed().as_millis());
    Ok(())
}

/// Ask the server for `t`. Bounded: a hanging request would hold up every later command.
pub async fn send_transfer(core: &Arc<FastifyCore>, t: &Transfer) -> Result<(), String> {
    let started = Instant::now();
    let me = core.connect_device_id();
    let (from, to) = (t.from.clone().unwrap_or_else(|| me.clone()), t.to.clone().unwrap_or(me));
    let result = match tokio::time::timeout(SWITCH_TIMEOUT, core.clone().connect_transfer(from, to)).await {
        Ok(r) => r.map_err(|e| e.to_string()),
        Err(_) => Err(format!("no answer within {} s", SWITCH_TIMEOUT.as_secs())),
    };
    match &result {
        Ok(()) => info!("transfer #{} to {} accepted in {} ms", t.id, t.to_name, started.elapsed().as_millis()),
        Err(e) => warn!("transfer #{} {} -> {} refused: {e}", t.id, t.from_name, t.to_name),
    }
    result.map_err(|e| refusal(&e))
}

/// The server's refusal for the UI (the log has it in full): 410 COMMAND_FAILED is what it says
/// when the device didn't answer.
fn refusal(e: &str) -> String {
    if e.contains("COMMAND_FAILED") { "the device didn't answer (410)".into() } else { e.to_owned() }
}

#[derive(Debug)]
enum Job {
    Command(Outgoing),
    Transfer(Transfer),
}

/// A device switch in progress. `to`: device id, or the key of a pending one; None = here.
#[derive(uniffi::Record, Clone, Debug, PartialEq, Eq)]
pub struct RemoteSwitch {
    pub to: Option<String>,
    pub name: String,
}

/// What the UI shows and controls now.
#[derive(uniffi::Record, Clone, Debug, Default)]
pub struct RemoteView {
    /// Connect device the controls act on, None = local playback.
    pub target: Option<String>,
    /// The cluster, with the commands sent from here already applied.
    pub state: Option<RemoteState>,
    pub switching: Option<RemoteSwitch>,
    /// Last failed or refused command or transfer, until one succeeds.
    pub error: Option<String>,
}

struct Inner {
    remote: Remote,
    local: LocalPlay,
    version: u64,
    jobs: VecDeque<Job>,
}

impl Inner {
    fn view(&self) -> RemoteView {
        RemoteView {
            target: match self.remote.target() {
                Target::Device(id) => Some(id),
                Target::Local | Target::Jam(_) => None,
            },
            state: self.remote.state().cloned(),
            switching: self.remote.shown_switch().map(|(to, name)| RemoteSwitch { to, name }),
            error: self.remote.error.clone(),
        }
    }

    fn command(&mut self, action: RemoteAction, source: &str) -> bool {
        match self.remote.command(action, now_ms()) {
            Ok(out) => {
                info!("remote {} on {} ({source})", out.label, out.to);
                self.jobs.push_back(Job::Command(out));
                true
            }
            Err(e) => {
                info!("remote command ({source}) refused: {e}");
                self.remote.error = Some(e);
                false
            }
        }
    }

    fn transfer(&mut self, to: Option<&str>) -> bool {
        match self.remote.transfer(to, self.local, Instant::now()) {
            Ok(Pick::Transfer(t)) => {
                info!("transfer #{} {} -> {} (picked)", t.id, t.from_name, t.to_name);
                self.jobs.push_back(Job::Transfer(t));
                return true;
            }
            Ok(Pick::Control) => {
                info!("picked {}: playback is there already, only the controls move", to.map_or("here".into(), |id| self.remote.device_name(id)));
            }
            Ok(Pick::Idle) => {
                if let Some(id) = to {
                    info!("picked {}: nothing plays anywhere, only the controls move", self.remote.device_name(id));
                    self.remote.attach(id);
                }
            }
            Err(e) => {
                info!("transfer refused: {e}");
                self.remote.error = Some(e);
            }
        }
        false
    }
}

fn log_notice(notice: Option<String>) {
    if let Some(n) = notice {
        info!("remote: {n}");
    }
}

/// Remote control for a client that renders [`Self::view`] after every call.
///
/// Two loops: [`Self::watch`] while the cluster should be followed, [`Self::run`] always.
#[derive(uniffi::Object)]
pub struct RemoteControl {
    core: Arc<FastifyCore>,
    inner: Mutex<Inner>,
    wake: Arc<Notify>,
}

impl RemoteControl {
    /// Refuses commands and transfers involving any device but `only` (probe).
    pub fn limited_to(core: Arc<FastifyCore>, here: &str, only: String) -> Arc<Self> {
        Self::build(core, Remote::new(here, Some(only)))
    }

    fn build(core: Arc<FastifyCore>, remote: Remote) -> Arc<Self> {
        let inner = Inner { remote, local: LocalPlay::default(), version: 0, jobs: VecDeque::new() };
        Arc::new(Self { core, inner: Mutex::new(inner), wake: Arc::default() })
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }
}

#[uniffi::export]
impl RemoteControl {
    /// `here`: this client in messages ("this phone").
    #[uniffi::constructor]
    pub fn new(core: Arc<FastifyCore>, here: String) -> Arc<Self> {
        Self::build(core, Remote::new(&here, None))
    }

    pub fn view(&self) -> RemoteView {
        self.inner().view()
    }

    /// Live position of what the target plays.
    pub fn position(&self) -> u64 {
        self.inner().remote.position(now_ms())
    }

    /// Wait for the next cluster state and apply it. An error means the core is gone.
    pub async fn watch(self: Arc<Self>) -> Result<(), CoreError> {
        let version = self.inner().version;
        let core = self.core.clone();
        let s = self.core.spawn_abortable(async move { Ok(next_state(&core, version).await) }).await?;
        let mut i = self.inner();
        i.version = s.version;
        let local = i.local;
        log_notice(i.remote.on_state(s, local));
        Ok(())
    }

    /// Send the next queued command or transfer, or give up on a switch that took too long; waits
    /// until there is one. One loop only: it keeps the commands in order.
    pub async fn run(self: Arc<Self>) -> Result<(), CoreError> {
        let (job, deadline) = {
            let mut i = self.inner();
            (i.jobs.pop_front(), i.remote.switch_deadline())
        };
        let Some(job) = job else {
            let wake = self.wake.clone();
            let woken = async move {
                match deadline {
                    Some(at) => Ok(tokio::time::timeout_at(at.into(), wake.notified()).await.is_ok()),
                    None => {
                        wake.notified().await;
                        Ok(true)
                    }
                }
            };
            if !self.core.spawn_abortable(woken).await? {
                let mut i = self.inner();
                let local = i.local;
                if let Some(e) = i.remote.check_switch(Instant::now(), local) {
                    warn!("{e}");
                }
            }
            return Ok(());
        };
        let core = self.core.clone();
        match job {
            Job::Command(out) => {
                let label = out.label.clone();
                let result = self.core.spawn_abortable(async move { Ok(send_commands(&core, &out).await) }).await?;
                self.inner().remote.command_done(result, &label);
            }
            Job::Transfer(t) => {
                let id = t.id;
                let result = self.core.spawn_abortable(async move { Ok(send_transfer(&core, &t).await) }).await?;
                let mut i = self.inner();
                let local = i.local;
                i.remote.transfer_answered(id, result, local);
            }
        }
        Ok(())
    }

    /// Playback here changed: started, paused (by a takeover), cleared.
    pub fn set_local(&self, local: LocalPlay) {
        let mut i = self.inner();
        i.local = local;
        log_notice(i.remote.local_changed(local));
    }

    /// Playback started here: the controls come back, or a transfer to here arrived.
    pub fn playing_here(&self) {
        let mut i = self.inner();
        i.local = LocalPlay { playing: true, has_track: true, ..i.local };
        log_notice(i.remote.playing_here());
    }

    /// Queue `action` for the target; the view shows its result right away. `source`: for the log.
    pub fn command(&self, action: RemoteAction, source: String) {
        if self.inner().command(action, &source) {
            self.wake.notify_one();
        }
    }

    /// Device picked: move playback to `to` (None = here), from the target, else from here when
    /// something is loaded, else from the active device. Playing there already, or nothing plays
    /// anywhere: only the controls move.
    pub fn transfer(&self, to: Option<String>) {
        if self.inner().transfer(to.as_deref()) {
            self.wake.notify_one();
        }
    }

    /// Controls back to local playback; the device keeps playing.
    pub fn choose_local(&self) {
        self.inner().remote.choose_local();
    }

    /// See [`Remote::begin_pending`].
    pub fn begin_pending(&self, key: String, name: String) {
        debug!("pending switch to {name}");
        self.inner().remote.begin_pending(&key, &name);
    }

    pub fn end_pending(&self, key: String) {
        self.inner().remote.end_pending(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{RemoteDevice, RemoteTrack};

    fn inner(active: Option<&str>) -> Inner {
        let mut remote = Remote::new("this phone", None);
        let local = LocalPlay { listed: true, ..Default::default() };
        remote.on_state(
            RemoteState {
                version: 1,
                devices: vec![RemoteDevice { id: "pc".into(), name: "Desktop".into(), can_play: true, ..Default::default() }],
                active_device_id: active.map(Into::into),
                track: active.map(|_| RemoteTrack { uri: "spotify:track:a".into(), ..Default::default() }),
                is_playing: active.is_some(),
                ..Default::default()
            },
            local,
        );
        Inner { remote, local, version: 1, jobs: VecDeque::new() }
    }

    #[test]
    fn commands_queue_in_order_and_show_right_away() {
        let mut i = inner(Some("pc"));
        assert_eq!(i.view().target.as_deref(), Some("pc"));
        assert!(i.command(RemoteAction::Pause, "test"));
        assert!(i.command(RemoteAction::SetShuffle { on: true }, "test"));
        let s = i.view().state.unwrap();
        assert!(!s.is_playing && s.shuffle);
        let labels: Vec<String> = i.jobs.iter().map(|j| match j { Job::Command(o) => o.label.clone(), Job::Transfer(t) => t.to_name.clone() }).collect();
        assert_eq!(labels, ["pause", "shuffle on"]);
    }

    #[test]
    fn refusals_show_and_queue_nothing() {
        let mut i = inner(None);
        assert!(!i.command(RemoteAction::Next, "test"));
        assert!(i.view().error.is_some() && i.jobs.is_empty());
    }

    #[test]
    fn picking_a_device() {
        let mut i = inner(None);
        assert!(!i.transfer(Some("pc")));
        assert_eq!(i.view().target.as_deref(), Some("pc"), "nothing plays anywhere: control it");

        let mut i = inner(Some("pc"));
        assert!(i.transfer(None));
        assert_eq!(i.view().switching, Some(RemoteSwitch { to: None, name: "this phone".into() }));
        assert_eq!(i.view().target.as_deref(), Some("pc"), "until it arrives");
        assert!(!i.command(RemoteAction::Next, "test"), "no commands halfway");
        assert_eq!(i.jobs.len(), 1);
    }

    #[test]
    fn device_not_answering_reads_as_that() {
        assert!(refusal("not found: { Response status code: 410 Gone: {\"error_type\":\"COMMAND_FAILED\"} }").contains("didn't answer"));
        assert_eq!(refusal("403"), "403");
    }
}

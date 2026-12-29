//! Play queue, like Spotify: a context (playlist/album/Liked
//! Songs/artist/search results) played in order or shuffled, hand-queued tracks ("add to queue")
//! that play right after the current one before the context continues, repeat off/context/track,
//! and autoplay recommendations appended when the context is about to run out.
//!
//! One play order holds what played (at most [`rules::MAX_HISTORY`]), the current entry and what
//! comes next; nothing leaves it by playing, so previous/next walk the same entries back and forth.
//!
//! Pure model: no I/O, no player calls. The caller plays what `advance`/`previous` return,
//! preloads `peek_next`, prefetches `upcoming`, and asks the core for autoplay via
//! `autoplay_request` → `append_autoplay`.
//!
//! Every entry has a [`Uid`], stable while it's in the queue (Spotify Connect refers to queue
//! entries by uid: skip to, reorder, remove).

use std::collections::{HashMap, HashSet};

use log::{debug, info};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use serde::{Deserialize, Serialize};

use super::model::{ContextInfo, ContextRef};
use super::rules::{self, UpcomingEntry};
pub use super::rules::{AutoplayRequest, Origin, Repeat};
use crate::connect::{MAX_NEXT, MAX_PREV, RemoteTrack};
use crate::library::TrackInfo as Track;

/// Why we move on: the track ended (honours repeat-track) or the user skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Advance {
    EndOfTrack,
    User,
}

/// Stable id of one queue entry, unique per process (random base, then counting).
pub type Uid = u64;

/// One queue entry, for views that need its identity (Connect state).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Item<'a> {
    pub track: &'a Track,
    pub uid: Uid,
    pub origin: Origin,
}

impl Item<'_> {
    pub fn remote_track(&self) -> RemoteTrack {
        RemoteTrack { uri: self.track.uri(), uid: uid_str(self.uid), provider: self.origin.provider().into(), ..Default::default() }
    }
}

/// A [`Uid`] as other devices see it.
pub fn uid_str(uid: Uid) -> String {
    format!("{uid:016x}")
}

fn parse_uid(s: &str) -> Option<Uid> {
    (s.len() == 16).then(|| u64::from_str_radix(s, 16).ok()).flatten()
}

/// Where an upcoming entry is: index into `user_queue`, or into `upcoming_context`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upcoming {
    Queued(usize),
    Context(usize),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Source {
    /// Index into `tracks`: a context or autoplay track.
    Track(usize),
    /// Hand-queued.
    Queued(Track),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    uid: Uid,
    source: Source,
}

impl Entry {
    fn is_queued(&self) -> bool {
        matches!(self.source, Source::Queued(_))
    }

    fn track_index(&self) -> Option<usize> {
        match self.source {
            Source::Track(i) => Some(i),
            Source::Queued(_) => None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(from = "SavedQueue")]
pub struct Queue {
    context: Option<ContextInfo>,
    /// Context tracks, then autoplay ones from `autoplay_from`.
    tracks: Vec<Track>,
    autoplay_from: usize,
    /// Play order: played, current, upcoming (hand-queued first).
    entries: Vec<Entry>,
    /// Index into `entries` of the current one; None: nothing started, all of them are upcoming.
    pos: Option<usize>,
    shuffle: bool,
    repeat: Repeat,
    /// Autoplay key that returned nothing: don't ask again.
    autoplay_exhausted: Option<String>,
    /// Last uid handed out.
    last_uid: Uid,
    /// Decides the next repeat round's shuffle, so `peek_next` knows its first track.
    round_seed: u64,
}

enum Step {
    Same,
    To(usize),
    /// Repeat context: a new round of the context tracks (reshuffled when shuffling).
    Wrap,
}

impl Queue {
    pub fn new() -> Self {
        // Random base: uids from an earlier run (still in other clients' views) never match.
        Self { last_uid: rand::rng().random::<u64>() >> 16, round_seed: rand::rng().random(), ..Self::default() }
    }

    fn new_uid(&mut self) -> Uid {
        self.last_uid = self.last_uid.wrapping_add(1);
        self.last_uid
    }

    fn entry(&mut self, source: Source) -> Entry {
        Entry { uid: self.new_uid(), source }
    }

    pub fn context(&self) -> Option<&ContextInfo> {
        self.context.as_ref()
    }

    pub fn shuffle(&self) -> bool {
        self.shuffle
    }

    pub fn repeat(&self) -> Repeat {
        self.repeat
    }

    fn track_of<'a>(&'a self, e: &'a Entry) -> &'a Track {
        match &e.source {
            Source::Track(i) => &self.tracks[*i],
            Source::Queued(t) => t,
        }
    }

    fn origin_of_entry(&self, e: &Entry) -> Origin {
        match e.source {
            Source::Track(i) => self.origin_of(i),
            Source::Queued(_) => Origin::Queued,
        }
    }

    fn item_at(&self, p: usize) -> Item<'_> {
        let e = &self.entries[p];
        Item { track: self.track_of(e), uid: e.uid, origin: self.origin_of_entry(e) }
    }

    fn origins(&self) -> Vec<Origin> {
        self.entries.iter().map(|e| self.origin_of_entry(e)).collect()
    }

    /// Index into `entries` of the first upcoming one.
    fn next_from(&self) -> usize {
        self.pos.map_or(0, |p| p + 1).min(self.entries.len())
    }

    fn upcoming_entries(&self) -> &[Entry] {
        &self.entries[self.next_from()..]
    }

    /// Index into `entries` of the `n`th upcoming entry that is (not) hand-queued.
    fn upcoming_position(&self, queued: bool, n: usize) -> Option<usize> {
        let from = self.next_from();
        self.entries[from..].iter().enumerate().filter(|(_, e)| e.is_queued() == queued).nth(n).map(|(i, _)| from + i)
    }

    /// Unplayed hand-queued tracks, next first.
    pub fn user_queue(&self) -> impl Iterator<Item = &Track> {
        self.upcoming_entries().iter().filter(|e| e.is_queued()).map(|e| self.track_of(e))
    }

    /// Replace the context and start at `start` (index into `tracks`). History starts over;
    /// unplayed hand-queued tracks stay and play right after the start track (a Connect load
    /// that brings its own queue calls [`Self::clear_queued`] first).
    /// `shuffle`: the context's remembered mode (`ShuffleStore`); the start track stays first.
    /// `start: None` plays the whole context: its first track, or a random one when shuffling.
    pub fn set_context(&mut self, context: Option<ContextInfo>, tracks: Vec<Track>, start: Option<usize>, shuffle: bool) {
        let n = tracks.len();
        let carry = rules::queued_to_carry(self.origins(), (0..self.entries.len() as u32).collect(), self.pos.map(|p| p as u32));
        let carried: Vec<Entry> = carry.iter().map(|&i| self.entries[i as usize].clone()).collect();
        self.context = context;
        self.tracks = tracks;
        self.autoplay_from = n;
        self.autoplay_exhausted = None;
        self.shuffle = shuffle;
        self.round_seed = rand::rng().random();
        self.entries.clear();
        self.pos = None;
        let start = (n > 0).then(|| {
            let wanted = start.map_or(-1, |i| i32::try_from(i).unwrap_or(i32::MAX));
            rules::start_index(wanted, shuffle, self.tracks.iter().map(|t| !t.is_stub()).collect()) as usize
        });
        if let Some(start) = start {
            let order: Vec<usize> = if shuffle { std::iter::once(start).chain((0..n).filter(|&i| i != start)).collect() } else { (0..n).collect() };
            self.entries = order.into_iter().map(|i| self.entry(Source::Track(i))).collect();
            let p = if shuffle { 0 } else { start };
            self.pos = Some(p);
            if shuffle {
                self.reshuffle_upcoming();
            }
            self.entries.splice(p + 1..p + 1, carried.iter().cloned());
            self.trim_history();
        } else {
            self.entries = carried.clone();
        }
        info!(
            "queue: context {} with {n} tracks, start {start:?}, shuffle {shuffle}, {} queued kept, history cleared",
            self.context.as_ref().map(|c| c.context.key()).unwrap_or_else(|| "-".into()),
            carried.len()
        );
    }

    fn current_entry(&self) -> Option<&Entry> {
        self.pos.and_then(|p| self.entries.get(p))
    }

    fn current_index(&self) -> Option<usize> {
        self.current_entry().and_then(Entry::track_index)
    }

    /// Index of the playing track in the context's tracks; None while a hand-queued or
    /// autoplay track plays.
    pub fn current_context_index(&self) -> Option<usize> {
        self.current_index().filter(|&i| i < self.autoplay_from)
    }

    pub fn current(&self) -> Option<&Track> {
        self.current_entry().map(|e| self.track_of(e))
    }

    pub fn current_item(&self) -> Option<Item<'_>> {
        self.pos.filter(|&p| p < self.entries.len()).map(|p| self.item_at(p))
    }

    pub fn current_origin(&self) -> Option<Origin> {
        self.current_entry().map(|e| self.origin_of_entry(e))
    }

    fn origin_of(&self, i: usize) -> Origin {
        if i >= self.autoplay_from { Origin::Autoplay } else { Origin::Context }
    }

    /// Album normalisation gain: the current track plays in its own album's context.
    pub fn album_gain(&self) -> bool {
        self.current_index().is_some_and(|i| self.is_album_track(i))
    }

    /// [`Self::album_gain`] for the track [`Self::peek_next`] returns.
    pub fn next_album_gain(&self) -> bool {
        let index = match self.step(Advance::EndOfTrack) {
            Some(Step::Same) => return self.album_gain(),
            Some(Step::To(p)) => self.entries[p].track_index(),
            Some(Step::Wrap) => self.next_round().first().copied(),
            None => None,
        };
        index.is_some_and(|i| self.is_album_track(i))
    }

    fn is_album_track(&self, index: usize) -> bool {
        let Some(ContextRef::Album(album)) = self.context.as_ref().map(|c| &c.context) else { return false };
        self.origin_of(index) == Origin::Context && self.tracks[index].album_id.as_ref().is_none_or(|a| a == album)
    }

    fn step(&self, how: Advance) -> Option<Step> {
        if how == Advance::EndOfTrack && self.repeat == Repeat::Track && self.current().is_some() {
            return Some(Step::Same);
        }
        let next = self.next_from();
        if next < self.entries.len() {
            return Some(Step::To(next));
        }
        // Repeat-track + skip behaves like repeat context (Spotify keeps going).
        if self.repeat != Repeat::Off && self.autoplay_from > 0 {
            return Some(Step::Wrap);
        }
        None
    }

    /// The next repeat round: indices into the context's tracks, decided by `round_seed`.
    fn next_round(&self) -> Vec<usize> {
        let mut rng = StdRng::seed_from_u64(self.round_seed);
        rules::repeat_round_with(self.autoplay_from as u32, self.shuffle, &mut rng).into_iter().map(|i| i as usize).collect()
    }

    /// The track `advance(EndOfTrack)` would return (for preloading), also across a repeat wrap.
    pub fn peek_next(&self) -> Option<&Track> {
        match self.step(Advance::EndOfTrack)? {
            Step::Same => self.current(),
            Step::To(p) => Some(self.track_of(&self.entries[p])),
            Step::Wrap => self.next_round().first().map(|&i| &self.tracks[i]),
        }
    }

    /// Move on; returns the new current track (None: queue ended, playback should stop).
    pub fn advance(&mut self, how: Advance) -> Option<Track> {
        match self.step(how)? {
            Step::Same => {}
            Step::To(p) => self.pos = Some(p),
            Step::Wrap => {
                let round = self.next_round();
                let first = self.entries.len();
                for i in round {
                    let e = self.entry(Source::Track(i));
                    self.entries.push(e);
                }
                self.round_seed = rand::rng().random();
                self.pos = Some(first);
                info!("queue: new round of {} context tracks (repeat {:?}, shuffle {})", self.autoplay_from, self.repeat, self.shuffle);
            }
        }
        self.trim_history();
        self.current().cloned()
    }

    fn trim_history(&mut self) {
        let Some(p) = self.pos else { return };
        let drop = rules::history_overflow(p as u32) as usize;
        if drop > 0 {
            self.entries.drain(..drop);
            self.pos = Some(p - drop);
            debug!("queue: dropped {drop} oldest history entries");
        }
    }

    /// Go back one entry (what played before, hand-queued ones too). At the start: the first
    /// track again.
    pub fn previous(&mut self) -> Option<Track> {
        let p = self.pos?;
        if p > 0 {
            self.pos = Some(p - 1);
        }
        self.current().cloned()
    }

    fn jump(&mut self, to: usize) -> Option<Track> {
        let skipped = to - self.next_from();
        self.pos = Some(to);
        if skipped > 0 {
            info!("queue: jumped over {skipped} upcoming entries, now in history");
        }
        self.trim_history();
        self.current().cloned()
    }

    /// Jump to an upcoming context/autoplay track (index into `upcoming_context`); everything
    /// before it, hand-queued ones included, goes into the history.
    pub fn skip_to_context(&mut self, offset: usize) -> Option<Track> {
        let to = self.upcoming_position(false, offset)?;
        self.jump(to)
    }

    /// Play hand-queued track `index` (into `user_queue`) now; the ones before it go into the
    /// history.
    pub fn skip_to_queued(&mut self, index: usize) -> Option<Track> {
        let to = self.upcoming_position(true, index)?;
        self.jump(to)
    }

    pub fn skip_to(&mut self, to: Upcoming) -> Option<Track> {
        match to {
            Upcoming::Queued(i) => self.skip_to_queued(i),
            Upcoming::Context(i) => self.skip_to_context(i),
        }
    }

    /// Hand-queued first, then the context in play order (no wrap), at most `n`.
    pub fn upcoming(&self, n: usize) -> Vec<&Track> {
        self.upcoming_entries().iter().take(n).map(|e| self.track_of(e)).collect()
    }

    /// How many entries [`Self::upcoming`] would list without a limit.
    pub fn upcoming_len(&self) -> usize {
        self.upcoming_entries().len()
    }

    /// [`Self::upcoming`] with uids and origins.
    pub fn upcoming_items(&self, n: usize) -> Vec<Item<'_>> {
        let from = self.next_from();
        (from..self.entries.len()).take(n).map(|p| self.item_at(p)).collect()
    }

    /// Played entries before the current one (hand-queued ones too), oldest first, at most `n`.
    pub fn played_items(&self, n: usize) -> Vec<Item<'_>> {
        let end = self.pos.unwrap_or(0).min(self.entries.len());
        (end.saturating_sub(n)..end).map(|p| self.item_at(p)).collect()
    }

    /// What other devices see around the current track: (played, upcoming).
    pub fn published(&self) -> (Vec<RemoteTrack>, Vec<RemoteTrack>) {
        let remote = |items: Vec<Item>| items.iter().map(Item::remote_track).collect();
        (remote(self.played_items(MAX_PREV)), remote(self.upcoming_items(MAX_NEXT)))
    }

    /// The upcoming entry a remote wants to skip to.
    pub fn find_upcoming(&self, track: &RemoteTrack) -> Option<Upcoming> {
        let up = self.upcoming_entries();
        let entries = up.iter().map(|e| UpcomingEntry { uid: uid_str(e.uid), track_id: self.track_of(e).id.clone() }).collect();
        let i = rules::skip_target(entries, track.clone())? as usize;
        let queued = up[i].is_queued();
        let n = up[..i].iter().filter(|e| e.is_queued() == queued).count();
        Some(if queued { Upcoming::Queued(n) } else { Upcoming::Context(n) })
    }

    /// Another device edited the upcoming list (see [`rules::plan_set_queue`]); entries new to us
    /// are hand-queued, and so are context tracks it moved into the queue (provider "queue").
    /// Returns how many were added and removed.
    pub fn set_queue(&mut self, next: &[RemoteTrack], added: &[Track]) -> (usize, usize) {
        let uids = self.upcoming_entries().iter().map(|e| uid_str(e.uid)).collect();
        let plan = rules::plan_set_queue(uids, next.to_vec(), added.iter().map(|t| t.id.clone()).collect());
        let ours: HashMap<&str, Uid> =
            plan.add.iter().map(|a| (a.uid.as_str(), self.add_to_queue(added[a.added_index as usize].clone()))).collect();
        let uid = |s: &String| ours.get(s.as_str()).copied().or_else(|| parse_uid(s));
        let remove: HashSet<Uid> = plan.remove.iter().filter_map(uid).collect();
        let order: Vec<Uid> = plan.order.iter().filter_map(uid).collect();
        let from = self.next_from();
        let mut upcoming = self.entries.split_off(from);
        upcoming.retain(|e| !remove.contains(&e.uid));
        let queued: HashSet<Uid> = next.iter().filter(|t| t.provider == Origin::Queued.provider()).filter_map(|t| parse_uid(&t.uid)).collect();
        for e in upcoming.iter_mut().filter(|e| queued.contains(&e.uid)) {
            if let Some(i) = e.track_index() {
                e.source = Source::Queued(self.tracks[i].clone());
            }
        }

        // Hand-queued stay before the context; entries not in the list stay behind those that are.
        let rank: HashMap<Uid, usize> = order.iter().enumerate().map(|(i, &u)| (u, i)).collect();
        upcoming.sort_by_key(|e| (!e.is_queued(), rank.get(&e.uid).copied().unwrap_or(usize::MAX)));
        self.entries.extend(upcoming);
        debug!("queue: upcoming set ({} wanted, {} added, {} removed)", next.len(), plan.add.len(), remove.len());
        (plan.add.len(), remove.len())
    }

    /// Position of `up` in [`Self::upcoming_items`].
    pub fn upcoming_index(&self, up: Upcoming) -> Option<usize> {
        let p = match up {
            Upcoming::Queued(n) => self.upcoming_position(true, n)?,
            Upcoming::Context(n) => self.upcoming_position(false, n)?,
        };
        Some(p - self.next_from())
    }

    /// Move an upcoming entry one step ([`rules::move_step`]). Returns its new position in
    /// [`Self::upcoming_items`]; None: nowhere to go.
    pub fn move_step(&mut self, from: usize, down: bool) -> Option<usize> {
        let origins: Vec<Origin> = self.upcoming_entries().iter().map(|e| self.origin_of_entry(e)).collect();
        let (to, wanted) = rules::move_step(&origins, from, down)?;
        self.move_upcoming(from, to, wanted).map(|_| to)
    }

    /// Move the upcoming entry `from` to `to` (its position afterwards) into the section `wanted`
    /// ([`rules::moved_origin`]). Returns the origin it got; None: no such entry.
    pub fn move_upcoming(&mut self, from: usize, to: usize, wanted: Origin) -> Option<Origin> {
        let origins: Vec<Origin> = self.upcoming_entries().iter().map(|e| self.origin_of_entry(e)).collect();
        let old = *origins.get(from)?;
        let origin = rules::moved_origin(origins, from as u32, to as u32, wanted)?;
        let first = self.next_from();
        let mut e = self.entries.remove(first + from);
        let at = first + to;
        if origin != old {
            let track = self.track_of(&e).clone();
            e.source = match origin {
                Origin::Queued => Source::Queued(track),
                _ => Source::Track(self.insert_track(track, origin, at)),
            };
        }
        self.entries.insert(at, e);
        Some(origin)
    }

    /// A track that joins the context or autoplay: into `tracks`, next to the one it plays after
    /// (`entries` index `at`), so it also has a place in the unshuffled order and repeat rounds.
    fn insert_track(&mut self, track: Track, origin: Origin, at: usize) -> usize {
        let same = |e: &Entry| e.track_index().filter(|&i| self.origin_of(i) == origin);
        let before = at.checked_sub(1).and_then(|p| same(&self.entries[p])).map(|i| i + 1);
        let i = before.or_else(|| self.entries.get(at).and_then(same)).unwrap_or(self.autoplay_from);
        self.tracks.insert(i, track);
        if origin == Origin::Context {
            self.autoplay_from += 1;
        }
        for e in &mut self.entries {
            if let Source::Track(j) = &mut e.source
                && *j >= i
            {
                *j += 1;
            }
        }
        i
    }

    /// Fill stub entries (id only, empty title) with their metadata. Returns how many.
    pub fn fill_stubs(&mut self, by_id: &HashMap<String, Track>) -> usize {
        let queued = self.entries.iter_mut().filter_map(|e| match &mut e.source {
            Source::Queued(t) => Some(t),
            Source::Track(_) => None,
        });
        let mut n = 0;
        for t in self.tracks.iter_mut().chain(queued) {
            if t.is_stub()
                && let Some(full) = by_id.get(&t.id)
            {
                *t = full.clone();
                n += 1;
            }
        }
        n
    }

    /// Remove stub entries with these ids (unavailable tracks), except the current one.
    /// Returns how many tracks went.
    pub fn drop_stubs(&mut self, ids: &HashSet<String>) -> usize {
        let gone = |t: &Track| t.is_stub() && ids.contains(&t.id);
        let cur = self.current_index();
        let keep: Vec<bool> = self.tracks.iter().enumerate().map(|(i, t)| Some(i) == cur || !gone(t)).collect();
        // Old track index -> new one, for the kept ones.
        let mut map = vec![None; keep.len()];
        let mut next = 0;
        for (i, &k) in keep.iter().enumerate() {
            if k {
                map[i] = Some(next);
                next += 1;
            }
        }
        let pos = self.pos;
        let mut kept_before_pos = 0;
        let mut queued_gone = 0;
        for (p, mut e) in std::mem::take(&mut self.entries).into_iter().enumerate() {
            let kept = match &mut e.source {
                Source::Track(i) => map[*i].map(|new| *i = new).is_some(),
                Source::Queued(t) => Some(p) == pos || !gone(t),
            };
            if !kept {
                queued_gone += usize::from(e.is_queued());
                continue;
            }
            if pos.is_some_and(|c| p < c) {
                kept_before_pos += 1;
            }
            self.entries.push(e);
        }
        if pos.is_some() {
            self.pos = Some(kept_before_pos);
        }
        self.autoplay_from = keep[..self.autoplay_from].iter().filter(|&&k| k).count();
        let mut it = keep.iter();
        self.tracks.retain(|_| *it.next().expect("same length"));
        keep.len() - next + queued_gone
    }

    /// Upcoming context/autoplay tracks with their origin (TUI queue view).
    pub fn upcoming_context(&self) -> Vec<(&Track, Origin)> {
        self.upcoming_entries().iter().filter(|e| !e.is_queued()).map(|e| (self.track_of(e), self.origin_of_entry(e))).collect()
    }

    /// Right after the current track, behind the unplayed hand-queued ones.
    pub fn add_to_queue(&mut self, track: Track) -> Uid {
        let at = match self.pos {
            Some(p) => {
                let following = self.entries[p + 1..].iter().map(|e| self.origin_of_entry(e)).take_while(|o| *o == Origin::Queued).collect();
                rules::queued_insert_index(p as u32, following) as usize
            }
            None => self.entries.iter().take_while(|e| e.is_queued()).count(),
        };
        debug!("queue: +{} (hand-queued, {} waiting)", track.id, self.user_queue().count() + 1);
        let e = self.entry(Source::Queued(track));
        let uid = e.uid;
        self.entries.insert(at.min(self.entries.len()), e);
        uid
    }

    /// Remove unplayed hand-queued track `index` (into `user_queue`).
    pub fn remove_queued(&mut self, index: usize) -> Option<Track> {
        let p = self.upcoming_position(true, index)?;
        match self.entries.remove(p).source {
            Source::Queued(t) => Some(t),
            Source::Track(_) => None,
        }
    }

    /// Remove the unplayed hand-queued tracks; played ones stay in the history.
    pub fn clear_queued(&mut self) {
        let from = self.next_from();
        let mut p = 0;
        self.entries.retain(|e| {
            p += 1;
            p <= from || !e.is_queued()
        });
    }

    /// On: new random order for the context/autoplay tracks after the current one (autoplay
    /// stays last, unplayed hand-queued stay first). Off: unplayed hand-queued, then the context
    /// continues in context order after the current (or last played) context track. History
    /// stays as it is either way.
    pub fn set_shuffle(&mut self, on: bool) {
        if self.shuffle == on {
            return;
        }
        self.shuffle = on;
        if on {
            self.reshuffle_upcoming();
        } else {
            self.unshuffle_upcoming();
        }
        info!("queue: shuffle {}, {} upcoming", if on { "on" } else { "off" }, self.upcoming_len());
    }

    fn reshuffle_upcoming(&mut self) {
        let Some(p) = self.pos else { return };
        let order = (0..self.entries.len() as u32).collect();
        if let Some(new) = rules::shuffled_order(self.origins(), order, p as u32, true) {
            let mut old: Vec<Option<Entry>> = std::mem::take(&mut self.entries).into_iter().map(Some).collect();
            self.entries = new.into_iter().map(|i| old[i as usize].take().expect("permutation")).collect();
        }
    }

    fn unshuffle_upcoming(&mut self) {
        let from = self.next_from();
        let anchor = self.entries[..from].iter().rev().find_map(Entry::track_index);
        let upcoming = self.entries.split_off(from);
        let mut uids: HashMap<usize, Uid> = HashMap::new();
        for e in upcoming.iter().rev() {
            if let Some(i) = e.track_index() {
                uids.insert(i, e.uid);
            }
        }
        self.entries.extend(upcoming.into_iter().filter(Entry::is_queued));
        for i in anchor.map_or(0, |a| a + 1)..self.tracks.len() {
            let e = match uids.remove(&i) {
                Some(uid) => Entry { uid, source: Source::Track(i) },
                None => self.entry(Source::Track(i)),
            };
            self.entries.push(e);
        }
    }

    pub fn set_repeat(&mut self, repeat: Repeat) {
        self.repeat = repeat;
    }

    /// Autoplay, when due and not exhausted for this queue. `username` for the Liked Songs
    /// context uri.
    pub fn autoplay_request(&self, username: Option<&str>) -> Option<AutoplayRequest> {
        if !rules::autoplay_due(self.repeat, self.entries.len() as u32, self.pos? as u32) {
            return None;
        }
        let key = self.autoplay_key()?;
        if self.autoplay_exhausted.as_deref() == Some(&key) {
            return None;
        }
        let recent_track_ids = self.recent_track_ids();
        let seed = rules::autoplay_seed(self.context.as_ref().and_then(|c| c.context.uri(username)), &recent_track_ids)?;
        Some(AutoplayRequest { seed, recent_track_ids, key })
    }

    /// Context/autoplay track ids in play order, each once (at its last place: the seed is the
    /// last one).
    fn recent_track_ids(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let mut ids: Vec<String> =
            self.entries.iter().rev().filter_map(Entry::track_index).filter(|&i| seen.insert(i)).map(|i| self.tracks[i].id.clone()).collect();
        ids.reverse();
        ids
    }

    /// From the context itself, not its uri: that one changes once the username is known. Not
    /// from hand-queued entries: adding one mustn't drop an autoplay result on its way.
    fn autoplay_key(&self) -> Option<String> {
        let base = match &self.context {
            Some(c) => c.context.key(),
            None => format!("track_{}", self.tracks[self.entries.iter().rev().find_map(Entry::track_index)?].id),
        };
        Some(rules::autoplay_key(&base, self.tracks.len()))
    }

    /// Append recommendations from `autoplay_request`. False (dropped) when the queue changed
    /// meanwhile. Empty `tracks` marks the request exhausted.
    pub fn append_autoplay(&mut self, key: &str, tracks: Vec<Track>) -> bool {
        if self.autoplay_key().as_deref() != Some(key) {
            debug!("autoplay result for {key} dropped: queue changed");
            return false;
        }
        if tracks.is_empty() {
            self.autoplay_exhausted = Some(key.to_string());
            return true;
        }
        let start = self.tracks.len();
        let seen: HashSet<&str> = self.tracks.iter().map(|t| t.id.as_str()).collect();
        let fresh: Vec<Track> = tracks.into_iter().filter(|t| !seen.contains(t.id.as_str())).collect();
        debug!("queue: +{} autoplay tracks", fresh.len());
        self.tracks.extend(fresh);
        for i in start..self.tracks.len() {
            let e = self.entry(Source::Track(i));
            self.entries.push(e);
        }
        true
    }

    /// Internal invariants hold (a deserialised queue from disk: no panics later on bad indices).
    pub fn validate(&self) -> Result<(), String> {
        let n = self.tracks.len();
        if self.autoplay_from > n {
            return Err(format!("autoplay from {} beyond {n} tracks", self.autoplay_from));
        }
        let mut uids = HashSet::new();
        for e in &self.entries {
            if e.track_index().is_some_and(|i| i >= n) {
                return Err(format!("entry for track {:?} beyond {n} tracks", e.track_index()));
            }
            if !uids.insert(e.uid) {
                return Err(format!("uid {} repeated", uid_str(e.uid)));
            }
        }
        if self.pos.is_some_and(|p| p >= self.entries.len()) {
            return Err(format!("position {:?} beyond {} entries", self.pos, self.entries.len()));
        }
        Ok(())
    }
}

/// `queue.json` as written now or before the history (context `order` + `pos`, hand-queued in
/// `user`/`playing_queued`, dropped once played).
#[derive(Deserialize)]
struct SavedQueue {
    #[serde(default)]
    context: Option<ContextInfo>,
    #[serde(default)]
    tracks: Vec<Track>,
    #[serde(default)]
    autoplay_from: usize,
    #[serde(default)]
    entries: Option<Vec<Entry>>,
    #[serde(default)]
    pos: Option<usize>,
    #[serde(default)]
    shuffle: bool,
    #[serde(default)]
    repeat: Repeat,
    #[serde(default)]
    autoplay_exhausted: Option<String>,
    #[serde(default)]
    last_uid: Uid,
    #[serde(default)]
    round_seed: Option<u64>,
    #[serde(default)]
    uids: Vec<Uid>,
    #[serde(default)]
    order: Vec<usize>,
    #[serde(default)]
    user: Vec<OldEntry>,
    #[serde(default)]
    playing_queued: Option<OldEntry>,
}

#[derive(Deserialize)]
struct OldEntry {
    uid: Uid,
    track: Track,
}

impl From<SavedQueue> for Queue {
    fn from(s: SavedQueue) -> Self {
        let mut q = Queue {
            context: s.context,
            tracks: s.tracks,
            autoplay_from: s.autoplay_from,
            entries: Vec::new(),
            pos: s.pos,
            shuffle: s.shuffle,
            repeat: s.repeat,
            autoplay_exhausted: s.autoplay_exhausted,
            last_uid: s.last_uid,
            round_seed: s.round_seed.unwrap_or_else(|| rand::rng().random()),
        };
        if let Some(entries) = s.entries {
            q.entries = entries;
            return q;
        }
        let split = s.pos.map_or(0, |p| (p + 1).min(s.order.len()));
        let context = |q: &mut Queue, i: usize| match s.uids.get(i) {
            Some(&uid) => Entry { uid, source: Source::Track(i) },
            None => q.entry(Source::Track(i)),
        };
        for &i in &s.order[..split] {
            let e = context(&mut q, i);
            q.entries.push(e);
        }
        q.pos = split.checked_sub(1);
        if let Some(e) = s.playing_queued {
            q.entries.push(Entry { uid: e.uid, source: Source::Queued(e.track) });
            q.pos = Some(q.entries.len() - 1);
        }
        q.entries.extend(s.user.into_iter().map(|e| Entry { uid: e.uid, source: Source::Queued(e.track) }));
        for &i in &s.order[split..] {
            let e = context(&mut q, i);
            q.entries.push(e);
        }
        info!("queue: migrated a queue.json from before the history ({} entries)", q.entries.len());
        q
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(id: &str) -> Track {
        Track {
            id: id.into(),
            title: id.into(),
            artists: String::new(),
            album: String::new(),
            album_id: Some("alb".into()),
            image_url: None,
            duration_ms: 1000,
            artist_refs: vec![],
        }
    }

    fn tracks(ids: &[&str]) -> Vec<Track> {
        ids.iter().map(|i| t(i)).collect()
    }

    fn album() -> Option<ContextInfo> {
        Some(ContextInfo { context: ContextRef::Album("alb".into()), title: "A".into(), subtitle: String::new(), image_url: None, owner: None })
    }

    fn id(t: Option<Track>) -> Option<String> {
        t.map(|t| t.id)
    }

    #[test]
    fn plays_in_order_and_ends() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c"]), Some(1), false);
        assert_eq!(q.current().unwrap().id, "b");
        assert_eq!(q.peek_next().unwrap().id, "c");
        assert_eq!(id(q.advance(Advance::EndOfTrack)), Some("c".into()));
        assert_eq!(q.advance(Advance::EndOfTrack), None);
    }

    #[test]
    fn queued_tracks_play_before_the_context_continues() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c"]), Some(0), false);
        q.add_to_queue(t("x"));
        q.add_to_queue(t("y"));
        assert_eq!(q.peek_next().unwrap().id, "x");
        assert_eq!(id(q.advance(Advance::User)), Some("x".into()));
        assert_eq!(q.current_origin(), Some(Origin::Queued));
        assert!(!q.album_gain());
        assert_eq!(id(q.advance(Advance::User)), Some("y".into()));
        assert_eq!(id(q.advance(Advance::User)), Some("b".into()));
        assert!(q.album_gain());
        assert!(q.next_album_gain());
        q.add_to_queue(t("z"));
        assert!(!q.next_album_gain());
    }

    #[test]
    fn previous_from_queued_returns_to_context_track_and_next_replays_the_queued_one() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b"]), Some(0), false);
        q.add_to_queue(t("x"));
        q.advance(Advance::User);
        assert_eq!(id(q.previous()), Some("a".into()));
        assert_eq!(id(q.previous()), Some("a".into()));
        assert_eq!(id(q.advance(Advance::User)), Some("x".into()));
        assert_eq!(q.current_origin(), Some(Origin::Queued));
        assert_eq!(id(q.advance(Advance::User)), Some("b".into()));
    }

    fn played_ids(q: &Queue) -> Vec<String> {
        q.played_items(1000).iter().map(|i| i.track.id.clone()).collect()
    }

    #[test]
    fn back_and_forth_replays_the_same_entries() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c", "d"]), Some(0), true);
        q.add_to_queue(t("x"));
        q.add_to_queue(t("y"));
        let mut forward = Vec::new();
        for _ in 0..4 {
            q.advance(Advance::User);
            let i = q.current_item().unwrap();
            forward.push((i.track.id.clone(), i.uid));
        }
        assert_eq!(forward[..2].iter().map(|f| f.0.as_str()).collect::<Vec<_>>(), ["x", "y"]);
        for _ in 0..4 {
            q.previous();
        }
        let mut again = Vec::new();
        for _ in 0..4 {
            q.advance(Advance::User);
            let i = q.current_item().unwrap();
            again.push((i.track.id.clone(), i.uid));
        }
        assert_eq!(again, forward);
        assert_eq!(played_ids(&q).len(), 4);
    }

    #[test]
    fn jumping_ahead_puts_the_skipped_entries_in_history() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c", "d"]), Some(0), false);
        q.add_to_queue(t("x"));
        q.add_to_queue(t("y"));
        q.add_to_queue(t("z"));
        assert_eq!(id(q.skip_to_queued(1)), Some("y".into()));
        assert_eq!(played_ids(&q), ["a", "x"]);
        assert_eq!(q.user_queue().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["z"]);
        assert_eq!(id(q.skip_to(Upcoming::Context(1))), Some("c".into()));
        assert_eq!(played_ids(&q), ["a", "x", "y", "z", "b"]);
        assert_eq!(q.user_queue().count(), 0);
        assert_eq!(id(q.previous()), Some("b".into()));
        assert_eq!(id(q.previous()), Some("z".into()));
        assert_eq!(q.skip_to_queued(0), None);
        assert_eq!(q.skip_to_context(9), None);
    }

    #[test]
    fn added_tracks_go_behind_unplayed_queued_ones_not_played_ones() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c"]), Some(0), false);
        q.add_to_queue(t("x"));
        q.advance(Advance::User);
        q.add_to_queue(t("y"));
        q.add_to_queue(t("z"));
        assert_eq!(upcoming_ids(&q), ["y", "z", "b", "c"]);
        assert_eq!(played_ids(&q), ["a"]);
    }

    #[test]
    fn repeat_modes() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b"]), Some(1), false);
        q.set_repeat(Repeat::Track);
        assert_eq!(id(q.advance(Advance::EndOfTrack)), Some("b".into()));
        assert_eq!(id(q.advance(Advance::User)), Some("a".into()));
        q.set_repeat(Repeat::Context);
        q.advance(Advance::User);
        assert_eq!(id(q.advance(Advance::EndOfTrack)), Some("a".into()));
        assert_eq!(id(q.previous()), Some("b".into()));
    }

    #[test]
    fn repeat_round_has_context_tracks_only_and_history_continues() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b"]), Some(0), false);
        q.set_repeat(Repeat::Context);
        q.advance(Advance::User);
        let req = q.autoplay_request(None);
        assert!(req.is_none(), "no autoplay with repeat");
        q.add_to_queue(t("x"));
        assert_eq!(id(q.advance(Advance::EndOfTrack)), Some("x".into()));
        assert_eq!(q.peek_next().unwrap().id, "a");
        assert!(q.next_album_gain());
        assert_eq!(id(q.advance(Advance::EndOfTrack)), Some("a".into()));
        assert_eq!(upcoming_ids(&q), ["b"]);
        assert_eq!(id(q.previous()), Some("x".into()), "previous goes into the last round");
        assert_eq!(id(q.advance(Advance::User)), Some("a".into()));
        assert_eq!(played_ids(&q), ["a", "b", "x"]);
        let uids: HashSet<Uid> = q.played_items(10).iter().chain(&q.current_item()).map(|i| i.uid).collect();
        assert_eq!(uids.len(), 4, "a new round gets new uids");
    }

    #[test]
    fn shuffled_repeat_round_is_known_before_the_wrap_and_reshuffled() {
        let ids: Vec<String> = (0..30).map(|i| i.to_string()).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut q = Queue::new();
        q.set_context(album(), tracks(&refs), Some(0), true);
        q.set_repeat(Repeat::Context);
        let first_round: Vec<String> =
            std::iter::once("0".to_string()).chain(q.upcoming(100).iter().map(|t| t.id.clone())).collect();
        q.add_to_queue(t("x"));
        for _ in 0..30 {
            q.advance(Advance::User);
        }
        assert_eq!(q.current().unwrap().id, first_round[29]);
        let peeked = q.peek_next().unwrap().id.clone();
        assert_eq!(id(q.advance(Advance::EndOfTrack)), Some(peeked));
        let mut second: Vec<String> =
            std::iter::once(q.current().unwrap().id.clone()).chain(q.upcoming(100).iter().map(|t| t.id.clone())).collect();
        assert_ne!(second, first_round, "second round in the same order: 1 in 30!");
        second.sort();
        let mut sorted = first_round.clone();
        sorted.sort();
        assert_eq!(second, sorted, "context tracks only, no queued x");
        assert_eq!(q.previous().unwrap().id, first_round[29]);
    }

    #[test]
    fn history_keeps_the_last_hundred_entries() {
        let ids: Vec<String> = (0..150).map(|i| i.to_string()).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut q = Queue::new();
        q.set_context(album(), tracks(&refs), Some(0), false);
        for _ in 0..120 {
            q.advance(Advance::User);
        }
        let played = played_ids(&q);
        assert_eq!((played.len(), played[0].as_str()), (100, "20"));
        q.set_context(album(), tracks(&refs), Some(140), false);
        assert_eq!(played_ids(&q).len(), 100);
        q.validate().unwrap();
    }

    #[test]
    fn whole_context_starts_random_when_shuffling_first_otherwise() {
        let ids: Vec<String> = (0..50).map(|i| i.to_string()).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut q = Queue::new();
        q.set_context(album(), tracks(&refs), None, false);
        assert_eq!(q.current().unwrap().id, "0");
        // 20 shuffled starts all landing on track 0 by chance: 1 in 50^20.
        let starts: Vec<String> = (0..20)
            .map(|_| {
                q.set_context(album(), tracks(&refs), None, true);
                assert_eq!(q.upcoming(100).len(), 49);
                q.current().unwrap().id.clone()
            })
            .collect();
        assert!(starts.iter().any(|s| s != "0"), "shuffled play always started on track 0");
    }

    #[test]
    fn shuffle_keeps_current_first_and_unshuffle_continues_in_order() {
        let mut q = Queue::new();
        let ids: Vec<String> = (0..20).map(|i| i.to_string()).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        q.set_context(album(), tracks(&refs), Some(5), true);
        assert_eq!(q.current().unwrap().id, "5");
        let mut seen: Vec<String> = q.upcoming(100).iter().map(|t| t.id.clone()).collect();
        seen.sort();
        assert_eq!(seen.len(), 19);
        q.advance(Advance::User);
        let cur: usize = q.current().unwrap().id.parse().unwrap();
        q.set_shuffle(false);
        assert_eq!(q.current().unwrap().id, cur.to_string());
        assert_eq!(played_ids(&q), ["5"]);
        if cur + 1 < 20 {
            assert_eq!(q.peek_next().unwrap().id, (cur + 1).to_string());
        }
    }

    #[test]
    fn shuffle_on_keeps_history_and_unplayed_queued_first() {
        let ids: Vec<String> = (0..20).map(|i| i.to_string()).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut q = Queue::new();
        q.set_context(album(), tracks(&refs), Some(0), false);
        q.add_to_queue(t("x"));
        q.advance(Advance::User);
        q.advance(Advance::User);
        q.add_to_queue(t("y"));
        let up_before: Vec<(String, Uid)> = q.upcoming_items(100).iter().map(|i| (i.track.id.clone(), i.uid)).collect();
        q.set_shuffle(true);
        assert_eq!(played_ids(&q), ["0", "x"]);
        assert_eq!(q.current().unwrap().id, "1");
        let up: Vec<(String, Uid)> = q.upcoming_items(100).iter().map(|i| (i.track.id.clone(), i.uid)).collect();
        assert_eq!(up[0].0, "y");
        assert!(!up.iter().any(|u| u.0 == "x" || u.0 == "0"), "played entries came back: {up:?}");
        let mut sorted = up.clone();
        sorted.sort();
        let mut before = up_before;
        before.sort();
        assert_eq!(sorted, before, "same entries, same uids");
        q.set_shuffle(false);
        assert_eq!(upcoming_ids(&q)[..3], ["y", "2", "3"]);
        assert_eq!(played_ids(&q), ["0", "x"]);
    }

    #[test]
    fn new_context_keeps_unplayed_queued_and_starts_a_fresh_history() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c"]), Some(0), false);
        q.add_to_queue(t("x"));
        q.add_to_queue(t("y"));
        q.add_to_queue(t("z"));
        q.advance(Advance::User);
        let kept: Vec<Uid> = q.upcoming_items(2).iter().map(|i| i.uid).collect();
        q.set_context(None, tracks(&["p", "q", "r"]), Some(1), true);
        assert_eq!(q.current().unwrap().id, "q");
        assert_eq!(q.played_items(10).len(), 0);
        assert_eq!(q.previous().unwrap().id, "q");
        let up = q.upcoming_items(10);
        assert_eq!(up.iter().take(2).map(|i| (i.track.id.as_str(), i.uid)).collect::<Vec<_>>(), [("y", kept[0]), ("z", kept[1])]);
        assert_eq!(up.len(), 4);
    }

    #[test]
    fn a_connect_load_replaces_the_queued_tracks() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b"]), Some(0), false);
        q.add_to_queue(t("x"));
        q.clear_queued();
        q.set_context(album(), tracks(&["c", "d"]), Some(0), false);
        q.add_to_queue(t("theirs"));
        assert_eq!(upcoming_ids(&q), ["theirs", "d"]);
    }

    #[test]
    fn current_queued_track_is_not_carried_into_a_new_context() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a"]), Some(0), false);
        q.add_to_queue(t("x"));
        q.advance(Advance::User);
        q.set_context(album(), tracks(&["b"]), None, false);
        assert_eq!(q.current().unwrap().id, "b");
        assert_eq!(q.upcoming_len(), 0);
    }

    #[test]
    fn autoplay_request_and_append() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c"]), Some(0), false);
        assert!(q.autoplay_request(None).is_none());
        q.advance(Advance::User);
        let req = q.autoplay_request(None).unwrap();
        assert_eq!(req.seed, "spotify:album:alb");
        assert_eq!(req.recent_track_ids, ["a", "b", "c"]);
        assert!(q.append_autoplay(&req.key, vec![t("c"), t("r1"), t("r2")]));
        assert_eq!(q.upcoming(10).iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["c", "r1", "r2"]);
        q.advance(Advance::User);
        assert_eq!(id(q.advance(Advance::User)), Some("r1".into()));
        assert_eq!(q.current_origin(), Some(Origin::Autoplay));
        // Stale key: dropped.
        assert!(!q.append_autoplay(&req.key, vec![t("z")]));
    }

    #[test]
    fn current_context_index_skips_queued_and_autoplay() {
        let mut q = Queue::new();
        assert_eq!(q.current_context_index(), None);
        q.set_context(album(), tracks(&["a", "b", "a"]), Some(2), false);
        assert_eq!(q.current_context_index(), Some(2));
        q.add_to_queue(t("x"));
        q.advance(Advance::User);
        assert_eq!(q.current_context_index(), None, "hand-queued track playing");
        let req = q.autoplay_request(None).unwrap();
        assert!(q.append_autoplay(&req.key, vec![t("r1")]));
        assert_eq!(id(q.advance(Advance::User)), Some("r1".into()));
        assert_eq!(q.current_context_index(), None, "autoplay track playing");
    }

    #[test]
    fn autoplay_exhausted_is_not_asked_again() {
        let mut q = Queue::new();
        q.set_context(None, tracks(&["a"]), Some(0), false);
        let req = q.autoplay_request(None).unwrap();
        assert_eq!(req.seed, "spotify:track:a");
        assert!(q.append_autoplay(&req.key, vec![]));
        assert!(q.autoplay_request(None).is_none());
        q.set_repeat(Repeat::Context);
        assert!(q.autoplay_request(None).is_none());
    }

    #[test]
    fn uids_are_stable_and_distinct() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "a", "b"]), Some(0), false);
        let x = q.add_to_queue(t("x"));
        let up: Vec<Uid> = q.upcoming_items(10).iter().map(|i| i.uid).collect();
        assert_eq!(up[0], x);
        let all: HashSet<Uid> = up.iter().copied().chain(q.current_item().map(|i| i.uid)).collect();
        assert_eq!(all.len(), 4);
        q.advance(Advance::User);
        assert_eq!(q.current_item().unwrap().uid, x);
        assert_eq!(q.current_item().unwrap().origin, Origin::Queued);
        q.advance(Advance::User);
        assert_eq!(q.current_item().unwrap().uid, up[1]);
        let played: Vec<Uid> = q.played_items(10).iter().map(|i| i.uid).collect();
        assert_eq!(played[1], x, "the played queued entry keeps its uid");
        q.previous();
        assert_eq!(q.current_item().unwrap().uid, x);
    }

    #[test]
    fn stubs_fill_and_unavailable_ones_drop() {
        let mut q = Queue::new();
        let mut ts = tracks(&["a", "b", "c", "d"]);
        for t in &mut ts[1..] {
            t.title.clear();
        }
        q.set_context(album(), ts, Some(2), false);
        let cur = q.current_item().unwrap().uid;
        let d_uid = q.upcoming_items(1)[0].uid;
        let by_id: HashMap<String, Track> = [("d".to_string(), t("d"))].into();
        assert_eq!(q.fill_stubs(&by_id), 1);
        // b and c are unavailable; c plays, so it stays.
        assert_eq!(q.drop_stubs(&["b".to_string(), "c".to_string()].into()), 1);
        assert_eq!(q.current_item().unwrap().uid, cur);
        assert_eq!(q.current().unwrap().id, "c");
        let up = q.upcoming_items(5);
        assert_eq!((up[0].track.id.as_str(), up[0].uid, up[0].track.title.as_str()), ("d", d_uid, "d"));
        assert_eq!(q.played_items(5).iter().map(|i| i.track.id.as_str()).collect::<Vec<_>>(), ["a"]);
    }

    #[test]
    fn liked_seed_needs_username() {
        let mut q = Queue::new();
        let liked = Some(ContextInfo::liked());
        q.set_context(liked, tracks(&["a"]), Some(0), false);
        let req = q.autoplay_request(Some("rutger")).unwrap();
        assert_eq!(req.seed, "spotify:user:rutger:collection");
        assert!(q.append_autoplay(&req.key, vec![t("r")]));
    }

    fn items(q: &Queue) -> Vec<(String, Uid, Origin)> {
        q.current_item().into_iter().chain(q.upcoming_items(100)).map(|i| (i.track.id.clone(), i.uid, i.origin)).collect()
    }

    #[test]
    fn serde_roundtrip_keeps_order_uids_and_modes() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c"]), Some(1), true);
        q.advance(Advance::User);
        let req = q.autoplay_request(None).expect("one context track left: autoplay due");
        assert!(q.append_autoplay(&req.key, vec![t("r")]));
        q.set_repeat(Repeat::Track);
        q.add_to_queue(t("q1"));
        q.add_to_queue(t("q2"));
        q.advance(Advance::User);
        assert_eq!(q.current_origin(), Some(Origin::Queued));
        assert!(items(&q).iter().any(|i| i.2 == Origin::Autoplay));
        let json = serde_json::to_string(&q).unwrap();
        let mut back: Queue = serde_json::from_str(&json).unwrap();
        back.validate().unwrap();
        assert_eq!(items(&back), items(&q));
        assert_eq!(back.upcoming_len(), items(&q).len() - 1);
        assert_eq!(id(back.current().cloned()), Some("q1".into()));
        assert_eq!(back.user_queue().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["q2"]);
        assert!(back.shuffle());
        assert_eq!(back.repeat(), Repeat::Track);
        assert_eq!(back.context().map(|c| c.context.key()), q.context().map(|c| c.context.key()));
        // New entries never reuse a restored uid.
        let max = items(&back).iter().map(|i| i.1).max().unwrap();
        assert!(back.add_to_queue(t("q3")) > max);
        // Playback continues the same way.
        assert_eq!(id(back.advance(Advance::User)), id(q.advance(Advance::User)));
    }

    #[test]
    fn validate_rejects_broken_queues() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c"]), Some(0), false);
        q.validate().unwrap();
        let mut bad = q.clone();
        bad.entries[1].uid = bad.entries[0].uid;
        assert!(bad.validate().is_err());
        let mut bad = q.clone();
        bad.pos = Some(3);
        assert!(bad.validate().is_err());
        let mut bad = q.clone();
        bad.entries[2].source = Source::Track(3);
        assert!(bad.validate().is_err());
        let mut bad = q;
        bad.autoplay_from = 4;
        assert!(bad.validate().is_err());
        Queue::new().validate().unwrap();
    }

    fn upcoming_ids(q: &Queue) -> Vec<&str> {
        q.upcoming(100).into_iter().map(|t| t.id.as_str()).collect()
    }

    #[test]
    fn set_queue_reorders_removes_and_adds() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c", "d"]), Some(0), false);
        q.add_to_queue(t("x"));
        // Published: x, b, c, d. The remote drops c, swaps b/d, adds y.
        let (_, n) = q.published();
        let y = RemoteTrack { uri: "spotify:track:y".into(), uid: "remote-uid".into(), provider: "queue".into(), ..Default::default() };
        let next = vec![n[0].clone(), y, n[3].clone(), n[1].clone()];
        assert_eq!(q.set_queue(&next, &[t("y")]), (1, 1));
        assert_eq!(upcoming_ids(&q), ["x", "y", "d", "b"]);
        assert_eq!(q.user_queue().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["x", "y"]);
    }

    #[test]
    fn set_queue_moves_context_tracks_into_the_queue() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c"]), Some(0), false);
        q.add_to_queue(t("x"));
        let (_, n) = q.published();
        let c = RemoteTrack { provider: "queue".into(), ..n[2].clone() };
        assert_eq!(q.set_queue(&[c, n[0].clone(), n[1].clone()], &[]), (0, 0));
        assert_eq!(upcoming_ids(&q), ["c", "x", "b"]);
        assert_eq!(q.user_queue().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["c", "x"]);
        assert_eq!(q.published().1[0].uid, n[2].uid);
        q.validate().unwrap();
    }

    #[test]
    fn upcoming_tracks_move_within_and_between_sections() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c", "d"]), Some(0), false);
        q.add_to_queue(t("x"));
        let key = q.autoplay_key().unwrap();
        assert!(q.append_autoplay(&key, tracks(&["r", "s"])));
        assert_eq!(upcoming_ids(&q), ["x", "b", "c", "d", "r", "s"]);

        assert_eq!(q.move_upcoming(3, 1, Origin::Context), Some(Origin::Context));
        assert_eq!(upcoming_ids(&q), ["x", "d", "b", "c", "r", "s"]);
        // Out of the queue: a context track from now on.
        assert_eq!(q.move_upcoming(0, 1, Origin::Context), Some(Origin::Context));
        assert_eq!(upcoming_ids(&q), ["d", "x", "b", "c", "r", "s"]);
        assert_eq!(q.user_queue().count(), 0);
        assert_eq!(q.upcoming_items(9).iter().map(|i| i.origin).filter(|&o| o == Origin::Autoplay).count(), 2);
        // Into the queue, uid unchanged.
        let uid = q.upcoming_items(9)[4].uid;
        assert_eq!(q.move_upcoming(4, 0, Origin::Queued), Some(Origin::Queued));
        assert_eq!(q.upcoming_items(9)[0].uid, uid);
        assert_eq!(q.user_queue().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["r"]);
        // Behind autoplay: autoplay.
        assert_eq!(q.move_upcoming(0, 5, Origin::Queued), Some(Origin::Autoplay));
        assert_eq!(upcoming_ids(&q), ["d", "x", "b", "c", "s", "r"]);
        q.validate().unwrap();
        assert_eq!(q.move_upcoming(6, 0, Origin::Queued), None);
        assert_eq!(id(q.current().cloned()).as_deref(), Some("a"));
        for want in ["d", "x", "b", "c", "s", "r"] {
            assert_eq!(id(q.advance(Advance::EndOfTrack)).as_deref(), Some(want));
        }
    }

    #[test]
    fn move_step_walks_a_track_through_the_queue() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c"]), Some(0), false);
        q.add_to_queue(t("x"));
        let at = q.upcoming_index(Upcoming::Context(1)).unwrap();
        assert_eq!(at, 2);
        assert_eq!(q.move_step(at, false), Some(1));
        assert_eq!(upcoming_ids(&q), ["x", "c", "b"]);
        assert_eq!(q.move_step(1, false), Some(1));
        assert_eq!(q.upcoming_index(Upcoming::Queued(1)), Some(1));
        assert_eq!(q.move_step(1, false), Some(0));
        assert_eq!(upcoming_ids(&q), ["c", "x", "b"]);
        assert_eq!(q.move_step(0, false), None);
        q.validate().unwrap();
    }

    #[test]
    fn set_queue_removes_the_end_of_a_full_window_while_adding() {
        let ids: Vec<String> = (0..MAX_NEXT + 4).map(|i| i.to_string()).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut q = Queue::new();
        q.set_context(album(), tracks(&refs), Some(0), false);
        let (_, mut next) = q.published();
        next.pop();
        next.insert(0, RemoteTrack { uri: "spotify:track:y".into(), uid: "theirs".into(), ..Default::default() });
        assert_eq!(q.set_queue(&next, &[t("y")]), (1, 1));
        let up = upcoming_ids(&q);
        assert_eq!((up[0], up.len()), ("y", MAX_NEXT + 3));
        assert!(!up.contains(&MAX_NEXT.to_string().as_str()));
        assert_eq!(up.last().copied(), Some((MAX_NEXT + 3).to_string().as_str()));
    }

    #[test]
    fn finds_upcoming_by_uid_then_uri() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c", "b"]), Some(0), false);
        q.add_to_queue(t("x"));
        let (_, next) = q.published();
        let by_uri = |id: &str| RemoteTrack { uri: format!("spotify:track:{id}"), ..Default::default() };
        assert_eq!(q.find_upcoming(&next[3]), Some(Upcoming::Context(2)));
        assert_eq!(q.find_upcoming(&by_uri("b")), Some(Upcoming::Context(0)));
        assert_eq!(q.find_upcoming(&by_uri("x")), Some(Upcoming::Queued(0)));
        assert_eq!(q.find_upcoming(&by_uri("zz")), None);
    }

    #[test]
    fn published_uids_follow_the_entries() {
        let mut q = Queue::new();
        q.set_context(album(), tracks(&["a", "b", "c"]), Some(0), false);
        q.add_to_queue(t("x"));
        let (_, next) = q.published();
        assert_eq!(next.iter().map(|t| t.provider.as_str()).collect::<Vec<_>>(), ["queue", "context", "context"]);
        q.advance(Advance::User);
        q.advance(Advance::User);
        assert_eq!(q.current_item().unwrap().remote_track().uid, next[1].uid);
        let (prev, _) = q.published();
        assert_eq!(prev.iter().map(|t| t.provider.as_str()).collect::<Vec<_>>(), ["context", "queue"]);
        assert_eq!(prev[1].uid, next[0].uid);
    }

    #[test]
    fn published_history_is_the_last_max_prev_entries() {
        let ids: Vec<String> = (0..MAX_PREV + 5).map(|i| i.to_string()).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut q = Queue::new();
        q.set_context(album(), tracks(&refs), Some(MAX_PREV + 4), false);
        let (prev, _) = q.published();
        assert_eq!((prev.len(), prev[0].uri.as_str()), (MAX_PREV, "spotify:track:4"));
    }

    #[test]
    fn uid_strings() {
        assert_eq!(parse_uid(&uid_str(0xabc)), Some(0xabc));
        assert_eq!(parse_uid("not-a-uid"), None);
    }

    #[test]
    fn reads_queues_the_tui_saved_before() {
        let json = r#"{"context":{"context":{"kind":"album","id":"alb"},"title":"A","subtitle":"","image_url":null},
            "tracks":[{"id":"a","title":"a","artists":"","album":"","album_id":"alb","image_url":null,"duration_ms":1000,"artist_refs":[]}],
            "uids":[7],"autoplay_from":1,"order":[0],"pos":0,"user":[],"playing_queued":null,"shuffle":false,"repeat":"Context",
            "autoplay_exhausted":null,"last_uid":7}"#;
        let q: Queue = serde_json::from_str(json).unwrap();
        q.validate().unwrap();
        assert_eq!(q.current().unwrap().album_id.as_deref(), Some("alb"));
        assert_eq!(q.repeat(), Repeat::Context);
    }

    fn old_track(id: &str) -> String {
        format!(r#"{{"id":"{id}","title":"{id}","artists":"","album":"","album_id":"alb","image_url":null,"duration_ms":1000,"artist_refs":[]}}"#)
    }

    #[test]
    fn migrates_old_queues_with_a_playing_queued_track() {
        let json = format!(
            r#"{{"context":null,"tracks":[{},{},{}],"uids":[1,2,3],"autoplay_from":3,"order":[2,0,1],"pos":1,
            "user":[{{"uid":9,"track":{}}}],"playing_queued":{{"uid":8,"track":{}}},"shuffle":true,"repeat":"Off",
            "autoplay_exhausted":null,"last_uid":9}}"#,
            old_track("a"),
            old_track("b"),
            old_track("c"),
            old_track("y"),
            old_track("x")
        );
        let mut q: Queue = serde_json::from_str(&json).unwrap();
        q.validate().unwrap();
        assert_eq!((q.current_item().unwrap().track.id.as_str(), q.current_item().unwrap().uid), ("x", 8));
        assert_eq!(played_ids(&q), ["c", "a"]);
        assert_eq!(q.upcoming_items(10).iter().map(|i| (i.track.id.as_str(), i.uid)).collect::<Vec<_>>(), [("y", 9), ("b", 2)]);
        assert_eq!(q.user_queue().count(), 1);
        assert!(q.add_to_queue(t("z")) > 9);
        assert_eq!(id(q.previous()), Some("a".into()));
        assert_eq!(q.current_context_index(), Some(0));
    }
}

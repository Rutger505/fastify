//! Stateless queue decisions, over whatever play order the client has.

use std::collections::HashSet;

use rand::Rng;
use rand::seq::{IndexedRandom, SliceRandom};
use serde::{Deserialize, Serialize};

use crate::connect::{MAX_NEXT, RemoteTrack};

/// Autoplay is fetched when at most this many tracks are left.
pub const AUTOPLAY_WHEN_LEFT: u32 = 1;

#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Repeat {
    #[default]
    Off,
    Context,
    Track,
}

impl Repeat {
    pub fn cycle(self) -> Self {
        match self {
            Repeat::Off => Repeat::Context,
            Repeat::Context => Repeat::Track,
            Repeat::Track => Repeat::Off,
        }
    }
}

/// Where a queue entry comes from.
#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Origin {
    Context,
    /// Hand-queued.
    Queued,
    Autoplay,
}

impl Origin {
    /// Order of the sections in the upcoming list.
    fn section(self) -> u8 {
        match self {
            Origin::Queued => 0,
            Origin::Context => 1,
            Origin::Autoplay => 2,
        }
    }

    /// [RemoteTrack] provider.
    pub fn provider(self) -> &'static str {
        match self {
            Origin::Context => "context",
            Origin::Queued => "queue",
            Origin::Autoplay => "autoplay",
        }
    }

    /// Anything unknown counts as context.
    pub fn of_provider(provider: &str) -> Self {
        [Origin::Queued, Origin::Autoplay].into_iter().find(|o| o.provider() == provider).unwrap_or(Origin::Context)
    }
}

#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct AutoplayRequest {
    /// Context uri, or `spotify:track:<last>` without one.
    pub seed: String,
    /// Track ids in play order (sent as "recently played", never returned).
    pub recent_track_ids: Vec<String>,
    /// Identifies the queue this was asked for: remember it when Spotify has nothing.
    pub key: String,
}

/// Uid + track of one upcoming entry, in play order.
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct UpcomingEntry {
    pub uid: String,
    pub track_id: String,
}

/// A SetQueue entry we don't have yet.
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct QueueAddition {
    /// Index into the request's `next` (provider, added_by, metadata).
    pub next_index: u32,
    /// Index into the request's `added` (track metadata).
    pub added_index: u32,
    /// The sender's uid, or a fresh one.
    pub uid: String,
}

/// How to get from the current upcoming list to the one another device asked for: insert `add`,
/// then drop `remove`, then bring the rest in `order`. Entries in none of them stay where they are.
#[derive(uniffi::Record, Debug, Clone, PartialEq, Eq)]
pub struct SetQueuePlan {
    pub add: Vec<QueueAddition>,
    pub remove: Vec<String>,
    pub order: Vec<String>,
}

/// Play order when shuffling: what played, the current track, the unplayed hand-queued ones in
/// the order they were added, the context, autoplay recommendations last. `reshuffle`: new random
/// order for the context and autoplay items after the current track; what played stays as it is.
/// `origins` by item index, `order` = item indices in the order the listener goes through them
/// (turning shuffle on: the order before shuffling). `current` missing from `order`: nothing
/// played yet, everything else counts as upcoming. None: `order` is right already.
#[uniffi::export]
pub fn shuffled_order(origins: Vec<Origin>, order: Vec<u32>, current: u32, reshuffle: bool) -> Option<Vec<u32>> {
    let n = origins.len() as u32;
    if n < 2 || current >= n {
        return None;
    }
    let origin = |i: u32| origins[i as usize];
    let (head, rest): (Vec<u32>, Vec<u32>) = match order.iter().position(|&i| i == current) {
        Some(p) => (order[..=p].to_vec(), order[p + 1..].to_vec()),
        None => (vec![current], (0..n).filter(|&i| i != current).collect()),
    };
    let in_head: HashSet<u32> = head.iter().copied().collect();
    let queued = (0..n).filter(|&i| origin(i) == Origin::Queued && !in_head.contains(&i));
    let mut rest: Vec<u32> = rest.into_iter().filter(|&i| origin(i) != Origin::Queued).collect();
    if reshuffle {
        let (mut context, mut autoplay): (Vec<u32>, Vec<u32>) = rest.into_iter().partition(|&i| origin(i) != Origin::Autoplay);
        let mut rng = rand::rng();
        context.shuffle(&mut rng);
        autoplay.shuffle(&mut rng);
        rest = context.into_iter().chain(autoplay).collect();
    }
    let wanted: Vec<u32> = head.into_iter().chain(queued).chain(rest).collect();
    (wanted != order && wanted.len() == origins.len()).then_some(wanted)
}

/// Hand-queued items that stay when a new context starts locally: the unplayed ones, after
/// `current` in `play_order` (the current one itself not), in play order. `current` None: nothing
/// plays, every queued item is unplayed. A Connect load from another device replaces them instead.
#[uniffi::export]
pub fn queued_to_carry(origins: Vec<Origin>, play_order: Vec<u32>, current: Option<u32>) -> Vec<u32> {
    let from = match current {
        Some(c) => match play_order.iter().position(|&i| i == c) {
            Some(p) => p + 1,
            None => play_order.len(),
        },
        None => 0,
    };
    play_order[from..].iter().copied().filter(|&i| origins.get(i as usize) == Some(&Origin::Queued)).collect()
}

/// The next round with repeat context, as positions in the context's tracks: all of them, no
/// hand-queued or autoplay ones; shuffled, or in context order. History continues before it.
#[uniffi::export]
pub fn repeat_round_order(context_len: u32, shuffle: bool) -> Vec<u32> {
    repeat_round_with(context_len, shuffle, &mut rand::rng())
}

/// [`repeat_round_order`] with a given random source: a seeded one decides a round in advance
/// (gapless preload of its first track).
pub(super) fn repeat_round_with(context_len: u32, shuffle: bool, rng: &mut impl Rng) -> Vec<u32> {
    let mut round: Vec<u32> = (0..context_len).collect();
    if shuffle {
        round.shuffle(rng);
    }
    round
}

/// Played items kept for "previous" and Connect's prev_tracks.
pub const MAX_HISTORY: u32 = 100;

/// How many of the oldest played items to drop, with `history_len` items before the current one.
#[uniffi::export]
pub fn history_overflow(history_len: u32) -> u32 {
    history_len.saturating_sub(MAX_HISTORY)
}

/// Playback stops after this many transient errors in a row.
pub const MAX_TRANSIENT_ERRORS: u32 = 3;

#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackErrorKind {
    /// The track can't play at all (no file, not available in the country, ...).
    Unavailable,
    /// Might work on a retry (network, CDN, timeout).
    Transient,
}

#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorAction {
    Skip,
    Stop,
}

#[derive(uniffi::Record, Debug, Clone, Copy, PartialEq, Eq)]
pub struct ErrorDecision {
    pub action: ErrorAction,
    /// Transient errors in a row, this one included: pass it to the next call, 0 once a track plays.
    pub transient_in_row: u32,
}

/// What to do when the current track fails. Unavailable ones are always skipped (and leave the
/// count alone); playback stops at [`MAX_TRANSIENT_ERRORS`] transient errors in a row.
/// `transient_in_row`: the count before this error.
#[uniffi::export]
pub fn playback_error(kind: PlaybackErrorKind, transient_in_row: u32) -> ErrorDecision {
    let decision = match kind {
        PlaybackErrorKind::Unavailable => ErrorDecision { action: ErrorAction::Skip, transient_in_row },
        PlaybackErrorKind::Transient => {
            let n = transient_in_row + 1;
            ErrorDecision { action: if n >= MAX_TRANSIENT_ERRORS { ErrorAction::Stop } else { ErrorAction::Skip }, transient_in_row: n }
        }
    };
    log::debug!("playback error {kind:?} ({transient_in_row} transient before) -> {:?}", decision.action);
    decision
}

/// Where a failed track is skipped to.
#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorSkip {
    /// The track `steps` back in the play order.
    Back { steps: u32 },
    Next,
}

/// Skips follow the user's direction: a track reached with previous is skipped backwards, past
/// the known-unplayable ones without trying them. Nothing playable back there: forward again, to
/// where they came from. `earlier_unplayable`: per track before the failed one in play order,
/// nearest first, whether it's known unplayable.
#[uniffi::export]
pub fn error_skip(reached_by_previous: bool, earlier_unplayable: Vec<bool>) -> ErrorSkip {
    let skip = if !reached_by_previous {
        ErrorSkip::Next
    } else {
        match earlier_unplayable.iter().position(|&unplayable| !unplayable) {
            Some(i) => ErrorSkip::Back { steps: i as u32 + 1 },
            None => ErrorSkip::Next,
        }
    };
    log::debug!("error skip (previous: {reached_by_previous}, {} earlier) -> {skip:?}", earlier_unplayable.len());
    skip
}

/// Item index for a newly hand-queued track: after the current one and the ones queued before it.
/// `following`: origins of the items after `current`, at least up to the first that isn't queued.
#[uniffi::export]
pub fn queued_insert_index(current: u32, following: Vec<Origin>) -> u32 {
    current + 1 + following.iter().take_while(|o| **o == Origin::Queued).count() as u32
}

/// Where a play/load starts: `start` clamped, or with -1 the top: the first track, or a random one
/// when shuffling (one with metadata if any: a big Connect load is mostly stubs at first).
/// `has_metadata` per track.
#[uniffi::export]
pub fn start_index(start: i32, shuffle: bool, has_metadata: Vec<bool>) -> u32 {
    let n = has_metadata.len() as u32;
    if n == 0 {
        return 0;
    }
    if start >= 0 {
        return (start as u32).min(n - 1);
    }
    if !shuffle {
        return 0;
    }
    let mut rng = rand::rng();
    let full: Vec<u32> = (0..n).filter(|&i| has_metadata[i as usize]).collect();
    full.choose(&mut rng).copied().unwrap_or_else(|| rng.random_range(0..n))
}

/// Autoplay, when due: repeat off, at most [`AUTOPLAY_WHEN_LEFT`] tracks after `position` in
/// `play_order` (track ids), and not `exhausted_key` (the request that returned nothing). Without a
/// context the last track seeds it.
#[uniffi::export]
pub fn autoplay_request(
    context_uri: Option<String>,
    repeat: Repeat,
    play_order: Vec<String>,
    position: u32,
    exhausted_key: Option<String>,
) -> Option<AutoplayRequest> {
    if !autoplay_due(repeat, play_order.len() as u32, position) {
        return None;
    }
    let seed = autoplay_seed(context_uri, &play_order)?;
    let key = autoplay_key(&seed, play_order.len());
    (exhausted_key.as_ref() != Some(&key)).then_some(AutoplayRequest { seed, recent_track_ids: play_order, key })
}

/// Cheap check before collecting the ids for [`autoplay_request`]. `len`: the play order's.
#[uniffi::export]
pub fn autoplay_due(repeat: Repeat, len: u32, position: u32) -> bool {
    repeat == Repeat::Off && position < len && len - 1 - position <= AUTOPLAY_WHEN_LEFT
}

pub(super) fn autoplay_seed(context_uri: Option<String>, play_order: &[String]) -> Option<String> {
    context_uri.or_else(|| play_order.last().map(|id| format!("spotify:track:{id}")))
}

/// Changes when the queue does.
pub(super) fn autoplay_key(base: &str, len: usize) -> String {
    format!("{base}|{len}")
}

/// Spotify's flags onto ours (repeat track = context + track flag); None keeps a flag. None when
/// the request changes neither.
#[uniffi::export]
pub fn repeat_from_flags(current: Repeat, context: Option<bool>, track: Option<bool>) -> Option<Repeat> {
    if context.is_none() && track.is_none() {
        return None;
    }
    let context = context.unwrap_or(current != Repeat::Off);
    let track = track.unwrap_or(current == Repeat::Track);
    Some(if track {
        Repeat::Track
    } else if context {
        Repeat::Context
    } else {
        Repeat::Off
    })
}

/// The entry of `upcoming` (play order) a remote wants to skip to: by uid, else the first with
/// its uri.
#[uniffi::export]
pub fn skip_target(upcoming: Vec<UpcomingEntry>, track: RemoteTrack) -> Option<u32> {
    let id = track_id(&track.uri);
    upcoming
        .iter()
        .position(|e| !track.uid.is_empty() && e.uid == track.uid)
        .or_else(|| upcoming.iter().position(|e| e.track_id == id))
        .map(|i| i as u32)
}

/// Another device edited the upcoming list it saw: the published window, the first [`MAX_NEXT`] of
/// `upcoming_uids` (play order). Window entries missing from `next` go, ones we never published
/// come in when `added_ids` has their metadata (Jam guests queue this way), the rest is skipped.
#[uniffi::export]
pub fn plan_set_queue(upcoming_uids: Vec<String>, next: Vec<RemoteTrack>, added_ids: Vec<String>) -> SetQueuePlan {
    let known: HashSet<&str> = upcoming_uids.iter().map(String::as_str).collect();
    let mut add = Vec::new();
    let mut order = Vec::with_capacity(next.len());
    for (i, t) in next.iter().enumerate() {
        if known.contains(t.uid.as_str()) {
            order.push(t.uid.clone());
        } else if let Some(added) = added_ids.iter().position(|id| id == track_id(&t.uri)) {
            let uid = if t.uid.is_empty() { format!("fy{:x}", rand::rng().random::<u64>()) } else { t.uid.clone() };
            log::debug!("connect: set_queue adds {} ({}{}{})", t.uri, t.provider, if t.added_by.is_empty() { "" } else { ", added by " }, t.added_by);
            add.push(QueueAddition { next_index: i as u32, added_index: added as u32, uid: uid.clone() });
            order.push(uid);
        } else {
            log::debug!("connect: set_queue entry {} ({}) unknown and without metadata, skipped", t.uri, t.uid);
        }
    }
    let keep: HashSet<&str> = order.iter().map(String::as_str).collect();
    let remove = upcoming_uids.iter().take(MAX_NEXT).filter(|u| !keep.contains(u.as_str())).cloned().collect();
    SetQueuePlan { add, remove, order }
}

/// The upcoming entry `from` moves to `to` (its index afterwards), into the section `wanted`: the
/// origin it gets there. Sections stay in order (hand-queued, context, autoplay), so a `wanted`
/// that doesn't fit between its new neighbours becomes the nearest that does. None: no such entry.
#[uniffi::export]
pub fn moved_origin(upcoming: Vec<Origin>, from: u32, to: u32, wanted: Origin) -> Option<Origin> {
    let (from, to) = (from as usize, to as usize);
    if from >= upcoming.len() || to >= upcoming.len() {
        return None;
    }
    let mut rest = upcoming;
    rest.remove(from);
    let before = to.checked_sub(1).map(|i| rest[i]);
    let after = rest.get(to).copied();
    Some(match (before, after) {
        (Some(b), _) if wanted.section() < b.section() => b,
        (_, Some(a)) if wanted.section() > a.section() => a,
        _ => wanted,
    })
}

/// One step up or down for keyboard reordering: where the upcoming entry `from` goes, as `to` and
/// `wanted` for [`moved_origin`]. Past its neighbour, or only across the queue's header when that
/// is what's in between. None: nowhere to go.
pub fn move_step(upcoming: &[Origin], from: usize, down: bool) -> Option<(usize, Origin)> {
    let me = *upcoming.get(from)?;
    let to = if down { Some(from + 1) } else { from.checked_sub(1) };
    match to.and_then(|to| Some((to, *upcoming.get(to)?))) {
        Some((_, next)) if (next == Origin::Queued) != (me == Origin::Queued) => Some((from, next)),
        Some(step) => Some(step),
        None if down || me == Origin::Queued => None,
        None => Some((from, Origin::Queued)),
    }
}

/// What the playing track does when its trim changes under it ([`live_trim_action`]).
#[derive(uniffi::Enum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveTrimAction {
    /// Keep playing at the same spot in the track: this position in the new clip.
    Seek { clip_position_ms: u64 },
    /// The spot is before the new start: play from the start of the clip.
    JumpToStart,
    /// The spot is at or past the new end: on to the next track.
    SkipNext,
}

/// New trim on the playing track: where it continues, keeping its absolute position in the track.
/// `track_position_ms`: position in the full track; `end_ms` None = the track's end.
#[uniffi::export]
pub fn live_trim_action(track_position_ms: u64, start_ms: u64, end_ms: Option<u64>) -> LiveTrimAction {
    let action = match end_ms {
        Some(end) if track_position_ms >= end => LiveTrimAction::SkipNext,
        _ if track_position_ms < start_ms => LiveTrimAction::JumpToStart,
        _ => LiveTrimAction::Seek { clip_position_ms: track_position_ms - start_ms },
    };
    log::debug!("live trim at {track_position_ms}ms, clip {start_ms}..{end_ms:?} -> {action:?}");
    action
}

const TRACK_PREFIX: &str = "spotify:track:";

pub fn track_id(uri: &str) -> &str {
    uri.strip_prefix(TRACK_PREFIX).unwrap_or(uri)
}

/// `spotify:track:<id>` from a bare id or a uri, also with the prefix repeated. None unless the
/// id is 22 base62 chars: Spotify rejects anything else, and a malformed uri left in the cluster
/// makes it reject every later player registration (fastify#24).
pub fn track_uri(id_or_uri: &str) -> Option<String> {
    let mut id = id_or_uri.trim();
    while let Some(rest) = id.strip_prefix(TRACK_PREFIX) {
        id = rest;
    }
    (id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric())).then(|| format!("{TRACK_PREFIX}{id}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use Origin::{Autoplay as A, Context as C, Queued as Q};

    fn remote(id: &str, uid: &str) -> RemoteTrack {
        RemoteTrack { uri: format!("spotify:track:{id}"), uid: uid.into(), provider: "queue".into(), ..Default::default() }
    }

    #[test]
    fn track_uri_normalises_or_rejects() {
        let id = "4uLU6hMCjMI75M1A2tKUQC";
        let uri = format!("spotify:track:{id}");
        assert_eq!(track_uri(id).as_deref(), Some(uri.as_str()));
        assert_eq!(track_uri(&uri).as_deref(), Some(uri.as_str()));
        assert_eq!(track_uri(&format!("spotify:track:{uri}")).as_deref(), Some(uri.as_str()));
        assert_eq!(track_uri("spotify:track:abc"), None);
        assert_eq!(track_uri("4uLU6hMCjMI75M1A2tKU-C"), None);
        assert_eq!(track_uri("spotify:episode:4uLU6hMCjMI75M1A2tKUQC"), None);
        assert_eq!(track_uri(""), None);
    }

    fn strings(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn error_skip_goes_forward_unless_reached_by_previous() {
        assert_eq!(error_skip(false, vec![false, false]), ErrorSkip::Next);
        assert_eq!(error_skip(false, vec![]), ErrorSkip::Next);
    }

    #[test]
    fn error_skip_after_previous_goes_back_past_known_unplayable_tracks() {
        assert_eq!(error_skip(true, vec![false]), ErrorSkip::Back { steps: 1 });
        assert_eq!(error_skip(true, vec![true, true, false, false]), ErrorSkip::Back { steps: 3 });
    }

    #[test]
    fn error_skip_after_previous_without_anything_playable_back_goes_forward() {
        assert_eq!(error_skip(true, vec![]), ErrorSkip::Next);
        assert_eq!(error_skip(true, vec![true, true]), ErrorSkip::Next);
    }

    #[test]
    fn queued_tracks_go_right_after_the_current_one_without_reshuffling() {
        // Playing 3 in the order 1 3 0 2; 4 and 5 were just queued and landed at the end.
        assert_eq!(shuffled_order(vec![C, C, C, C, Q, Q], vec![1, 3, 0, 2, 4, 5], 3, false), Some(vec![1, 3, 4, 5, 0, 2]));
        assert_eq!(shuffled_order(vec![C, C, C, C, Q, Q], vec![1, 3, 4, 5, 0, 2], 3, false), None);
    }

    #[test]
    fn reshuffle_keeps_current_first_and_autoplay_last() {
        for _ in 0..20 {
            let order = shuffled_order(vec![C, C, C, C, Q, A, A], vec![2, 0, 1, 3, 4, 5, 6], 2, true).unwrap();
            assert_eq!(order[..2], [2, 4]);
            let mut context = order[2..5].to_vec();
            let mut autoplay = order[5..].to_vec();
            context.sort();
            autoplay.sort();
            assert_eq!((context, autoplay), (vec![0, 1, 3], vec![5, 6]));
        }
    }

    #[test]
    fn reshuffle_never_pulls_played_queued_items_forward() {
        // Played 0, queued 4, 1; playing 2; queued 5 unplayed.
        for _ in 0..20 {
            let before = vec![0, 4, 1, 2, 5, 3, 6];
            let order = shuffled_order(vec![C, C, C, C, Q, Q, C], before.clone(), 2, true).unwrap_or(before);
            assert_eq!(order[..5], [0, 4, 1, 2, 5]);
            let mut rest = order[5..].to_vec();
            rest.sort();
            assert_eq!(rest, [3, 6]);
        }
    }

    #[test]
    fn reshuffle_without_history_takes_everything_but_the_current_one() {
        let order = shuffled_order(vec![C, Q, C, C], vec![], 2, true).unwrap();
        assert_eq!(order[..2], [2, 1]);
    }

    #[test]
    fn unplayed_queued_items_carry_into_a_new_context() {
        let origins = vec![C, Q, C, Q, Q, C];
        assert_eq!(queued_to_carry(origins.clone(), vec![0, 1, 2, 3, 4, 5], Some(3)), [4]);
        assert_eq!(queued_to_carry(origins.clone(), vec![0, 3, 4, 1, 2, 5], Some(0)), [3, 4, 1]);
        assert_eq!(queued_to_carry(origins.clone(), vec![0, 1, 2, 3, 4, 5], None), [1, 3, 4]);
        assert_eq!(queued_to_carry(origins, vec![0, 1], Some(9)), Vec::<u32>::new());
    }

    #[test]
    fn repeat_round_holds_every_context_track_once() {
        assert_eq!(repeat_round_order(4, false), [0, 1, 2, 3]);
        let mut round = repeat_round_order(30, true);
        assert_ne!(round, (0..30).collect::<Vec<_>>(), "30 tracks in context order by chance");
        round.sort();
        assert_eq!(round, (0..30).collect::<Vec<_>>());
        assert!(repeat_round_order(0, true).is_empty());
    }

    #[test]
    fn history_keeps_the_last_hundred() {
        assert_eq!(history_overflow(0), 0);
        assert_eq!(history_overflow(MAX_HISTORY), 0);
        assert_eq!(history_overflow(MAX_HISTORY + 7), 7);
    }

    #[test]
    fn unavailable_tracks_skip_transient_errors_stop_at_three() {
        use ErrorAction::{Skip, Stop};
        use PlaybackErrorKind::{Transient, Unavailable};
        let d = |kind, n| {
            let d = playback_error(kind, n);
            (d.action, d.transient_in_row)
        };
        assert_eq!(d(Unavailable, 0), (Skip, 0));
        assert_eq!(d(Unavailable, 2), (Skip, 2));
        assert_eq!(d(Transient, 0), (Skip, 1));
        assert_eq!(d(Transient, 1), (Skip, 2));
        assert_eq!(d(Transient, 2), (Stop, 3));
    }

    #[test]
    fn degenerate_timelines_stay_as_they_are() {
        assert_eq!(shuffled_order(vec![], vec![], 0, true), None);
        assert_eq!(shuffled_order(vec![C], vec![0], 0, true), None);
        assert_eq!(shuffled_order(vec![C, C], vec![0, 1], 7, true), None);
    }

    #[test]
    fn queued_insert_goes_after_earlier_queued() {
        assert_eq!(queued_insert_index(4, vec![]), 5);
        assert_eq!(queued_insert_index(4, vec![Q, Q, C, Q]), 7);
    }

    #[test]
    fn start_avoids_stubs_when_shuffling() {
        let meta = vec![false, true, false];
        assert_eq!(start_index(2, true, meta.clone()), 2);
        assert_eq!(start_index(9, false, meta.clone()), 2);
        assert_eq!(start_index(-1, false, meta.clone()), 0);
        for _ in 0..20 {
            assert_eq!(start_index(-1, true, meta.clone()), 1);
        }
        assert!(start_index(-1, true, vec![false, false]) < 2);
        assert_eq!(start_index(-1, true, vec![]), 0);
    }

    #[test]
    fn autoplay_is_due_near_the_end_only() {
        let order = || strings(&["a", "b", "c"]);
        let ctx = || Some("spotify:album:x".to_string());
        assert_eq!(autoplay_request(ctx(), Repeat::Off, order(), 0, None), None);
        let r = autoplay_request(ctx(), Repeat::Off, order(), 1, None).unwrap();
        assert_eq!((r.seed.as_str(), &r.recent_track_ids), ("spotify:album:x", &order()));
        assert_eq!(autoplay_request(ctx(), Repeat::Off, order(), 2, Some(r.key)), None);
        assert_eq!(autoplay_request(ctx(), Repeat::Context, order(), 2, None), None);
        assert_eq!(autoplay_request(None, Repeat::Off, order(), 2, None).unwrap().seed, "spotify:track:c");
        assert_eq!(autoplay_request(None, Repeat::Off, vec![], 0, None), None);
    }

    #[test]
    fn repeat_flags() {
        assert_eq!(repeat_from_flags(Repeat::Off, None, None), None);
        assert_eq!(repeat_from_flags(Repeat::Off, Some(true), None), Some(Repeat::Context));
        assert_eq!(repeat_from_flags(Repeat::Context, None, Some(true)), Some(Repeat::Track));
        assert_eq!(repeat_from_flags(Repeat::Track, None, Some(false)), Some(Repeat::Context));
        assert_eq!(repeat_from_flags(Repeat::Track, Some(false), Some(false)), Some(Repeat::Off));
    }

    #[test]
    fn skip_target_by_uid_then_uri() {
        let up: Vec<UpcomingEntry> =
            [("1", "b"), ("2", "c"), ("3", "b")].map(|(u, t)| UpcomingEntry { uid: u.into(), track_id: t.into() }).into();
        assert_eq!(skip_target(up.clone(), remote("b", "3")), Some(2));
        assert_eq!(skip_target(up.clone(), remote("b", "gone")), Some(0));
        assert_eq!(skip_target(up.clone(), remote("b", "")), Some(0));
        assert_eq!(skip_target(up, remote("z", "9")), None);
    }

    #[test]
    fn moved_tracks_take_the_section_they_land_in() {
        let up = || vec![Q, Q, C, C, A];
        assert_eq!(moved_origin(up(), 3, 0, C), Some(Q), "above hand-queued ones");
        assert_eq!(moved_origin(up(), 3, 2, C), Some(C));
        assert_eq!(moved_origin(up(), 3, 2, Q), Some(Q), "end of the queue or top of the context: as asked");
        assert_eq!(moved_origin(up(), 0, 3, Q), Some(C));
        assert_eq!(moved_origin(up(), 0, 4, C), Some(A));
        assert_eq!(moved_origin(up(), 4, 0, A), Some(Q));
        assert_eq!(moved_origin(vec![C], 0, 0, C), Some(C));
        assert_eq!(moved_origin(up(), 5, 0, C), None);
        assert_eq!(moved_origin(up(), 0, 5, C), None);
    }

    #[test]
    fn steps_cross_the_queue_header_before_the_next_track() {
        let up = [Q, Q, C, C, A];
        assert_eq!(move_step(&up, 0, true), Some((1, Q)));
        assert_eq!(move_step(&up, 1, true), Some((1, C)), "out of the queue, same place");
        assert_eq!(move_step(&up, 2, false), Some((2, Q)), "into the queue, same place");
        assert_eq!(move_step(&up, 3, false), Some((2, C)));
        assert_eq!(move_step(&up, 3, true), Some((4, A)));
        assert_eq!(move_step(&up, 4, false), Some((3, C)));
        assert_eq!(move_step(&up, 0, false), None);
        assert_eq!(move_step(&up, 4, true), None);
        assert_eq!(move_step(&[C, C], 0, false), Some((0, Q)), "above everything = next in the queue");
        assert_eq!(move_step(&[Q], 0, true), None);
        assert_eq!(move_step(&[], 0, true), None);
    }

    #[test]
    fn set_queue_plan_adds_removes_and_orders() {
        let next = vec![remote("x", "1"), remote("y", "theirs"), remote("d", "4"), remote("nometa", "?"), remote("b", "2")];
        let plan = plan_set_queue(strings(&["1", "2", "3", "4"]), next, strings(&["y"]));
        assert_eq!(plan.add, [QueueAddition { next_index: 1, added_index: 0, uid: "theirs".into() }]);
        assert_eq!(plan.remove, ["3"]);
        assert_eq!(plan.order, ["1", "theirs", "4", "2"]);
    }

    #[test]
    fn set_queue_keeps_entries_past_the_published_window() {
        let uids: Vec<String> = (0..MAX_NEXT + 5).map(|i| i.to_string()).collect();
        let plan = plan_set_queue(uids, vec![remote("y", "")], strings(&["y"]));
        assert_eq!(plan.remove.len(), MAX_NEXT);
        assert_eq!(plan.order, [plan.add[0].uid.clone()]);
        assert!(plan.order[0].starts_with("fy"));
    }

    #[test]
    fn live_trim_keeps_the_absolute_position_inside_the_clip() {
        assert_eq!(live_trim_action(60_000, 20_000, Some(90_000)), LiveTrimAction::Seek { clip_position_ms: 40_000 });
        assert_eq!(live_trim_action(60_000, 0, None), LiveTrimAction::Seek { clip_position_ms: 60_000 });
        assert_eq!(live_trim_action(20_000, 20_000, None), LiveTrimAction::Seek { clip_position_ms: 0 });
    }

    #[test]
    fn live_trim_before_the_start_jumps_to_it_and_past_the_end_skips() {
        assert_eq!(live_trim_action(10_000, 20_000, Some(90_000)), LiveTrimAction::JumpToStart);
        assert_eq!(live_trim_action(10_000, 20_000, None), LiveTrimAction::JumpToStart);
        assert_eq!(live_trim_action(90_000, 20_000, Some(90_000)), LiveTrimAction::SkipNext);
        assert_eq!(live_trim_action(120_000, 20_000, Some(90_000)), LiveTrimAction::SkipNext);
    }
}

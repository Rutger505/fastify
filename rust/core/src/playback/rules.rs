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
    /// [RemoteTrack] provider.
    pub fn provider(self) -> &'static str {
        match self {
            Origin::Context => "context",
            Origin::Queued => "queue",
            Origin::Autoplay => "autoplay",
        }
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

/// Play order when shuffling: what played, the current track, hand-queued ones in the order they
/// were added, the context, autoplay recommendations last. `reshuffle`: new random order for
/// everything but the current track and the hand-queued ones. `origins` by item index, `order` =
/// item indices. None: `order` is right already.
#[uniffi::export]
pub fn shuffled_order(origins: Vec<Origin>, order: Vec<u32>, current: u32, reshuffle: bool) -> Option<Vec<u32>> {
    let n = origins.len() as u32;
    if n < 2 || current >= n {
        return None;
    }
    let origin = |i: u32| origins[i as usize];
    let pos = order.iter().position(|&i| i == current);
    let (head, rest): (Vec<u32>, Vec<u32>) = match pos {
        Some(p) if !reshuffle => (order[..=p].to_vec(), order[p + 1..].to_vec()),
        _ => (vec![current], (0..n).filter(|&i| i != current).collect()),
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

pub fn track_id(uri: &str) -> &str {
    uri.strip_prefix("spotify:track:").unwrap_or(uri)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Origin::{Autoplay as A, Context as C, Queued as Q};

    fn remote(id: &str, uid: &str) -> RemoteTrack {
        RemoteTrack { uri: format!("spotify:track:{id}"), uid: uid.into(), provider: "queue".into(), ..Default::default() }
    }

    fn strings(s: &[&str]) -> Vec<String> {
        s.iter().map(|s| s.to_string()).collect()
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
            let order = shuffled_order(vec![C, C, C, C, Q, A, A], vec![0, 1, 2, 3, 4, 5, 6], 2, true).unwrap();
            assert_eq!(order[..2], [2, 4]);
            let mut context = order[2..5].to_vec();
            let mut autoplay = order[5..].to_vec();
            context.sort();
            autoplay.sort();
            assert_eq!((context, autoplay), (vec![0, 1, 3], vec![5, 6]));
        }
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
}

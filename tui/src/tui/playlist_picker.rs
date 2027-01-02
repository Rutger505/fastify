//! The "Edit playlists" overlay (`A`, `d` on a playlist's track, `x`/`X` on a liked one), like the
//! app's: ticks for Liked Songs and every editable playlist. Ticks are only written when it
//! closes, and only where they differ from what Spotify has.

use std::collections::{HashMap, HashSet};

use tracing::debug;

use super::edit::{Edit, PlaylistRef};
use crate::models::{Playlist, Track};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Row {
    New,
    Liked,
    /// Playlist id.
    Playlist(String),
}

pub struct PlaylistPicker {
    pub track: Track,
    /// The ones that have the track first, then library order.
    pub playlists: Vec<Playlist>,
    pub sel: usize,
    /// Playlists known to have the track: loaded pages, then snapshots, then Spotify's answer.
    containing: HashSet<String>,
    /// Spotify hasn't answered yet.
    pub checking: bool,
    pub error: Option<String>,
    /// Wanted state where it differs from the known one.
    wanted: HashMap<Row, bool>,
    /// Something was ticked: rows stay where they are from then on.
    touched: bool,
}

/// What closing the overlay writes.
#[derive(Debug, PartialEq, Eq)]
pub struct Changes {
    pub like: Option<bool>,
    pub edit: Option<Edit>,
}

impl PlaylistPicker {
    pub fn new(track: Track, playlists: Vec<Playlist>, containing: HashSet<String>, start: &Row) -> Self {
        let mut p = Self { track, playlists, sel: 0, containing, checking: true, error: None, wanted: HashMap::new(), touched: false };
        p.sort();
        p.select(start);
        p
    }

    pub fn row_count(&self) -> usize {
        self.playlists.len() + 2
    }

    pub fn row(&self, i: usize) -> Row {
        match i {
            0 => Row::New,
            1 => Row::Liked,
            _ => self.playlists.get(i - 2).map_or(Row::Liked, |p| Row::Playlist(p.id.clone())),
        }
    }

    pub fn selected(&self) -> Row {
        self.row(self.sel)
    }

    fn select(&mut self, row: &Row) {
        self.sel = (0..self.row_count()).find(|&i| self.row(i) == *row).unwrap_or(1);
    }

    fn known(&self, row: &Row, liked: bool) -> bool {
        match row {
            Row::New => false,
            Row::Liked => liked,
            Row::Playlist(id) => self.containing.contains(id),
        }
    }

    pub fn ticked(&self, row: &Row, liked: bool) -> bool {
        self.wanted.get(row).copied().unwrap_or_else(|| self.known(row, liked))
    }

    /// What closing does to this row: added (true), removed (false) or nothing.
    pub fn pending(&self, row: &Row, liked: bool) -> Option<bool> {
        self.wanted.get(row).copied().filter(|&w| w != self.known(row, liked))
    }

    pub fn pending_count(&self, liked: bool) -> usize {
        self.wanted.keys().filter(|r| self.pending(r, liked).is_some()).count()
    }

    pub fn toggle(&mut self, row: Row, liked: bool) {
        let on = !self.ticked(&row, liked);
        self.touched = true;
        debug!("edit playlists: {row:?} -> {on}, waiting for close");
        if on == self.known(&row, liked) {
            self.wanted.remove(&row);
        } else {
            self.wanted.insert(row, on);
        }
    }

    /// Snapshots may miss what a loaded page already showed, so they only add.
    pub fn on_cached(&mut self, ids: Vec<String>) {
        if self.checking {
            self.containing.extend(ids);
            self.sort();
        }
    }

    pub fn on_checked(&mut self, result: Result<Vec<String>, String>) {
        self.checking = false;
        match result {
            Ok(ids) => {
                self.containing = ids.into_iter().collect();
                self.sort();
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn sort(&mut self) {
        if self.touched {
            return;
        }
        let selected = self.selected();
        self.playlists.sort_by_key(|p| !self.containing.contains(&p.id));
        self.select(&selected);
    }

    pub fn changes(&self, liked: bool) -> Changes {
        let pick = |on: bool| -> Vec<PlaylistRef> {
            let wants = |p: &&Playlist| self.pending(&Row::Playlist(p.id.clone()), liked) == Some(on);
            self.playlists.iter().filter(wants).map(|p| PlaylistRef { id: p.id.clone(), name: p.name.clone() }).collect()
        };
        let (add, remove) = (pick(true), pick(false));
        let edit = (!add.is_empty() || !remove.is_empty()).then(|| Edit::Playlists { track: self.track.clone(), add, remove });
        Changes { like: self.pending(&Row::Liked, liked), edit }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pl(id: &str) -> Playlist {
        Playlist { id: id.into(), name: id.to_uppercase(), owner: "me".into(), owner_name: String::new(), image_url: None, length: 1, collaborative: false }
    }

    fn picker(containing: &[&str], start: Row) -> PlaylistPicker {
        let track = Track { id: "t".into(), title: "T".into(), artists: String::new(), album: String::new(), album_id: None, image_url: None, duration_ms: 1, artist_refs: vec![] };
        PlaylistPicker::new(track, vec![pl("a"), pl("b"), pl("c")], containing.iter().map(|s| s.to_string()).collect(), &start)
    }

    fn row(id: &str) -> Row {
        Row::Playlist(id.into())
    }

    fn order(p: &PlaylistPicker) -> Vec<&str> {
        p.playlists.iter().map(|p| p.id.as_str()).collect()
    }

    #[test]
    fn containing_first_until_something_is_ticked_and_the_selection_follows() {
        let mut p = picker(&["b"], row("b"));
        assert_eq!((order(&p), p.selected()), (vec!["b", "a", "c"], row("b")));
        p.on_cached(vec!["a".into()]);
        assert_eq!((order(&p), p.selected()), (vec!["b", "a", "c"], row("b")));
        p.toggle(row("b"), false);
        p.on_checked(Ok(vec!["c".into(), "b".into()]));
        assert_eq!(order(&p), ["b", "a", "c"], "rows don't jump");
        assert!(p.ticked(&row("c"), false) && !p.ticked(&row("a"), false) && !p.ticked(&row("b"), false));
    }

    #[test]
    fn only_differences_are_written() {
        let mut p = picker(&["b"], Row::Liked);
        p.toggle(row("b"), true);
        p.toggle(row("b"), true);
        assert_eq!(p.changes(true), Changes { like: None, edit: None }, "off and on again");
        p.toggle(row("b"), true);
        p.toggle(row("a"), true);
        p.toggle(Row::Liked, true);
        assert_eq!(p.pending_count(true), 3);
        let c = p.changes(true);
        assert_eq!(c.like, Some(false));
        let Some(Edit::Playlists { add, remove, .. }) = c.edit else { panic!() };
        assert_eq!((add[0].id.as_str(), add.len(), remove[0].id.as_str(), remove.len()), ("a", 1, "b", 1));
        // Spotify turns out to agree with both already.
        p.on_checked(Ok(vec!["a".into()]));
        assert_eq!(p.changes(false), Changes { like: None, edit: None });
    }

    #[test]
    fn failed_check_keeps_what_was_known() {
        let mut p = picker(&["b"], Row::Liked);
        p.on_checked(Err("500".into()));
        assert!(!p.checking && p.error.is_some() && p.ticked(&row("b"), false));
    }
}

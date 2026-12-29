//! What a queue was started from.

use serde::{Deserialize, Serialize};

use crate::library::TrackInfo;

impl TrackInfo {
    pub fn uri(&self) -> String {
        format!("spotify:track:{}", self.id)
    }

    /// Id only, metadata still coming (a big Spotify Connect load sends stubs first).
    pub fn is_stub(&self) -> bool {
        self.title.is_empty()
    }

    /// Title, "…" for a stub.
    pub fn display_title(&self) -> &str {
        if self.is_stub() { "…" } else { &self.title }
    }
}

/// Something playable as a whole: the queue's context and a "recently played" entry.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "lowercase")]
pub enum ContextRef {
    Playlist(String),
    Album(String),
    Artist(String),
    /// Liked Songs.
    Liked,
    /// Search results or a hand-picked list: no Spotify context uri, autoplay seeds on the last track.
    Search(String),
}

impl ContextRef {
    /// Spotify context uri (autoplay seed, album-gain decision). `username` for Liked Songs.
    pub fn uri(&self, username: Option<&str>) -> Option<String> {
        match self {
            Self::Playlist(id) => Some(format!("spotify:playlist:{id}")),
            Self::Album(id) => Some(format!("spotify:album:{id}")),
            Self::Artist(id) => Some(format!("spotify:artist:{id}")),
            Self::Liked => username.map(|u| format!("spotify:user:{u}:collection")),
            Self::Search(_) => None,
        }
    }

    /// The context a uri names; None for ones we can't show or replay (radio, ...).
    pub fn from_uri(uri: &str) -> Option<Self> {
        let parts: Vec<&str> = uri.split(':').collect();
        match parts.as_slice() {
            ["spotify", "playlist", id] => Some(Self::Playlist((*id).into())),
            ["spotify", "album", id] => Some(Self::Album((*id).into())),
            ["spotify", "artist", id] => Some(Self::Artist((*id).into())),
            ["spotify", "user", _, "collection"] | ["spotify", "collection"] => Some(Self::Liked),
            _ => None,
        }
    }

    /// Stable key, like the Android app's `Collection.cacheKey` (`playlist_<id>`, `liked_liked`).
    pub fn key(&self) -> String {
        match self {
            Self::Playlist(id) => format!("playlist_{id}"),
            Self::Album(id) => format!("album_{id}"),
            Self::Artist(id) => format!("artist_{id}"),
            Self::Liked => "liked_liked".into(),
            Self::Search(q) => format!("search_{q}"),
        }
    }
}

/// Header of a context, enough to render a row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextInfo {
    pub context: ContextRef,
    pub title: String,
    pub subtitle: String,
    #[serde(default)]
    pub image_url: Option<String>,
    /// Playlist owner's username, None when unknown (and for everything else).
    #[serde(default)]
    pub owner: Option<String>,
}

impl ContextInfo {
    pub fn liked() -> Self {
        Self { context: ContextRef::Liked, title: "Liked Songs".into(), subtitle: "Collection · Your favourite songs".into(), image_url: None, owner: None }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_uris() {
        assert_eq!(ContextRef::from_uri("spotify:playlist:abc"), Some(ContextRef::Playlist("abc".into())));
        assert_eq!(ContextRef::from_uri("spotify:album:abc"), Some(ContextRef::Album("abc".into())));
        assert_eq!(ContextRef::from_uri("spotify:artist:abc"), Some(ContextRef::Artist("abc".into())));
        assert_eq!(ContextRef::from_uri("spotify:user:rutger:collection"), Some(ContextRef::Liked));
        assert_eq!(ContextRef::from_uri("spotify:station:track:abc"), None);
        assert_eq!(ContextRef::from_uri("spotify:track:abc"), None);
    }
}

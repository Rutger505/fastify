# Fastify feature plan

Gaps vs the Spotify app. No separate Library tab: Home stays the library.

## Round 1

- **Home layout** (`ui/screens/HomeScreen.kt`). Order:
  1. Recently played: compact. Spotify-style 2-column grid of small tiles (art + title, max 6–8), or a smaller horizontal row. Now: full-size AlbumCards.
  2. New releases for you: shelf, as now.
  3. Your top songs + Albums: horizontal shelves (AlbumShelf), so they no longer sit below all playlists.
  4. Your playlists (Liked first): vertical list, last.
- **Artist photos bug**: artist page has a header image with 2 fallback sources, but shows none. Check with fastify-probe what comes back, fix.
- **Search artists**: search context-resolve already returns artists; only albums/playlists are parsed. Parse artists + show them in results.
- **Playlist create/rename**: already in the Rust core, wire it into the UI.
- **Artist follow/unfollow + "Fans also like"**: related-artists data already arrives, not parsed.

## Later

- **Playlists**: delete, reorder tracks, edit description, save album / follow playlist.
- **Home sorting/filter**: sort playlists (recent, A–Z), followed artists list, folders.
- **Artist page**: monthly listeners, artist radio, "see all" discography.
- **Search**: top result, filter chips (Songs/Artists/Albums/Playlists), browse genres/categories.
- **Queue**: drag to reorder, clear queue.
- **Track menu**: song radio, share link, credits, hide song.
- **Player**: sleep timer, crossfade, volume normalization, equalizer, playback speed.
- **Settings screen**: audio quality (fixed 320 kbps now), autoplay toggle, offline mode.
- **Downloads**: overview screen, storage usage, offline mode.
- **Home personalization**: Made for You, Daily Mix, Discover Weekly (now only when saved).
- **Recently played**: full history screen, sync with Spotify history (now local `history.json`).
- **Android Auto + widgets**: Auto is declared but browse tree is not built.
- **Notification**: like button.
- **Podcasts/audiobooks**: skip unless needed.

## Already there

Connect, Jam, lyrics, downloads, autoplay after album/playlist ends, Shazam, add to playlist, like.

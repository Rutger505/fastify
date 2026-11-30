# Fastify feature plan

Gaps vs the Spotify app. No separate Library tab: Home stays the library.

## Round 1

- **Home layout** (`ui/screens/HomeScreen.kt`). Order:
  1. Recently played: minimal space. Small tiles (art + title), compact grid or one short row; not the full-size AlbumCards of now.
  2. New releases for you: shelf, as now.
  3. Your top songs + Albums: horizontal shelves (AlbumShelf), so they no longer sit below all playlists.
  4. Your playlists (Liked first): vertical list, last.
- **Player add button**: full-screen player like button → outlined plus, as in the official app. Tap: add to Liked + open add-to-playlist sheet right away (dismissing it is normal, keeps the like). Already liked: filled check, tap opens the sheet (Liked toggle in it).
- **Artist photos bug**: artist page has a header image with 2 fallback sources, but shows none. Check with fastify-probe what comes back, fix.
- **Search artists**: search context-resolve already returns artists; only albums/playlists are parsed. Parse artists + show them in results.
- **Playlist create/rename**: already in the Rust core, wire it into the UI.
- **Artist follow/unfollow + "Fans also like"**: related-artists data already arrives, not parsed.
- **Storage overview in settings** (new settings screen): per kind, GB + track count:
  - Cache: 2 GB LRU (`audio_cache_bytes`), filled by playback + prefetch of next 3 tracks; evicts oldest, lives in Android cacheDir (OS may clear it).
  - Downloads: pinned collections in `files/downloads`, never evicted.
  - Covers: Coil disk cache (256 MB).
  - Clear buttons per kind.
- **Cache-first instead of manual downloads**: tracks you play should stay on disk without pinning. Make the cache limit a setting (e.g. 2/5/10 GB/unlimited) so normal listening keeps everything. Keep existing pin downloads as is, no more work on them.

## Later

- **Playlists**: delete, reorder tracks, edit description, save album / follow playlist.
- **Home sorting/filter**: sort playlists (recent, A–Z), followed artists list, folders.
- **Artist page**: monthly listeners, artist radio, "see all" discography.
- **Search**: top result, filter chips (Songs/Artists/Albums/Playlists), browse genres/categories.
- **Queue**: drag to reorder, clear queue.
- **Track menu**: song radio, share link, credits, hide song.
- **Volume normalization**: not there (ExoPlayer plays raw, no gain applied). Spotify files carry normalisation data (librespot `NormalisationData`, track/album gain); apply it as ExoPlayer volume.
- **Settings**: audio quality (fixed 320 kbps now), autoplay toggle, offline mode.
- **Home personalization**: Made for You, Daily Mix, Discover Weekly (now only when saved).
- **Recently played**: full history screen, sync with Spotify history (now local `history.json`).

## Not doing

Crossfade, sleep timer, equalizer, playback speed, Android Auto, widgets, notification like button, podcasts, audiobooks, separate Library tab, downloads overview screen.

## Already there

Connect, Jam, lyrics, pin downloads (playlist/album/Liked, kept in sync), autoplay after album/playlist ends, Shazam, add to playlist, like.

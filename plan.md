# Fastify feature plan

Gaps vs the Spotify app. No separate Library tab: Home stays the library.

## Later

- **Playlists**: delete, reorder tracks, edit description, save album / follow playlist.
- **Home sorting/filter**: sort playlists (recent, A–Z), followed artists list, folders.
- **Artist page**: monthly listeners, artist radio, "see all" discography.
- **Search**: top result, filter chips (Songs/Artists/Albums/Playlists), browse genres/categories.
- **Queue**: clear queue.
- **Track menu**: song radio, share link, credits, hide song.
- **Volume normalization**: not there (ExoPlayer plays raw, no gain applied). Spotify files carry normalisation data (librespot `NormalisationData`, track/album gain); apply it as ExoPlayer volume.
- **Settings**: audio quality (fixed 320 kbps now), autoplay toggle, offline mode.
- **Home personalization**: Made for You, Daily Mix, Discover Weekly (now only when saved).
- **Recently played**: full history screen, sync with Spotify history (now local `history.json`).

- **fastui leftovers**: once the laptop runs `fastify`, remove `tui/src/legacy.rs` with its calls, the `~/.cargo/bin/fastui` alias, the `fastui` directory symlinks and `~/.config/fastui-logs`.

## Not doing

Crossfade, sleep timer, equalizer, playback speed, Android Auto, widgets, notification like button, podcasts, audiobooks, separate Library tab, manual/pinned downloads.

## Already there

Connect, Jam, lyrics, autoplay after album/playlist ends, Shazam, add to playlist, like.

# Fastify ⚡

A fast, cache-first Spotify client on top of [librespot](https://github.com/librespot-org/librespot), with one
Rust core and two apps:

- [`core/`](core): everything Spotify and the playback behaviour both apps share.
- [`mobile/`](mobile): the Android app (Kotlin + Jetpack Compose). The rest of this README is about it and the core.
- [`tui/`](tui): the vim-style terminal app for Linux, see [tui/README.md](tui/README.md).

The official app takes ~8 s from launch to music. Fastify aims for **< 1 s** when the track is cached.

Requires Spotify **Premium**. No Spotify developer app is needed. Fastify logs in with Spotify's own
desktop client id, the same way librespot does.

## Architecture

- **Rust** (`core`) owns the Spotify session, audio keys, CDN downloads, decryption and the
  audio file cache, plus library, search and Connect over the librespot session
  (never the Web API, api.spotify.com: it 429s for this client id). It exposes its API through
  UniFFI (`login`, `connect`, `open_track`, `prefetch`, `playlists`, ...).
  Its key store maps track → (file id, audio key), so cached tracks need no network at all.
- **Audio cache** (`core/src/audio_cache.rs`): one cache, no downloads/pinning; playing = keeping.
  librespot's cache in `noBackupFilesDir/audio` (not `cacheDir`: Android clears that on low storage), limit from Settings (2–32 GB, default 8 GB).
  Beyond it the least recently *played* files go: every play stamps the file's atime/mtime
  (librespot's limiter orders by atime at startup; /data is noatime; a streamed file is stamped
  when its download completes and is saved). A streamed file is only saved complete: a stream
  closed mid-download (`StreamPool` evicts beyond 3, skip) finishes in a background thread (max 2
  at a time, then dropped; not on logout) so every started track ends up cached, trimmed or not.
  Limit changes apply live
  (`set_audio_cache_limit`: rescan + prune, FASTIFY PATCH `Cache::set_size_limit`). Files deleted behind
  the cache are misses and refetch; startup logs at INFO when
  files vanished that LRU didn't remove (usage record in `files/audio-cache.json`). Old pinned
  downloads (`files/downloads`) move into the cache at startup until the dir is gone. Older installs'
  `cacheDir/audio` and `cacheDir/images` (Coil, 256 MB) move to `noBackupFilesDir` once (`CacheDirs`).
- **Owner names** (`core/src/names.rs`): playlist owners' display names from
  `/user-profile-view/v3/profile/<u>`, kept in `files/display-names.json` (refetched after 7 days, max 4 per call so a
  batch doesn't expire at once; the old name shown meanwhile; profiles without a name are remembered too). Max 4 requests at a time; a 429 pauses fetching for 60 s
  (one WARN, usernames shown meanwhile). Fetching every owner at each start, two batches at once, got 429s.
- **Settings** (Home → gear): volume normalisation (on/off + level), cache limit, audio cache size +
  track count, covers (Coil disk cache, 256 MB), clear per kind.
- **Volume normalisation** (Spotify's "Normalize volume"): the 0xa7-byte Spotify header (kept in
  cached files too) has ReplayGain-style data at offset 144 (track/album gain dB + peak, LE f32;
  `TrackStream.normalisation`), read once per stream open (`StreamPool` → `playback/Normalisation.kt`).
  Gain = track gain, or album gain when the item plays in its own album context (not autoplay/queued),
  + level: Quiet −5 dB, Normal 0 dB (≈ −14 LUFS), Loud +3 dB; clamped so factor × peak ≤ 1
  (`normalisation_gain` in `core/src/normalisation.rs`, no limiter). Applied to the PCM by a
  `GainProcessor` in the audio sink (ExoPlayer volume can't boost), switched per media item by
  `NormalisingAudioRenderer` exactly when that item's audio reaches the sink; setting/context changes
  apply from the next buffer. Missing/garbage data: factor 1 + WARN. Covers every local playback path
  (own queue, Connect target, Jam).
- **Track trims** (`TrimStore`, `filesDir/trims.json`: track id -> start/end ms, min 5 s): every
  local play (own queue, Connect target, Jam guest, restored queue) is clipped by
  `TrimmingMediaSourceFactory` (`playback/Trim.kt`, ClippingMediaSource; needs the seekable Ogg
  stream, i.e. a known length from `SpotifyDataSource`). Player positions/durations are then
  relative to the clip (seekbar 0..clip length); Connect state, Connect seeks/transfers, the
  saved queue and lyrics use the full-track position (`toTrackPositionMs`/`toClipPositionMs`).
  Applied live (`PlaybackService.applyTrimsLive`, follows `TrimStore.effective`): items of that
  track already in the player (playing or queued) are replaced by a re-clipped copy at the same
  index, uid and play order (shuffle order restored), so history, queue and Connect see no track
  change. The playing one keeps its absolute track position (core `live_trim_action`): before the
  new start → jump to the start, at/past the new end → next track; seekbar and Connect position
  follow the new clip. INFO `trim applied live` per item (old -> new clip, what the playing one did).
  Uncached start: ExoPlayer reads the Ogg header, the last page (duration), then bisects to the
  clip start, each a CDN round trip; `StreamPool` calls `TrackStream.warm(trimStartMs)` on open,
  which fetches the tail and ±max(256 KiB, 5 %) around the bitrate estimate of the start in
  parallel (needs `Range` from librespot-audio, FASTIFY PATCH). Prefetch downloads whole files,
  so trims need nothing there.
  Edited via track menu → Trim (`TrimPage` in `ui/screens/Sheets.kt`): RangeSlider snapping to
  whole seconds, ±1 s buttons, end at the track end stored as no end. Releasing the slider or a
  ±1 s tap previews the trim live (`TrimStore.preview`, not saved); Save keeps it, leaving the
  page without saving drops it (playback goes back to the saved trim).
- **Kotlin** (`mobile/`) owns the UI (Compose) and playback
  (Media3 ExoPlayer + MediaSessionService). ExoPlayer plays the decrypted Ogg Vorbis stream
  (320 kbps) that Rust hands it through `SpotifyDataSource`.
- **Shared playback behaviour** (`core/src/playback/`), also used by
  [the TUI](tui/README.md): play order when shuffling, autoplay, where queued
  tracks go, edits of the queue from other devices, play history, shuffle per context, the Connect
  receiver loop, controlling other devices. On Android ExoPlayer holds the queue (gapless playback and the media session need it
  there) and asks `rules.rs` what to do; next/previous/repeat are ExoPlayer's own. The TUI uses the
  complete model in `queue.rs`.
- **Failed tracks** (`playback_error`, `error_skip`): unplayable ones are always skipped, transient
  errors until 3 in a row. The skip follows the user's direction: a track reached with previous is
  skipped backwards, past known-unplayable ones without trying them; nothing playable before it:
  forward again, back to where previous was pressed.

## Cache-first startup

1. **No login on launch.** librespot stores reusable credentials after the first OAuth login.
2. **UI from disk.** Home and collection screens are JSON snapshots, read synchronously for the
   first frame, then refreshed in the background. Covers come from Coil's 256 MB disk cache.
   An edit (like, follow, playlist change) goes into the snapshot at once; a refresh that was
   already running then is fetched again, so its older answer never undoes the edit.
3. **Hot resume.** The last queue and position are restored *paused and prepared* when the
   playback service starts. When the track's audio file and key are on disk, ExoPlayer is ready
   before you tap play, and no session is needed.
4. **Prefetch.** The next 3 tracks in the queue are downloaded fully (file + key) into the audio
   cache in the background.
5. **Warm session.** The Spotify session connects in parallel with the first frame, not after it.
6. **Low start threshold.** Playback starts with 250 ms buffered.

## Spotify Connect

Fastify is a real Connect device ("Fastify (<model>)") while the playback service runs (app open
or playing): the desktop app lists it, can transfer playback to it and control it, and the phone
can move playback anywhere, both ways.

- `core/src/connect.rs`: one dealer connection per session (`dealer().start()` consumes the
  builder: never add a second one). It follows the device cluster (remote control) and, once
  `ConnectTarget` attaches the local player, registers as a player (`can_be_player`,
  controllable, not hidden). Without a player it's a hidden observer.
- Incoming: `hm://connect-state/v1/player/command` (+ volume pushes) -> `ConnectRequest` for Kotlin
  (through `ConnectReceiver` in `playback/receiver.rs`: `next_request` / `complete`); every request gets a reply (10 s timeout = failure).
  Play/transfer contexts are resolved in Rust (playlist/album/collection like the library
  screens, else context-resolve with paging) and hydrated before Kotlin gets them.
  A transfer from a Fastify core client (phone app, the TUI) only carries our published window
  (current + 80 next) as a complete-looking page: when the page fills that window, a
  playlist/album/artist/collection is resolved by uri instead (inline tracks kept when that fails
  or lacks the current track).
- Outgoing: `ConnectTarget` publishes the ExoPlayer state (track, position + timestamp, prev/next in
  play order, options, volume) on every player event; the core PUTs it from its own task (serialized, never blocks
  commands). Queue uids are stable per media item (`uid` extra, `MediaItems.kt`), not indices.
  State goes to the core before a reply/activation (ordered `ops` channel), else others see the
  old track.
- Big contexts (> 300 tracks): only a window around the start is hydrated before replying (the
  sender times out otherwise); the rest arrive as stubs, filled by `Metadata` events.
- Active device: playing locally (or a successful play/transfer) makes the phone active (the
  other device stops). The server has to confirm it (cluster names us); after that (or 5 s
  pending) another active device in a cluster means it took over -> `Deactivated` -> phone
  pauses, also when it doesn't play (paused transfer). Only exception: the phone's own Spotify app
  (Connect name = `Build.MODEL`, set once via `connect_set_phone_app`) grabbing active without
  playing while we play is claimed back (Android wakes it on Bluetooth/car connect). Giving up
  uses `put_connect_state_inactive` like spirc. While active, cluster changes by other devices
  re-PUT our state (spirc's position-drift workaround).
- Dealer: FASTIFY PATCH in vendor `dealer/mod.rs` retries a failed url/token fetch; upstream
  ends the dealer for good (Connect silently dead while the session lives).
- Transfers: `connect_transfer(from, to)`; from this phone the core PUTs the state as active
  first, the server builds the transfer from it.
- Controlling other devices is the core's `RemoteControl` (`playback/remote.rs` decides,
  `remote_control.rs` sends), shared with the TUI; `ConnectRemote` turns it into flows. It attaches
  the player UI to another device when that plays and the phone doesn't; `PlayerConnection` then
  routes mini player, player and queue there. Starting playback on the phone ends that; it isn't
  attached to the same device again until another one was active.
- Commands go out one at a time in the order they were tapped and show right away; a failed one
  goes back to the cluster's state and shows its error.
- Pitfalls: server 403s commands the target rejects (pause while paused). Paused state must be
  `is_playing + is_paused + is_buffering` (like spirc), else the desktop greys out play. Never
  leave `context_uri` empty (falls back to the current track).
- Track uris: every uri the core sends (published state, `add_to_queue`, `play`, `set_queue`,
  probe) goes through `playback::rules::track_uri` (repeated `spotify:track:` stripped, 22-char
  base62 id required). Malformed ones are skipped with a warning (`play`/`add_to_queue` fail),
  never published: a malformed uri left in the cluster makes the server answer every later
  player registration with `400 INVALID_TRACK_URI` (it validates the stale cluster state, not our
  PUT; observers still register). The core logs that once at error and backs off 5 s -> 5 min.
  Recovery: any valid state from a non-core client (play anything in the official Spotify app)
  overwrites the cluster.
- Probe: `fastify-probe <dir> connect` prints the cluster, `cmd <device> pause|next|transfer <to>|...`
  sends one, `target <name> [secs] [track id|uri]` acts as a simulated player (with a track it becomes
  active; `PROBE_NO_ACTIVATE=1` refuses loads so it never takes playback from a device in use). Test with two probe dirs (copy `credentials/`, own `keys/device_id`), not the PC:
  PC playback is Rutger's, don't start/stop it without asking.
  `remote <device> <step>...` runs the apps' own `RemoteControl` against such a `target`.
- Not reachable when the service is gone (app closed and not playing).
- Remote session: while `ConnectRemote.target` is set, `PlaybackService` swaps the session player
  to `ConnectRemotePlayer` (`PLAYBACK_TYPE_REMOTE`, max volume = the device's `volume_steps`):
  volume keys, system volume panel, notification, lock screen and Bluetooth control that device;
  the service then follows the cluster too (app closed). `PlayerConnection` ignores controller
  state while the session is remote. Remote volume is optimistic (`ConnectRemote.volumes`):
  PUTs coalesce (latest wins), cluster volumes are ignored for 2 s after a local change.
- Phone volume changes (volume keys, other apps) are published right away (settings observer in
  `ConnectTarget`), not on the next player event.
- Device switch: `ConnectRemote.switching` is set on tap (picker spinner, "Switching to …" in the
  player) and cleared once the cluster names the target, playback starts here, on failure, or after
  8 s. Until then the controls stay where they were and commands to devices are refused.
- Shuffle is per context (`ShuffleStore`): playing a playlist/album/artist starts in the mode it
  was last left in; page shuffle buttons only change that context.
- Chromecast (`core/src/cast.rs`, `cast_connect`): Cast devices aren't Connect devices
  until a sender starts Spotify's receiver app (`CC32E753`) on them over CASTV2 (TLS, any cert,
  port from mDNS `_googlecast._tcp`) and logs it in: `GET_STATUS` first (a running Spotify
  receiver is reused, never relaunched), `getInfo` -> `clientID` + `activeUser`, token from spclient
  POST `/device-auth/v1/refresh` (`{"clientId","deviceId"}`, text/plain), `addUser`. Device id
  = md5 hex of the friendly name (TXT `fn`). `deviceAPI_isGroup` is always false, as in spotcast,
  spotifast, spotatui. One retry on addUser 409 / `ERROR-CANNOT-LOAD`. Another account as
  `activeUser`: stops before addUser, the picker asks "in use by <name>. Take over?" and only then
  connects again with `take_over`. Probe: `cast` (`takeover`), `device-auth`.
  App: `CastScanner` browses `_googlecast._tcp` only while the device picker is open (local
  network permission, multicast lock while browsing); "Cast devices" lists those not in the
  cluster yet (name or md5(fn) match). Tap -> `CastConnector`: pending switch (`cast:<id>`),
  `castConnect`, wait max 15 s for the device in the cluster, then `PlayerConnection.transferTo`.
  For 2 min after that its Connect presence/active state is logged; leaving Connect also logs its
  receiver's running apps (`cast_status`). The core logs every device joining/leaving the cluster.
- Transfer source (`Remote::transfer`) = what the player UI shows: the attached remote, else this
  phone when it has a track loaded (even if another device is active but paused), else the active
  device. Nothing plays anywhere: only the controls move.

## Jam

Spotify Jam over private `social-connect` endpoints (`core/src/jam.rs`, top comment lists
them), UI in `JamSheet` (player bottom bar, Group icon), state in `JamController`.

- A Jam is bound to our Connect device: every call sends `local_device_id` + the dealer
  connection id, so the Connect hub is started first. POST/PUT without a body gets 411: send `{}`.
- Host (Premium): `current_or_new?activate=true&type=REMOTE`. Guests' skips/queue adds reach
  `ConnectTarget` as normal Connect commands. Invite = url-dispenser spotify.link, QR in the sheet:
  one link per join token (re-generated after 6 h, 5 min after a failure, logged at INFO with
  token/link prefix only); spotify.link sends Android to the Spotify app (`socialsession/<token>`),
  browsers to open.spotify.com/socialsession/<token> (checked 2026-12).
- Guest: `POST v3/sessions/join`, "Listen on this phone" (`LISTEN_AND_CONTROL`, falls back to
  `CONTROL` on 403) or "Play on the host's speaker" (`CONTROL`: `ConnectRemote` attaches to the
  Jam's device). Listening here, Spotify transfers the Jam to us; our own skip/seek/play/queue add
  must go to the Jam (`jam_command`, `PlayerConnection` + `JamAwarePlayer` for notification and
  Bluetooth), else the phone drifts out of sync. Pause stays local.
- Pushes: `hm://social-connect/v2/session_update` {reason, session} on the Connect dealer bump a
  revision (`jam_watch`); the app re-reads the session. SESSION_DELETED/YOU_WERE_KICKED drop the
  Jam at once and that session id is ignored afterwards (sessions/current can lag); while in a Jam
  the app re-reads it every ~50 s without pushes (missed during a dealer reconnect).
- Invites: open.spotify.com/socialsession links open Fastify (unverified domain: enable under App
  info > Open by default), any Jam link can be shared to Fastify, or pasted in the sheet.
- Queue "Added by <name>" (queue sheet, Jam only): queued tracks' Connect metadata names the
  adder (`ADDED_BY_KEYS` in `connect.rs`; real key unverified, queued tracks' metadata is logged
  at DEBUG once per uid), kept on the media item and published back unchanged. Name/avatar from
  the Jam members (username or id), else `/user-profile-view/v3/profile/<u>` (cached per process).
  Tracks queued on this phone: "Added by you".
- Nearby / auto-invite core: `jam_status` (our broadcast state, mdns/social radar/link
  tokens, pending join requests, session), `jam_set_broadcast` ("Auto-invite people nearby"),
  `jam_resolve` (discovered tokens -> joinable Jams: host, members, device, join options),
  `jam_join_as` (join_type `discovered_device` etc.; host approval -> join request,
  `WaitingForApproval`), host `jam_accept/reject[_all]_join_request(s)`.
- The nearby endpoints go without librespot's product/country/salt query (`no_query()`):
  `v1/token/resolve` 404s on it. A device's own link token resolves to the Jam its account is in.
- Pushes `broadcast_status_update` and `join_request_updates` (matched by last path segment)
  -> `jam_social_watch` (own revision, latest of each kind; session_update stays on `jam_watch`).
  Other social-connect pushes are logged once per path.
- Nearby, guest (`NearbyJamScanner`, Settings "Nearby Jams", default on): while the app is visible
  and not in a Jam, tokens = our cluster's inactive devices + LAN speakers (NSD `_spotify-connect._tcp`,
  getInfo `deviceID`) as CONNECT, NSD `_spotify-social-listening._tcp` TXT `token` as MDNS, plus
  `onToken(token, method, invite)` (Bluetooth part, shared `spotify:nearbyjaminvite:<token>` text).
  Resolved debounced on changes, every 60 s (15 s while the device picker / Jam sheet is open), on
  network switches. Multicast lock only while browsing. Debug: `am start … --ez nearby_in_jam true`
  scans while in a Jam.
- Picker: a device hosting a Jam shows "Join <host>'s Jam" and opens the join confirm (Jam sheet)
  instead of transferring; Jams on no device of ours get "Nearby Jams" rows. A new Jam with `nudge`
  (or from an invite) gets a banner "Join X's Jam?" (dismissed = never for that join token).
  Join = `jam_join_as(discovered_device)`; host approval -> "Waiting for X to accept", polled every
  5 s + join request pushes, max 5 min.
- Nearby, host (`JamNearbyHost`): "Auto-invite people nearby" switch in the sheet, saved and
  re-applied to every Jam we start (off only once chosen). The broadcast_status_update push is the
  truth: taps queue an intent (one request in flight, latest wins, pending until the push
  confirms, 5 s), jam_status reads lag (flipped a confirmed OFF back ON) and only count with no
  push in 15 s. Broadcast follows the Jam's device: phone <-> Chromecast moves get that device's
  push; the saved choice is re-applied there once per Jam + device (other device: request names
  its device id, unverified). Broadcast ON + mdns token -> NSD registers
  `_spotify-social-listening._tcp` TXT `token` (dropped on off / Jam end / process death). Join
  requests: list in the sheet (Accept / Reject / Reject all) + banner (dismissed = still in the list).
- Bluetooth social radar (`BleSocialRadar`, Spotify's format, foreground only): service
  `3E1D50CD-…`, advert = service data uint16 LE bitmask (1 Device ID, 2 Readable Token, 4 inbox
  Close/Far), BALANCED/LOW tx, connectable, no name. Guest (Nearby Jams on, not in a Jam): bits 5,
  GATT inbox; a write = invite (`onToken(…, invite = true)`); also reads hosts' Readable Token.
  Host (broadcast ON + `social_radar_token`): bits 3 + Readable Token, scans inboxes and writes the
  token to Close (≤ 3 m) or Far: distance `10^((rx - rssi) / 35)`, rx -39 Android / -47 iOS / -30
  else (peer's Device Type byte). One GATT connection at a time, per-peer cooldowns. Bluetooth
  off / no permission: skipped (DEBUG), hint in picker / sheet.
- Nearby devices permissions, one request (picker / sheet / Settings hint): `ACCESS_LOCAL_NETWORK`
  (Android 17: mDNS + LAN HTTP, without it only cluster devices) + `BLUETOOTH_SCAN`
  (neverForLocation) / `_ADVERTISE` / `_CONNECT`.
- Probe: `fastify-probe <dir> jam get|start|preview|join|leave|watch|status|resolve|broadcast|accept|reject|rejectall|socialwatch`.
  Testing with Rutger's account starts/ends a real Jam (also broadcast/accept/reject): ask first.

## Pathfinder (web GraphQL)

`core/src/pathfinder.rs`, only for what spclient lacks: the artist overview
(`queryArtistOverview`: top track play counts (shown short, "1.7B"), "Fans also like", avatar when ARTIST_V4 has no
portrait, followed flag as fallback), album/playlist/artist search (`searchDesktop`; context-resolve
search is tracks only) and Spotify's personal "Made for you" playlists
(Home "Made for you": On Repeat, Repeat Rewind, Wrapped "Your Top Songs <year>",
All-Time Top Songs, Discover Weekly, Release Radar, Daily Mixes; found by search: owner `spotify`
+ their `format`, e.g. `wrapped-<year>-...`, `on-repeat`; not in the rootlist unless saved). Persisted-query hashes are hardcoded and re-scraped from the web player
(entry bundles, then lazy chunks) when rejected. Probe: `fastify-probe <dir> pf <op> '<vars json>'`,
`search <q>`, `topsongs` (made for you).

## UI rules

- Animations last at most 150 ms (`ANIM_MS` in `ui/Motion.kt`), everywhere in the app. Use `fast()` for every animationSpec instead of Compose/Material defaults. Exception until material3 1.5 is stable: Material's internal motion (bottom sheets), because `MaterialTheme(motionScheme = …)` is internal in 1.4.0.
- Page/back transitions slide (pages horizontally, player/lyrics vertically), also for predictive back. No scaling.
- Track menu, first item: "Add to Liked Songs" likes, closes the menu and confirms with a toast; an already liked track shows "Saved to Liked Songs" (green check), which opens the "Edit playlist" page, where the Liked Songs row un-likes. The player's add button likes and opens that page at once. In one of your own playlists the "Edit playlist" item is called "Remove from playlist"; it opens the same page, so the track can be removed from Liked Songs and other playlists too. That page lists Liked Songs first, then the playlists that have the track, then the rest, both in library order; tapping a row doesn't move it. Taps only change the ticks: when the sheet closes, whatever way, the differences with the known state are written (failure = toast), so off and on again writes nothing and the track keeps its place in the list.
- Queue sheet (`QueueSheet`): upcoming tracks have a drag handle (`DragReorder`). The header a track is dropped under decides what it becomes: "Next in queue" = hand-queued, "Next up" = context, "Recommended" = autoplay (`moved_origin` keeps the sections in that order). Works while shuffling (only the shuffle order changes, the context's own order stays), on a Connect device and as a Jam guest (both `set_queue`).
- Jam banners (`JamBanners`): right above the mini player (above the keyboard when open; over the cover in the player, so the buttons stay free). Follow the finger; swiping left, right or down dismisses, same as the X.
- Like button (`LikeButton`), left of the ⋮ on track rows (not in the queue) and left of play/pause in the mini player: outlined + likes, green check opens the "Edit playlist" page (never un-likes directly). Liked Songs is refreshed when the app comes to the foreground.

## Logging

`diag/AppLog.kt` (Kotlin) and `applog.rs` (core, forwarded into the same file). Share logs (Home → Settings → Diagnostics) sends every retained file, oldest first, plus logcat, under a header: version + versionCode + git hash, device, Android version, debug logging on/off, time range of the files. Automatic upload to S3: see Log upload.

- **Debug logging** (Diagnostics switch, on by default; `AppLog.debug`, core `set_log_debug`): DEBUG lines of the app, our core and librespot also go to the file, so a shared log explains a bug afterwards without turning anything on first. Off: DEBUG is logcat only (librespot's not even there). Third-party crates (hyper, h2, rustls, tokio) stay at INFO either way. Never tokens, credentials or private URLs, also not at DEBUG; HTTP errors carry status + max 200 chars of body (`applog::body_snippet`).

- INFO, always one line: every external event. Jams: who started one (`starting a Jam (UI: …)` vs `seen via push NEW_SESSION, not started or joined from this app` + host/device), session id changes, members joining/leaving/removed, the Jam's device changing. Connect requests (`connect request #N <endpoint> from <device> [we: ...] -> handled/ignored/failed; reply ...`), active device changes (old -> new), transfers, play/pause/skip/seek with their source (UI, notification, media button, Connect device, autoplay, focus guard; `PlaySource.with` around the player call, ExoPlayer calls every one a user request), session/dealer/Jam connection changes, network up/down, audio cache changes (cleared outside the app, limit change, clear, migration), errors.
- UI taps (`UiLog.tap`, INFO): what the user asked for, on which screen (`tap next on player -> this phone`); the PLAY/PAUSE/transfer lines say what happened. Screen changes, app foreground/background, trim memory, updater check/download steps too.
- DEBUG (`AppLog.d`, `log::debug!`; file only in debug mode): periodic and repeated stuff, per-attempt lines (AP connects, retries), library fetch timings, buffering under 1 s, audio-focus ducks under 10 s, cluster changes that only touch the track or our own play state, track opens (cache hit/miss +
open time, trim start, warm ranges, non-zero read offsets, background download finish).
- Loops (watchers, retries): `AppLog.w(..., repeated = true)`. First one in full, then `(xN more since <time>)` every 10 min; while the network is down only counted, summed up in the "network up" line. librespot warnings get this automatically.
- Stack traces: once per kind per process, later ones one line.
- No silent drops: every code path that ignores a Connect request or event logs why.
- Files: `filesDir/logs/app-<start>.log`, new one per day or at 1 MB; kept max 7 days and 16 MB in total (a few days of debug logging), oldest deleted first (small files: that only loses a small chunk). Bigger files (old layout) are cut to their last 1 MB.

## Log upload

Logs of a bug reach S3 without Rutger sending files. Core `logupload.rs` (body, object key, limits, S3 error text) + `sigv4.rs` (both `pub`: the TUI uses them for its own upload, `log_upload_prepare_files`, same bucket, prefix and key), app `diag/LogUpload.kt` (triggers, state, PUT); ported from workstation-connect-android's `LogUpload.kt`.

- **Where**: SigV4-signed PUT (header auth, signed payload, `us-east-1`) to Fastify's own private SeaweedFS bucket `fastify-logs` on `https://cdn.rutgerpronk.com` (homelab-infrastructure `seaweedfs` role), prefix `fastify/` (passed to `log_upload_prepare`). Write-only key that can only put objects in that bucket.
- **Path**: `fastify/<Build.MODEL>/<YYYY-MM-DD>/<HHMMSS>-<reasons>.log` (UTC; model sanitised to `[A-Za-z0-9._-]`; several reasons joined by `_` in a fixed order, e.g. `crash_warn`).
- **Content**: header (app version + versionCode + git hash + build type, device, Android version, debug logging on/off, time zone, reasons, UTC time, whether the log starts at the last upload), Diagnostics results on a manual upload, then only the AppLog lines after the marker (file name + byte offset where the last successful upload ended). No marker or its file pruned → from the oldest kept line. Newest ~1 MB at most; a line still being written waits for the next upload.
- **Triggers**: `crash` (uncaught exception: flag in prefs, AppLog writes the trace, uploaded on the next start), `warn` (every WARN/ERROR line AppLog writes, the app's and the core's; not `LogUpload`'s own, else a failed upload causes the next one; a `repeated` line only with its first occurrence, not while it is only counted or the network is down), `manual` (Diagnostics → **Upload logs**, next to Share logs; toast with the object key or the error). So a failure worth fetching logs for just needs a `w`/`e` line.
- **Limits** (automatic only; manual has none): triggers within 5 s become one upload, then min 5 min between attempts, failed ones too (crash excepted), max 12 successful uploads per rolling 24 h (failed attempts don't count: offline they would use up the day); still limited when the timer fires → it waits again. Nothing new since the marker → skipped (DEBUG). Pending reasons survive a restart (prefs `log_upload`).
- **Failure**: marker and pending reasons stay; a WorkManager job retries once there's network (backoff from 1 min, 6 attempts), the next trigger also does. Uploads run on one background thread, never on the UI thread.
- **Logging** (tag `LogUpload`): start + success INFO, debounce/skip DEBUG, failure WARN with HTTP status + S3 `<Code>: <Message>` (never the full error body). Never the key or the `Authorization` header.
- **Key at build time**, never in git (public repo): `mobile/app/build.gradle.kts` and `tui/build.rs` read `~/.config/fastify-logs/env` (`FASTIFY_LOGS_ACCESS_KEY=…`, `FASTIFY_LOGS_SECRET_KEY=…`, optional `FASTIFY_LOGS_BUCKET=…`; default bucket `fastify-logs`; `FASTIFY_LOGS_ENV` overrides the path) into `BuildConfig.LOGS_*` and the TUI binary. The Gradle build prints only `log upload key found (<file>, bucket <bucket>)` or `MISSING`. No key → upload off: one INFO line at start, no Upload logs button. The key does end up in the APK and the TUI binary: write-only, so worst case is junk uploads.
- **Fetch** (MinIO client with an alias for the CDN's S3, `rcdn` on Rocky's VM): `mcli ls --recursive rcdn/fastify-logs/fastify/`, `mcli cp rcdn/fastify-logs/fastify/<model>/<date>/<file>.log .` (or `mcli cat`).

## Build

Requirements: Rust (stable), `cargo-ndk`, Android SDK 37, NDK r30, JDK 17.

```bash
rustup target add aarch64-linux-android
cargo install cargo-ndk
cd mobile
echo "sdk.dir=$ANDROID_HOME" > local.properties
./gradlew assembleRelease          # app/build/outputs/apk/release/app-release.apk
```

Gradle runs `core/build-android.sh`, which builds `libfastify_core.so` with cargo-ndk and generates
the Kotlin bindings with UniFFI. Set `FASTIFY_ABIS="arm64-v8a x86_64"` to also build for the
emulator.

On Rocky's VM, the headless emulator flow (`emu fastify …`, queued via `buildq`) lives in
Rocky's own config, not in this repo.

## Updates

The app updates itself from GitHub Releases (`update/Updater.kt`), the way app stores do it:

- **Check** `releases/latest/download/version.json`: at launch, on foreground (at most every 30 min) and every 2 h from a
  WorkManager job (unmetered network, battery not low), also while the app is closed.
- **Download** the APK to `noBackupFilesDir/updates` (not the cache: Android evicts that) and verify its sha256.
- **Install** with `PackageInstaller.commitSessionAfterInstallConstraintsAreMet`: Android installs it
  without UI once Fastify is not in the foreground (not visible, not playing) and not in a call. No
  `setAppNotInteractingRequired`: it counts network traffic, and the librespot keep-alive never stops.
- **Stuck sessions**: Android keeps the constraint wait in memory only (gone after a reboot) and times
  it out on uptime, so a session can wait forever without a result. A check that finds a session older
  than the 24 h timeout (+1 h), or its APK gone, abandons it and starts over; from the worker, with
  Fastify not visible and no foreground service, it commits right away without constraints. Install
  tap with the APK gone downloads it again first.
- Silent only when Fastify is the installer of record. The first update after a manual install needs
  a tap (Home card + notification), and so does every update Play Protect wants to check.

- `versionCode` is the previous release tag + 1 (`scripts/version-code`; a tagged commit is its own
  tag), so releases count up by one. Builds between releases share the next number. Before the first
  tag it was the commit count, so the tags continue from v179. The version shown everywhere is
  `v<versionCode>`; the git hash only appears in Diagnostics and logs.
- Release: every push to main that changes `mobile/`, `tui/`, `core/` or `Cargo.*` (not docs or the probe); a newer
  push cancels a running build. By hand: `gh workflow run release.yml`.
  GitHub Actions (`.github/workflows/release.yml`) tests the core and the TUI, builds the apps that changed since the
  last release (`scripts/changed`) and runs `scripts/publish`: it checks the signing key, version and commit, then
  creates release `v<n>` (and with it the tag) with `fastify.apk` + `version.json` (phone) and `fastify` +
  `update.json` (TUI). An app without changes gets the previous release's files again: its manifest still names the
  old version, so that app sees no update. A failed build of either app leaves no tag or release behind.
- Updates only install over the same signing key: repo secret `ANDROID_KEYSTORE_BASE64`, original in
  `~/.local/share/android/debug.keystore` on the VM. Secret `FASTIFY_LOGS_ENV_FILE` holds the log upload key (both apps).
- Manual install: <https://github.com/Rutger505/fastify/releases/latest/download/fastify.apk>.
- v186 and older look at `https://cdn.rutgerpronk.com/artifacts/fastify/version.json`, which stays at v187.
- Debug builds only update when built with `FASTIFY_UPDATE_URL=<base url>`.

Release notes: `scripts/release-notes` turns the `Merge <branch>: <description>` subjects on main
since the previous `v<versionCode>` tag that touch `mobile/` or `core/` into notes (each release has a tag;
TUI-only releases are left out). Gradle bundles all of
them as `assets/release-notes.json` (task `releaseNotes<Variant>`), publish copies the new version's
into `version.json` (`notes`, optional). The app shows them on the Home update card before
installing, in a dismissable "What's new" card after an update (every version since the last one
seen, `release_notes_seen` in the `settings` prefs; nothing on a fresh install) and in Settings → About.

`vergen` is pinned to 9.0.6 in `Cargo.lock`, because 9.1 breaks librespot-core 0.8's build script.

## Caveats

librespot is an unofficial client. Spotify protocol changes can break it, and using it is
against Spotify's terms of service.

## License

GPL-3.0 (see LICENSE). Song recognition (`core/src/shazam/`) is ported from [SongRec](https://github.com/marin-m/SongRec) (GPL-3.0).

# Fastify: agent notes

Cache-first Spotify for Rutger's phone and laptop, he is the only user. One librespot 0.8 Rust core, two apps:
- `core/`: Spotify + shared playback logic (`fastify-core`), used by both; `core/probe` test CLI, `core/bindgen` UniFFI, `core/vendor` patched librespot.
- `mobile/`: Android app, Kotlin/Compose over UniFFI (`com.rutger.fastify`, minSdk 35, target/compile 37). Notes: this file.
- `tui/`: Linux terminal app, command `fastify`, formerly fastui (own repo until Dec 2026, now archived). Notes: `tui/AGENTS.md`, read it before touching `tui/`; docs `tui/README.md`.

README = behaviour/spec per subsystem (Architecture, Cache-first startup, Connect, Jam, Pathfinder, UI rules, Logging, Log upload, Build, Updates): read the section you touch, update it when behaviour changes; this file = where and how to change things. `plan.md`: "Later", "Not doing" (don't build those), "Already there".

## Commands

```bash
# from the repo root (workspace: fastify-core, fastify-tui, fastify-probe, uniffi-bindgen)
cargo clippy -q -p fastify-core -p fastify-probe -p fastify-tui --all-targets --message-format=short --color=never
cargo test -q -p fastify-core -p fastify-tui   # unit tests in #[cfg(test)] modules, offline (fixtures in core/testdata/)
cargo test -q -p fastify-core playback::       # one module or name substring
cargo run -q -p fastify-probe -- <data-dir> <cmd>   # core against the real account, see Testing
# from mobile/; new worktree: echo "sdk.dir=$HOME/.local/share/android-sdk" > local.properties (gitignored, else "SDK location not found")
# (Gradle runs core/build-android.sh via cargoBuild<Variant>: .so + Kotlin bindings)
./gradlew -q assembleDebug                     # FASTIFY_ABIS="arm64-v8a x86_64" for the emulator (default arm64-v8a)
./gradlew -q :app:compileDebugKotlin           # Kotlin compile check (still builds the core)
./gradlew -q assembleRelease                   # app/build/outputs/apk/release/app-release.apk
./gradlew -q lint                              # not part of release builds (checkReleaseBuilds = false)
```

- No `cargo fmt`: no rustfmt config and the code isn't rustfmt-formatted (it would rewrite nearly every file). No ktlint either. Format by hand like the surrounding code (long lines are fine).

## Map

Core (`core/src/`):
- `lib.rs` `FastifyCore`: the only object Kotlin calls; `#[uniffi::export] impl` = API, plain `impl` = `with_session`/`with_jam` helpers + Rust-only debug fns for the probe. `grep -n 'pub .*fn' core/src/lib.rs` instead of reading it. Also UniFFI records `CastLogin`, `JamEvent`, `CatalogSearch`, `AudioCacheStats` + re-exports.
- `library.rs`: reads over spclient: `rootlist`, `playlist_tracks`, `liked_tracks`/`saved_albums` (`collection_set`), `search_tracks`, `recently_played`, `autoplay`, `hydrate_tracks` (extended metadata); records `TrackInfo`, `PlaylistInfo`, `AlbumInfo`, `ArtistInfo`, `ArtistRef`, `PlayedContext`; `image_url`.
- `edit.rs`: writes: playlist create/rename/add/remove (`playlist4` changes), `remove_from_library` (rootlist), `set_liked`/`set_followed`/`set_album_saved` (`collection_write`). `collab.rs`: collaborators, invite link, profiles (`UserProfile`, `PlaylistCollab`).
- `catalog.rs`: `artist` → `ArtistPage`, `album` → `AlbumPage`, `new_releases`, `followed_artist_ids`, `artists` (batched ARTIST_V4 headers). `pathfinder.rs`: web GraphQL (`query`, hash scraping, `artist_overview`, `search_catalog`, `made_for_you`).
- `keystore.rs` `KeyStore`: track → file id + audio key (`files/keys/`, also `device_id`). `audio_cache.rs`: usage scan/record, shrink check, downloads migration. `stream.rs` `TrackStream`: decrypted Ogg for ExoPlayer, `normalisation`, `warm` (trim start ranges), finishes the download on drop.
- `connect.rs` `Hub`: dealer, cluster, `ConnectRequest`/`IncomingRequest` (in), `RemoteCommand`/`command`/`transfer` (out), `RemoteState`/`RemoteDevice`/`RemoteTrack`, published `LocalPlayer` (`state_request`, `player_state`). `reconnect.rs`: session reconnect gate/backoff.
- `jam.rs`: social-connect (`start`, `join`, `leave`, `kick`, `status`, `set_broadcast`, `resolve`, join requests, `JamInfo`/`JamStatus`/`NearbyJam`). `cast.rs`: CASTV2 launch + login of Spotify on a Chromecast.
- `lyrics.rs`: Spotify → LRCLIB → Musixmatch, cache `Store`. `names.rs` `DisplayNames`: owner display names, disk cache + bounded fetching (`resolve`). `normalisation.rs`: header parse + `normalisation_gain`. `shazam/`: recognition (SongRec port). `applog.rs`: `LogSink`, `set_log_debug`, level filters, `body_snippet`. `logupload.rs`: log upload body (lines after the marker), object key with caller's prefix, debounce/limits (`log_upload_delay`), S3 error text; `sigv4.rs`: SigV4 signing (README "Log upload"). Both `pub`: the TUI calls them from Rust (`log_upload_prepare_files`). `error.rs` `CoreError` (Kotlin `CoreException`).
- `playback/` (shared with the TUI): `rules.rs` pure decisions exported to Kotlin (`shuffled_order`, `queued_insert_index`, `autoplay_due`/`autoplay_request`, `playback_error`, `plan_set_queue`, `moved_origin`, `skip_target`, `live_trim_action`, …); `queue.rs` full `Queue` model (the TUI only, `SavedQueue` = the TUI `queue.json`); `remote.rs` `Remote` (controlling another device/Jam: target, `RemoteAction` → commands, transfers; pure) + `remote_control.rs` `RemoteControl` (its send queue + `RemoteView` for Kotlin; the TUI uses the fns); `receiver.rs` `ConnectReceiver` (request loop, replies, `needs_publish`); `history.rs` `TrackHistoryStore`, `CollectionHistoryStore`, `ShuffleStore`, `merge_recently_played`; `model.rs` `ContextRef`/`ContextInfo`; `store.rs` `read_json`/`write_json` (atomic, unique tmp per write).

Rest of `core/`:
- `probe/src/main.rs`: `fastify-probe` CLI; usage at the top, all commands = `match cmd` arms in `main` (+ `run`, `jam`).
- `bindgen/`: `uniffi-bindgen` binary; `build-android.sh`: cargo-ndk build + Kotlin bindings (package `com.rutger.fastify.core`, generated at build time, not in git; `core/uniffi.toml`).
- `vendor/librespot-core`, `vendor/librespot-audio`: patched copies via `[patch.crates-io]`, see Pitfalls.

App (`mobile/app/src/main/java/com/rutger/fastify/`):
- `AppContainer.kt`: manual DI, every long-lived object `by lazy` (cheap start); file names under `filesDir`; `warmUp`, `logout`. `FastifyApp.kt` (`Context.container`, Coil). `auth/AuthManager.kt`: OAuth PKCE, loopback redirect, first librespot login.
- `data/LibraryRepository.kt`: every library call; `swr(key)` = snapshot then network → `Flow<Loadable<T>>`, `cached*()` for the first frame, likes/follows state, playlist edits, `toTrack`/`toCollection` mappers. `Models.kt`: `@Serializable` UI/snapshot models (`Track`, `Collection`, `HomeData`, `ArtistPageData`, `Loadable`). `SnapshotStore.kt`: `filesDir/snapshots/<key>.json`; `refresh` (fetch, again when an edit overtook it), `update` (local edit). `AtomicFile.kt`: `File.writeAtomic`.
- `data/` stores: `PlayHistory` (`history.json`), `ContextHistory` (`played_contexts.json`), `TrimStore` (`trims.json`), `SearchHistory`, `ShazamHistory`, `Unplayable` (prefs), settings `AudioCacheSettings`, `NormalisationSettings`, `JamSettings`; `CacheDirs` (audio + Coil cache roots in `noBackupFilesDir`, one-time move out of `cacheDir`).
- `playback/PlaybackService.kt`: MediaSessionService + ExoPlayer: queue restore/save, shuffle order, history cap, repeat rounds, autoplay, errors, prefetch, moving upcoming tracks (`arrangeUpcoming`); wires `ConnectTarget`, `JamAwarePlayer`, `ConnectRemotePlayer`, `FocusGuard`, `PlaybackLog`.
- `playback/` audio path: `SpotifyDataSource` → `StreamPool` (reuse on seek) → core `open_track`; `Prefetcher`; `Trim.kt` `TrimmingMediaSourceFactory`; `Normalisation.kt` (`GainProcessor`, `NormalisingRenderersFactory`); `MediaItems.kt` (`Track.toMediaItem`, extras: uid, origin, round, addedBy); `QueueRules.kt` (glue to core rules: `origin`, `addQueued`, `seekToPreviousInHistory`); `QueueStore.kt` `SavedQueue` (Android `queue.json`); `ShuffleStore`, `AppendingShuffleOrder`, `ContextTitles`.
- `playback/PlayerConnection.kt`: UI handle (MediaController), `PlayerUiState`, `play`/`next`/`addToQueue`/`transferTo`…, routes to `ConnectRemote` while remote.
- Connect: `ConnectTarget` (phone as Connect device: `ConnectReceiver` loop, `execute`, `publish`), `ConnectRemote` (core `RemoteControl` as flows, metadata, volume), `ConnectRemotePlayer` (session player while remote). Jam: `JamController` (state + actions, `redirect`), `JamAwarePlayer`, `JamNearbyHost` (auto-invite broadcast, join requests), `NearbyJamScanner` (mDNS/cluster tokens), `BleSocialRadar`. Cast: `CastScanner`, `CastConnector`. `FocusGuard`: resume after silent focus grabs.
- `ui/Nav.kt`: `FastifyNavHost` (routes, bottom tabs home/search/shazam, MiniPlayer, transitions), `Navigator` (`openCollection`, `openArtist`, …). `ui/Motion.kt` `fast()`/`ANIM_MS`. `MainActivity.kt`: Jam/nearby invite links. `LoginScreen.kt`, `theme/Theme.kt`.
- `ui/screens/`: one file per screen (`HomeScreen`, `LibraryScreen`, `CollectionScreen`, `ArtistScreen`, `SearchScreen`, `PlayerScreen` (+ `MiniPlayer`), `QueueSheet` (+ `DragReorder`: drag rows of a LazyColumn), `LyricsScreen`/`WordLyrics`, `ShazamScreen` (+ VM), `SettingsScreen` (+ VM), `DiagnosticsScreen`, `HistoryScreen`/`MadeForYouScreen`, `NewReleasesScreen`); `ViewModels.kt` (`SwrViewModel`, Home/Artist/Collection/Search VMs); `Sheets.kt` (`TrackMenu`, `TrackMenuSheet`, `FastifySheet`, `MenuItem`, `NameDialog`, `ConfirmDialog`, `AppContainer.write`); `DevicesSheet`, `JamSheet`, `JamBanners`, `CollaboratorsSheet` (+ VM); `Components.kt` (`TrackRow`, `LikeButton`, `CollectionRow`, `Artwork`, shelves); `LibraryItems.kt` (`playCollection`, cards); `ErrorCard`, `UpdateCard`, `ReleaseNotes.kt` (What's new, About).
- `update/`: `Updater` (check/download/install), `UpdateWorker` (2 h job), `UpdateReceiver` (install result), `ReleaseNotes` (bundled `assets/release-notes.json`). `diag/`: `AppLog` (+ `CoreSink`), `UiLog`, `NetworkLog`, `LogShare`, `Diagnostics` (probes), `LogUpload` (automatic S3 upload: warn/crash/manual triggers, prefs state, PUT, crash flag, retry worker; key via `BuildConfig.LOGS_*` from `build.gradle.kts`).

- Release scripts in `scripts/`: `version-code`, `release-notes` (per app), `changed` (does an app need a new build), `publish` (one release, both apps).

## Data flow

- Play: screen → `playCollection`/`PlayerConnection.play` → MediaController → `PlaybackService` ExoPlayer (session player = `JamAwarePlayer`) → `TrimmingMediaSourceFactory` → `SpotifyDataSource` → `StreamPool` → `FastifyCore::open_track` → `TrackStream` (key from `KeyStore`, file from librespot cache or CDN). Gain: `NormalisingRenderersFactory`. Next 3 tracks: `Prefetcher` → `prefetch`. Queue saved to `queue.json`, restored paused on service start.
- Queue decisions: `PlaybackService`/`ConnectTarget` ask core `playback::rules` (via `QueueRules.kt` and direct calls); next/previous/repeat are ExoPlayer's own.
- Library: screen → `viewModel { XViewModel(c.library) }` → `LibraryRepository.swr` (snapshot read sync for the first frame, then core call over `with_session` → library/catalog/pathfinder) → snapshot written → `Loadable` (stale data + error on failure).
- Connect in: dealer → `connect::Hub` → `ConnectReceiver.next_request` → `ConnectTarget.execute` on ExoPlayer → `complete` (reply); local changes → `ConnectTarget.publish` → `receiver.publish` → cluster.
- Connect out: `PlayerConnection` (remote on) → `ConnectRemote` → core `RemoteControl` (`command`/`transfer` → `run` loop → server); state via its `watch` loop → `view()` → `ConnectRemote.render` → UI + `ConnectRemotePlayer`.
- Jam: `JamController` → `jam_*` (core `jam.rs`, `with_jam`); updates via `jam_watch`/`jam_social_watch`; guest controls → `JamAwarePlayer` → `JamController.redirect` → `jam_command`, coming back as Connect commands.
- Updates: `UpdateWorker`/foreground → `Updater.check` (`version.json`) → download + sha256 → PackageInstaller → `UpdateReceiver`; UI `UpdateCard`.

## Recipes

- **Core API for Kotlin**: Spotify call in the right module (reads `library.rs`, writes `edit.rs`, pages `catalog.rs`, GraphQL `pathfinder.rs`, playlist sharing `collab.rs`) → `pub async fn` in the exported `impl FastifyCore` through `with_session` (Jam/Connect device needed: `with_jam`) → new types `#[derive(uniffi::Record)]`/`uniffi::Enum`, errors `CoreError` → probe arm + usage line → try it with the probe → Gradle build regenerates bindings (Kotlin: camelCase, async = `suspend`) → `LibraryRepository` method (`timed`, snapshot via `swr`) → VM/screen. Test: unit test on the parser (JSON fixture in `core/testdata/` like `artist_overview.json`), probe.
- **New screen data / screen**: model in `Models.kt` (`@Serializable`, new fields with defaults) + mapper in `LibraryRepository.kt` → `swr("<key>")` + `cached*` → `SwrViewModel` subclass in `ViewModels.kt` → `ui/screens/XScreen.kt` → `composable("x")` in `FastifyNavHost` + `Navigator.openX` (`go()` keeps the tab stack; full-screen routes in `fullScreen`) → README if user-visible.
- **Track menu item**: `TrackMenuSheet` in `Sheets.kt` (`MenuItem`; sub page = `MenuPage` value; needs row context → `TrackMenu` field, set where screens build `TrackMenu(...)`) → write through `AppContainer.write(context, what, done) { … }` (toast + log) → `LibraryRepository`. Playlist/album actions: `CollectionScreen.kt`. Other sheets: `FastifySheet` wrapper.
- **Setting**: class in `data/` on prefs `"settings"` with a `StateFlow` + `AppLog.i` on change (like `NormalisationSettings`) → lazy in `AppContainer` → `XSection(c)` in `SettingsScreen.kt` → consumer collects the flow; core-side value → exported setter (like `set_audio_cache_limit`) → README Architecture "Settings".
- **Queue/playback rule**: pure fn in `playback/rules.rs` (`#[uniffi::export]`, unit tests) + same behaviour in `queue.rs` for the TUI → call from `PlaybackService` (own queue), `ConnectTarget` (Connect edits), `JamAwarePlayer` → new saved state = defaulted field in `SavedQueue` (`QueueStore.kt`). Test `cargo test -q -p fastify-core playback::`, then emulator.
- **Connect receiver behaviour**: parsing/hydration in `connect.rs` (`to_request`, `load_from_*`), reply/publish rules in `playback/receiver.rs` → `ConnectTarget.execute` arm. A new `ConnectRequest` variant breaks the TUI's exhaustive match: adapt there too. Test: probe `target` + `connect`/`cmd` from a second probe dir.
- **Controlling other devices**: `RemoteAction` + arm in `Remote::command` (playback/remote.rs, unit tests; new wire command: `RemoteCommand` variant + `command_json` in connect.rs) → `ConnectRemote` method → `PlayerConnection` remote branch (+ `ConnectRemotePlayer` for system buttons); the TUI: `Control` → `control_remote`. Test: probe `remote <device> <step>...` against a `target` in a second dir.
- **Jam**: core `jam.rs` + `jam_*` in lib.rs → `JamController` (`run(label, cause)` logs the change) → `JamSheet`/`JamBanners`; nearby: `JamNearbyHost`, `NearbyJamScanner`, `BleSocialRadar`. Test: probe `jam …` (Testing rules).
- **Persisted file**: core-owned (`playback/history.rs` stores, `store::read_json`/`write_json`) or Kotlin store in `data/` (`Json { ignoreUnknownKeys = true }`), path in `AppContainer`. Kotlin writes: `File.writeAtomic`. Old files must stay readable: new fields defaulted, never rename keys.
- **Logging**: Kotlin `AppLog.i/d/w/e` (`repeated = true` in loops), taps `UiLog.tap`, player calls inside `PlaySource.with(source)`; core `log::info!`/`debug!` (levels in `applog.rs` `max_level`/`file_level`), HTTP errors with `body_snippet`. Every written `w`/`e` line triggers a log upload (`AppLog.async` → `LogUpload.trigger(WARN)`, README "Log upload"): failures are `w`/`e`, routine stays `i`/`d`.
- **librespot patch**: edit `core/vendor/librespot-{core,audio}/src/…`, mark `// FASTIFY PATCH: <why>`, add it to the Pitfalls list here.
- **Release**: see Release.

## Rules

- **Both apps**: a feature or fix Rutger asks for goes into `mobile/` AND `tui/` in the same branch, with the behaviour in `core/`. Only one app when he says so or it can't exist there (BLE, widgets, vim keys): then say so in the reply.
- **Merge to main**: no PRs, never commit on `main` itself: branch in a worktree `../fastify-<name>`, commit there, then in the main checkout `git pull --ff-only && git merge --no-ff <branch> && git push` with subject `Merge <branch>: <what changed, for users>` (`-m`): `scripts/release-notes` turns those subjects into the in-app release notes; merges without `: <description>` are left out.
- **License GPL-3.0** (LICENSE); `core/src/shazam/` is ported from SongRec (GPL-3.0).
- **Spotify logic lives in Rust**, UI + playback in Kotlin. Playback behaviour goes into core `playback/` (both apps use it), never Kotlin only.
- **UI text English only.** Rutger's label examples may be Dutch ("Door Spotify samengesteld"): use the English equivalent ("Made for you").
- **Errors**: show real errors in the UI (status, message), no polished copy.
- **Logging**: README "Logging": INFO one line per external event incl. play/skip source, loops `repeated = true`, periodic/per-attempt = DEBUG, no silent drops (log why a Connect request/event is ignored), never tokens/credentials/private URLs.
- **Animations** max 150 ms: `fast()` / `ANIM_MS` from `ui/Motion.kt` for every animationSpec, never Compose/Material defaults. Transitions slide (also predictive back), no scaling. README "UI rules".
- **Docs**: behaviour change → README section. Moving/renaming a module, file or key type → update Map/Recipes here in the same change.

## Testing

- No Kotlin tests: testable logic goes into the core (unit tests per module; parser fixtures in `core/testdata/`).
- `fastify-probe <data-dir> …` = the core against Rutger's real account without an emulator (`run` = every library call the app makes, `req`/`raw` any spclient call, `pf` pathfinder). Ask first before: starting/ending a Jam, broadcast on/off, accepting/rejecting join requests, rootlist/playlist edits, like/follow, anything that starts/stops playback on his PC.
- Connect/Jam: two probe data dirs (copy `credentials/`, own `keys/device_id`; README "Spotify Connect"). A malformed track uri in the cluster 400s every player registration (`INVALID_TRACK_URI`, fastify#24): build Connect track uris only via `playback::rules::track_uri`; recovery: play anything in the official app.
- Emulator: debug build with `FASTIFY_ABIS="arm64-v8a x86_64"`. Updater locally: debug build with `FASTIFY_UPDATE_URL=http://10.0.2.2:<port>/` + `python3 -m http.server` on 127.0.0.1.
- **No USB/adb to the phone.** Logs come from in-app Share logs (Home → Settings → Diagnostics).

## Release

- `versionCode` = previous release tag + 1 (`scripts/version-code`); version shown as `v<versionCode>`.
- **Every push to main that changes an app is a release** (paths in `.github/workflows/release.yml`): `mobile/` updates the phone, `tui/` the laptop, `core/` or `Cargo.lock` both. Merge only checked builds, then check that the run is green. GitHub Actions compares with the last release (`scripts/changed`), tests, builds what changed and runs `scripts/publish`: GitHub release + tag `v<n>` with `fastify.apk` + `version.json` and `fastify` + `update.json`; an app without changes keeps its previous files and manifest. One failed build = no release for either. Release notes = merge subjects since the previous tag, the phone only shows those touching `mobile/` or `core/`. Both apps update from the latest release (README "Updates", `tui/README.md` "Updates").
- `git fetch --tags` before a local build: CI makes the tags, and the version comes from them.
- Signing key: repo secret `ANDROID_KEYSTORE_BASE64`, original `~/.local/share/android/debug.keystore`. Losing it breaks updates (reinstall needed).

## Pitfalls

- `core/vendor/librespot-audio` **FASTIFY PATCH**: `pub use range_set::Range` (`TrackStream::warm`, download-complete check). Re-vendor on a librespot upgrade.
- `core/vendor/librespot-core` **FASTIFY PATCH**es (grep; re-check all on a librespot upgrade): Android reports as Linux (else login5/client-token fail, empty home), dealer reconnect after a failed url/token fetch, plain-JSON dealer pushes, cache `set_size_limit` + vanished files in prune, error body snippet in `StatusCode`, `RequestOptions::once()` (no retries for non-idempotent writes), `RequestOptions::no_query()` (no product/country/salt params: social-connect token/resolve 404s on them), quick-xml 0.41 instead of 0.38 (security). Keep them.
- `vergen` pinned to 9.0.6 in `Cargo.lock` (9.1 breaks librespot build.rs). Don't `cargo update` it.
- Kotlin only sees core changes after a Gradle build (bindings come from the compiled `.so`).
- On-disk formats must stay readable: `history.json`, `played_contexts.json`, `shuffle.json` (core stores), Android `queue.json` (`SavedQueue`), `trims.json`, the TUI's `queue.json` (`queue.rs`). Snapshots that fail to parse are deleted (empty first frame until the network answers): new model fields need defaults.

## Spotify pitfalls

- Desktop client id `65b708073fc0480ea92a077233ca87bd` (`KEYMASTER_CLIENT_ID`). **Web API (api.spotify.com) always 429s: never use it.**
- Library/search in `library.rs` over the librespot session: playlists = rootlist, tracks = `get_playlist`, liked + albums = POST `/collection/v2/paging` set `collection` (fallback context-resolve `spotify:user:<u>:collection`), followed artists = set `artist`; writes (like, follow, save album) = POST `/collection/v2/write`, metadata = extended-metadata `TRACK_V4`/`ALBUM_V4`, search = context-resolve `spotify:search:<q+words>` (tracks; albums/playlists/artists via pathfinder `searchDesktop`). Covers: `https://i.scdn.co/image/<hex id>`.
- Collaborators in `collab.rs`: collaborative = playlist4 `UPDATE_LIST_ATTRIBUTES` (`/playlist/v2/playlist/<id>/changes`); members = GET `/playlist-permission/v1/playlist/<id>/permission/members` (`memberPermissions`, owner not in it); invite = POST `.../permission-grant` `{"permission":{"permissionLevel":"CONTRIBUTOR"},"ttlMs":…}` → `token` → `open.spotify.com/playlist/<id>?pt=<token>`, no token when base level already CONTRIBUTOR (collaborative on: plain link); remove = DELETE `.../permission/member/user/<u>` (200 also for non-members); members can't be added directly (403), only via invite. Names: `/user-profile-view/v3/profile/<u>`.
- Recently played tracks are Fastify's own history (`filesDir/history.json`). Recently played playlists/albums/artists (Home top list, Recent sort; the app resolves only playlists/albums/liked): spclient GET `/recently-played/v3/user/<u>/recently-played` (any device) merged with Fastify's own `played_contexts.json`. Spotify keeps deleted own playlists in there: `merge_recently_played` leaves out own playlists missing from the rootlist. Probe: `recent`.

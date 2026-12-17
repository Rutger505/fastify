# Fastify: agent notes

Cache-first Spotify client for Android: Kotlin/Compose app (`android/`) + librespot Rust core (`rust/core`) via UniFFI. Architecture, Connect, Jam, Pathfinder, logging, updates, build: see README. Rutger is the only user.

## Rules

- **Merge to main**: no PRs, never commit on `main` itself: branch in a worktree `../fastify-<name>`, commit there, then in the main checkout `git pull --ff-only && git merge --no-ff <branch> && git push` with subject `Merge <branch>: <what changed, for users>` (`-m`): that text becomes the in-app release notes; merges without `: <description>` are left out.
- **License GPL-3.0** (LICENSE); `rust/core/src/shazam/` is ported from SongRec (GPL-3.0).
- **UI text English only.** Rutger's label examples may be Dutch ("Door Spotify samengesteld"): use the English equivalent ("Made for you").
- **Errors**: show real errors in the UI (status, message), no polished copy.
- **Logging**: follow README "Logging" (INFO one line per external event incl. play/skip source, loops `repeated = true`, periodic/per-attempt = DEBUG, no silent drops).
- **Animations** max 150 ms: `fast()` / `ANIM_MS` from `ui/Motion.kt` for every animationSpec, never Compose/Material defaults. Transitions slide (also predictive back), no scaling. README "UI rules".
- **No USB/adb to the phone.** Logs come from in-app Share logs (Home → Settings → Diagnostics).
- **Connect/Jam tests**: never start/stop Rutger's PC playback or a real Jam on his account without asking; use two probe dirs (README "Spotify Connect").

## Layout

- `rust/core`: librespot 0.8 session, login, key store, CDN fetch/decrypt, audio cache (cache only, LRU by last play, limit in Settings; README "Architecture"), prefetch, spclient, Connect, Jam. `rust/build-android.sh` builds the .so + Kotlin bindings (Gradle task `cargoBuild<Variant>`).
- `rust/core/src/playback/`: queue model, play order/autoplay/Connect queue rules, history, Connect receiver, shared with fastui (git dep). ExoPlayer holds Android's queue and asks `rules.rs` (glue: `playback/QueueRules.kt`); fastui uses `Queue`. Behaviour changes go there, never in Kotlin only. On-disk formats (`history.json`, `played_contexts.json`, `shuffle.json`, fastui's `queue.json`) must stay readable.
- `rust/probe`: `fastify-probe <data-dir> …`, exercises the core against a real account without an emulator (`run` = every library call the app makes; usage at top of `src/main.rs`).
- `android/`: app `com.rutger.fastify`, minSdk 35, target/compile 37.
- `rust/vendor/librespot-core`: **FASTIFY PATCH**es (grep): Android reports as Linux (else login5/client-token fail, empty home), dealer reconnect, plain-JSON dealer pushes, cache `set_size_limit` + vanished files in prune, error body snippet in `StatusCode`, `RequestOptions::once()` (no retries for non-idempotent writes), `RequestOptions::no_query()` (no product/country/salt params: social-connect token/resolve 404s on them). Keep them.
- `vergen` pinned to 9.0.6 in `Cargo.lock` (9.1 breaks librespot build.rs). Don't `cargo update` it.

## Release

- `versionCode` = previous release tag + 1 (`android/scripts/version-code`); version shown as `v<versionCode>`.
- Commit + push first, then `android/scripts/publish` (from the main checkout; tags `v<versionCode>`, release notes = merge subjects since the previous tag): uploads `fastify-<versionCode>.apk`, `fastify.apk`, then `version.json`, verifies each by sha256. Refuses dirty builds, non-newer versions, APKs not built from HEAD, unpushed HEAD, a second publish at the same time (flock); claims the tag on origin before uploading. App auto-updates from `version.json` (README "Updates").
- **Never copy APKs to the CDN by hand**: the app wouldn't see the new version.
- **Never upload debug APKs** (~85 MB) to the CDN: large uploads OOM the SeaweedFS VM. Test the updater locally: debug build with `FASTIFY_UPDATE_URL=http://10.0.2.2:<port>/` + `python3 -m http.server` on 127.0.0.1.
- Signing key `~/.local/share/android/debug.keystore`: losing it breaks updates (reinstall needed).

## Spotify pitfalls

- Desktop client id `65b708073fc0480ea92a077233ca87bd` (`KEYMASTER_CLIENT_ID`). **Web API (api.spotify.com) always 429s: never use it.**
- Library/search in `rust/core/src/library.rs` over the librespot session: playlists = rootlist, tracks = `get_playlist`, liked + albums = POST `/collection/v2/paging` set `collection` (fallback context-resolve `spotify:user:<u>:collection`), followed artists = set `artist`; writes (like, follow) = POST `/collection/v2/write`, metadata = extended-metadata `TRACK_V4`/`ALBUM_V4`, search = context-resolve `spotify:search:<q+words>` (tracks; albums/playlists/artists via pathfinder `searchDesktop`). Covers: `https://i.scdn.co/image/<hex id>`.
- Collaborators in `rust/core/src/collab.rs`: collaborative = playlist4 `UPDATE_LIST_ATTRIBUTES` (`/playlist/v2/playlist/<id>/changes`); members = GET `/playlist-permission/v1/playlist/<id>/permission/members` (`memberPermissions`, owner not in it); invite = POST `.../permission-grant` `{"permission":{"permissionLevel":"CONTRIBUTOR"},"ttlMs":…}` → `token` → `open.spotify.com/playlist/<id>?pt=<token>`, no token when base level already CONTRIBUTOR (collaborative on: plain link); remove = DELETE `.../permission/member/user/<u>` (200 also for non-members); members can't be added directly (403), only via invite. Names: `/user-profile-view/v3/profile/<u>`.
- Recently played tracks are Fastify's own history (`filesDir/history.json`). Recently played playlists/albums (Home top list, Recent sort): spclient GET `/recently-played/v3/user/<u>/recently-played` (any device) merged with Fastify's own `played_contexts.json`. Probe: `recent`.

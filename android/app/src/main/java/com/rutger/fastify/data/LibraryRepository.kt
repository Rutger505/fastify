package com.rutger.fastify.data

import com.rutger.fastify.core.AlbumInfo
import com.rutger.fastify.core.ArtistInfo
import com.rutger.fastify.core.FastifyCore
import com.rutger.fastify.core.Lyrics
import com.rutger.fastify.core.PlayedContext
import com.rutger.fastify.core.PlaylistCollab
import com.rutger.fastify.core.PlaylistInfo
import com.rutger.fastify.core.TrackInfo
import com.rutger.fastify.diag.AppLog
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.filter
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.merge
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.flow.flowOn
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.sync.withPermit
import kotlinx.coroutines.withContext
import kotlinx.serialization.KSerializer
import kotlinx.serialization.builtins.ListSerializer
import kotlinx.serialization.builtins.serializer

/**
 * Stale-while-revalidate access to the library. Everything comes from Spotify's internal APIs
 * through the librespot session (the public Web API 429s for our client id).
 * Recently played tracks are Fastify's own play history ([PlayHistory]); recently played
 * playlists/albums come from Spotify's recently-played service plus [ContextHistory].
 */
class LibraryRepository(
    private val core: () -> FastifyCore,
    private val store: SnapshotStore,
    private val contextHistory: () -> ContextHistory,
) {
    /** Cache keys whose snapshot changed locally (playlist edits, likes, home): screens re-read them. */
    private val _changes = MutableSharedFlow<String>(extraBufferCapacity = 16)
    val changes: SharedFlow<String> = _changes

    private val _likedIds = MutableStateFlow<Set<String>?>(null)

    /** Ids in Liked Songs, from the last known liked list; null = unknown, not "nothing liked" ([loadLiked]). */
    val likedIds: StateFlow<Set<String>?>
        get() {
            if (_likedIds.value == null) {
                cachedTracks(Collection.Liked)?.let { list -> _likedIds.value = list.mapTo(HashSet()) { it.id } }
            }
            return _likedIds
        }

    private val _followedIds = MutableStateFlow(store.read(FOLLOWED_ARTISTS, IDS)?.toSet())
    private val followedIdsLoaded = java.util.concurrent.atomic.AtomicBoolean(false)

    /** Ids of followed artists: snapshot, then fresh once per process ([loadFollowedIds]); null = unknown. */
    val followedIds: StateFlow<Set<String>?> = _followedIds

    fun cachedHome(): HomeData? = store.read(HOME, HomeData.serializer())

    fun home(): Flow<Loadable<HomeData>> = swr(HOME, HomeData.serializer(), ::fetchHome)

    fun cachedNewReleases(): List<Collection>? = store.read(NEW_RELEASES, COLLECTIONS)

    fun newReleases(): Flow<Loadable<List<Collection>>> = swr(NEW_RELEASES, COLLECTIONS) {
        timed("new releases") { core().newReleases(NEW_RELEASE_DAYS.toUInt()) }.map { it.toReleaseCollection() }
    }

    fun cachedTracks(c: Collection): List<Track>? =
        if (c.kind == CollectionKind.ARTIST_LIKED) likedByArtist(c.id) else store.read(c.cacheKey, TRACKS)

    /** Liked snapshot, unless it predates [Track.artistRefs] (can't filter by artist: treat as missing). */
    private fun cachedLikedWithArtists(): List<Track>? =
        cachedTracks(Collection.Liked)?.takeIf { list -> list.isEmpty() || list.any { it.artistRefs.isNotEmpty() } }

    /**
     * Liked Songs where [artistId] is one of the track's artists (own tracks + features), newest
     * like first. Filters the Liked snapshot, no network; null = no usable snapshot.
     */
    fun likedByArtist(artistId: String): List<Track>? {
        val liked = cachedLikedWithArtists() ?: return null
        return liked.filter { t -> t.artistRefs.any { it.id == artistId } }
            .also { AppLog.d("Library", "liked by artist $artistId: ${it.size} of ${liked.size} liked tracks") }
    }

    /** [likedByArtist], again on every Liked Songs change (like/unlike here or elsewhere, refresh). */
    fun observeLikedByArtist(artistId: String): Flow<List<Track>?> =
        merge(likedIds, changes.filter { it == Collection.Liked.cacheKey })
            .map { likedByArtist(artistId) }
            .flowOn(Dispatchers.IO)

    private val likedLoading = java.util.concurrent.atomic.AtomicBoolean(false)
    @Volatile private var likedFetchedAt = 0L

    private val _likedError = MutableStateFlow<String?>(null)

    /** Why the last [loadLiked] failed; null = not failed. */
    val likedError: StateFlow<String?> = _likedError

    /**
     * Fetches Liked Songs unless that happened in the last [LIKED_MAX_AGE_MS], also with a snapshot:
     * likes from other devices would otherwise stay unseen until the Liked Songs screen is opened.
     * Failures keep the snapshot and are retried on the next call.
     */
    suspend fun loadLiked(source: String) = withContext(Dispatchers.IO) {
        if (System.currentTimeMillis() - likedFetchedAt < LIKED_MAX_AGE_MS) return@withContext
        if (!likedLoading.compareAndSet(false, true)) return@withContext
        AppLog.i("Library", "loading Liked Songs for $source, known ids: ${likedIds.value?.size ?: "none"}")
        _likedError.value = null
        try {
            refreshLiked()
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            _likedError.value = "${e.javaClass.simpleName}: ${e.message}"
            AppLog.w("Library", "loading Liked Songs for $source failed, keeping ${likedIds.value?.size ?: "no"} known ids", e)
        } finally {
            likedLoading.set(false)
        }
    }

    private suspend fun refreshLiked() = updateSnapshot(Collection.Liked.cacheKey, fetchTracks(Collection.Liked))

    private val _playlistArtwork = MutableStateFlow<Map<String, List<String?>>>(emptyMap())

    /** 2x2 cover urls fetched this process, by playlist id. Rows observe this for late arrivals. */
    val playlistArtwork: StateFlow<Map<String, List<String?>>> = _playlistArtwork

    /** Caps concurrent cover fetches; only composed (visible) rows wait for a permit. */
    private val artworkPermits = Semaphore(ARTWORK_PARALLEL)

    /** Cover urls from the artwork snapshot (memory after the first read), or null. */
    fun cachedPlaylistArtwork(c: Collection): List<String?>? =
        _playlistArtwork.value[c.id] ?: store.read(playlistArtworkKey(c), TRACKS)?.map { it.imageUrl }

    /**
     * First four album covers for playlist artwork: snapshot, else the cached track list, else only
     * these four tracks from the network. Cancelled when the caller (a row) leaves the screen.
     */
    suspend fun loadPlaylistArtwork(c: Collection): List<String?> = withContext(Dispatchers.IO) {
        cachedPlaylistArtwork(c)?.let { return@withContext it }
        val firstTracks = cachedTracks(c)?.take(4)
            ?: artworkPermits.withPermit {
                timed("playlist cover ${c.id}") { core().playlistCoverTracks(c.id) }.map { it.toTrack() }
            }
        store.write(playlistArtworkKey(c), TRACKS, firstTracks)
        val urls = firstTracks.map { it.imageUrl }
        _playlistArtwork.update { it + (c.id to urls) }
        urls
    }

    /**
     * [revalidate] false: an artist's liked songs come from the Liked snapshot only (fetched when
     * there's none); other kinds always revalidate.
     */
    fun tracks(c: Collection, revalidate: Boolean = true): Flow<Loadable<List<Track>>> =
        if (c.kind == CollectionKind.ARTIST_LIKED) artistLikedTracks(c.id, revalidate) else swr(c.cacheKey, TRACKS) { fetchTracks(c) }

    private fun artistLikedTracks(artistId: String, revalidate: Boolean) = flow {
        val cached = likedByArtist(artistId)
        if (cached != null && !revalidate) {
            emit(Loadable(cached, refreshing = false))
            return@flow
        }
        emit(Loadable(cached, refreshing = true))
        try {
            refreshLiked()
            emit(Loadable(likedByArtist(artistId), refreshing = false))
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            AppLog.w("Library", "refresh liked songs for artist $artistId failed", e, repeated = true)
            emit(Loadable(cached, refreshing = false, error = "${e.javaClass.simpleName}: ${e.message}"))
        }
    }.flowOn(Dispatchers.IO)

    fun albumHeader(albumId: String): AlbumHeader? = store.read("albumheader_$albumId", AlbumHeader.serializer())

    fun cachedArtist(id: String): ArtistPageData? = store.read("artist_$id", ArtistPageData.serializer())

    fun artist(id: String): Flow<Loadable<ArtistPageData>> = swr("artist_$id", ArtistPageData.serializer()) {
        val a = timed("artist $id") { core().artist(id) }
        ArtistPageData(
            id = a.id,
            name = a.name,
            imageUrl = a.imageUrl,
            biography = a.biography,
            topTracks = a.topTracks.map { it.toTrack() },
            albums = a.albums.map { it.toCollection() },
            singles = a.singles.map { it.toCollection() },
            compilations = a.compilations.map { it.toCollection() },
            appearsOn = a.appearsOn.map { it.toCollection(showArtists = true) },
            playcounts = a.topPlaycounts.mapValues { it.value.toLong() },
            related = a.related.map { it.toArtistItem() }.distinctBy { it.id },
            // Core null = both sources failed: fall back to the cached followed ids, don't record.
            followed = a.followed ?: _followedIds.value?.contains(a.id),
            monthlyListeners = a.monthlyListeners?.toLong(),
            followers = a.followers?.toLong(),
            topCities = a.topCities.map { ArtistCityItem(it.city, it.country, it.listeners.toLong()) },
            headerImageUrl = a.headerImageUrl,
            gallery = a.gallery,
        ).also { page -> a.followed?.let { recordFollowed(page.id, it) } }
    }

    /** Fetches the followed artist ids once per process; later calls are no-ops. Failures keep the snapshot. */
    suspend fun loadFollowedIds() = withContext(Dispatchers.IO) {
        if (!followedIdsLoaded.compareAndSet(false, true)) return@withContext
        try {
            val ids = timed("followed artists") { core().followedArtistIds() }.toSet()
            _followedIds.value = ids
            store.write(FOLLOWED_ARTISTS, IDS, ids.toList())
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            followedIdsLoaded.set(false)
            AppLog.w("Library", "followed artists failed, keeping ${_followedIds.value?.size ?: "no"} cached ids", e)
        }
    }

    /** Follow or unfollow; throws the core's error. Updates the followed ids and the artist snapshot. */
    suspend fun setFollowed(artistId: String, name: String, followed: Boolean) = withContext(Dispatchers.IO) {
        val what = if (followed) "follow" else "unfollow"
        val start = System.currentTimeMillis()
        try {
            if (followed) core().followArtist(artistId) else core().unfollowArtist(artistId)
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            AppLog.w("Library", "$what artist $artistId ($name) from UI failed after ${System.currentTimeMillis() - start} ms", e)
            throw e
        }
        AppLog.i("Library", "$what artist $artistId ($name) from UI: ok in ${System.currentTimeMillis() - start} ms")
        recordFollowed(artistId, followed)
        cachedArtist(artistId)?.let { store.write("artist_$artistId", ArtistPageData.serializer(), it.copy(followed = followed)) }
    }

    /** Keep the followed id set in line with what an artist fetch or a follow call just told us. */
    private fun recordFollowed(artistId: String, followed: Boolean) {
        val ids = _followedIds.value ?: return
        if ((artistId in ids) == followed) return
        AppLog.d("Library", "followed ids: artist $artistId followed=$followed (was ${!followed})")
        val updated = if (followed) ids + artistId else ids - artistId
        _followedIds.value = updated
        store.write(FOLLOWED_ARTISTS, IDS, updated.toList())
    }

    /** Lyrics; the core caches them per track (including "none"), so a repeat needs no session. */
    suspend fun lyrics(trackId: String): LyricsData? = withContext(Dispatchers.IO) {
        store.removePrefix(LEGACY_LYRICS_PREFIX)
        val l = timed("lyrics $trackId") { core().lyrics(trackId) }
        l?.toData()
    }

    suspend fun search(query: String): SearchResults =
        SearchResults(tracks = timed("search '$query'") { core().searchTracks(query) }.map { it.toTrack() })

    /** Albums, playlists + artists for [query] (separate call: pathfinder, slower than track search). */
    suspend fun searchCatalog(query: String): SearchResults {
        val r = timed("catalog search '$query'") { core().searchCatalog(query) }
        return SearchResults(
            albums = r.albums.map { it.toCollection(showArtists = true) }.distinctBy { it.id },
            playlists = r.playlists.map { it.toCollection(showOwner = true) }.distinctBy { it.id },
            artists = r.artists.map { it.toArtistItem() }.distinctBy { it.id },
        )
    }

    /**
     * Shazam [pcm] (16 kHz mono) and map the hit to Spotify. tracks[0] is the best match: Shazam's own
     * Spotify link, else the first search hit whose title equals Shazam's, else the first hit. The rest
     * are other versions, with re-releases of the same title + artists dropped. Null = no match.
     */
    suspend fun shazam(pcm: ShortArray): ShazamResult? = withContext(Dispatchers.IO) {
        val m = timed("shazam ${pcm.size / 16000}s") { core().shazam(pcm.toList()) } ?: return@withContext null
        val linked = m.spotifyTrackId?.let { id -> runCatching { core().tracks(listOf(id)) }.getOrNull()?.map { it.toTrack() } }.orEmpty()
        val searched = runCatching { search("${m.title} ${m.artist.substringBefore(" & ").substringBefore(" feat")}").tracks }
            .getOrElse { if (linked.isEmpty()) throw it else emptyList() }
        val title = normalized(m.title)
        val ranked = linked + searched.filter { normalized(it.title) == title } + searched
        ShazamResult(m.title, m.artist, m.coverUrl, ranked.distinctBy { normalized(it.title) to normalized(it.artists) }.take(5))
    }

    /**
     * Playlists the user can add to: their own. Rootlist entries without an owner are ones
     * Spotify withholds metadata for (e.g. followed, then made private: 403), so not editable.
     */
    fun editablePlaylists(username: String?): List<Collection> =
        cachedHome()?.playlists.orEmpty().filter { username == null || it.owner == username }

    /** Adds the track unless it's already in the playlist (checked server-side). Returns whether it was added. */
    suspend fun addToPlaylist(playlist: Collection, track: Track): Boolean = withContext(Dispatchers.IO) {
        val start = System.currentTimeMillis()
        val added = try {
            core().playlistAdd(playlist.id, listOf(track.id)) > 0u
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            AppLog.w("Library", "add track ${track.id} to playlist ${playlist.id} failed after ${System.currentTimeMillis() - start} ms", e)
            throw e
        }
        AppLog.i("Library", "add track ${track.id} to playlist ${playlist.id}: ${if (added) "added" else "already in it"} in ${System.currentTimeMillis() - start} ms")
        cachedTracks(playlist)?.let { list -> if (list.none { it.id == track.id }) updateSnapshot(playlist.cacheKey, list + track) }
        added
    }

    /** Removes every copy of the track. Returns how many rows were removed. */
    suspend fun removeAllFromPlaylist(playlist: Collection, track: Track): Int = withContext(Dispatchers.IO) {
        val removed = timed("remove all ${track.id} from ${playlist.id}") { core().playlistRemoveAll(playlist.id, track.id) }
        cachedTracks(playlist)?.let { list -> if (list.any { it.id == track.id }) updateSnapshot(playlist.cacheKey, list.filter { it.id != track.id }) }
        removed.toInt()
    }

    /** Ids of [playlists] whose cached snapshot contains the track (instant, may be stale or missing). */
    fun cachedPlaylistsContaining(playlists: List<Collection>, track: Track): Set<String> =
        playlists.filterTo(mutableListOf()) { p -> cachedTracks(p)?.any { it.id == track.id } == true }.mapTo(HashSet()) { it.id }

    /** Ids of [playlists] that contain the track, fresh from Spotify. */
    suspend fun playlistsContaining(playlists: List<Collection>, track: Track): Set<String> = withContext(Dispatchers.IO) {
        timed("membership ${track.id} in ${playlists.size} playlists") {
            core().playlistsContaining(playlists.map { it.id }, track.id)
        }.toHashSet()
    }

    /** Remove one row: the [occurrence]-th copy of the track in the playlist as shown. */
    suspend fun removeFromPlaylist(playlist: Collection, track: Track, occurrence: Int) = withContext(Dispatchers.IO) {
        timed("remove ${track.id} from ${playlist.id}") {
            core().playlistRemove(playlist.id, track.id, occurrence.toUInt())
        }
        cachedTracks(playlist)?.let { list ->
            var seen = -1
            val index = list.indexOfFirst { it.id == track.id && ++seen == occurrence }
            if (index >= 0) updateSnapshot(playlist.cacheKey, list.toMutableList().apply { removeAt(index) })
        }
    }

    /**
     * Like or unlike, optimistic: [likedIds] changes right away and rolls back when the core call
     * fails (rethrown, the caller shows it). [source] is only for the log line.
     */
    suspend fun setLiked(track: Track, liked: Boolean, source: String) = withContext(Dispatchers.IO) {
        val what = if (liked) "like" else "unlike"
        val wasLiked = likedIds.value?.contains(track.id) == true
        likeWrites.incrementAndGet()
        likesInFlight.incrementAndGet()
        setLikedId(track.id, liked)
        val start = System.currentTimeMillis()
        try {
            // In tap order: like then a quick unlike must reach Spotify in that order.
            likeLock.withLock { core().setLiked(listOf(track.id), liked) }
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            setLikedId(track.id, wasLiked)
            AppLog.w("Library", "$what track ${track.id} from $source failed after ${System.currentTimeMillis() - start} ms, rolled back to liked=$wasLiked", e)
            throw e
        } finally {
            likesInFlight.decrementAndGet()
        }
        AppLog.i("Library", "$what track ${track.id} from $source: ok in ${System.currentTimeMillis() - start} ms")
        val cached = cachedTracks(Collection.Liked)
        if (cached == null) {
            // A snapshot of just this track would make every other liked track look not liked.
            AppLog.d("Library", "no Liked Songs snapshot to update after $what")
            return@withContext
        }
        val current = cached.filter { it.id != track.id }
        updateSnapshot(Collection.Liked.cacheKey, if (liked) listOf(track) + current else current)
    }

    private val likeWrites = java.util.concurrent.atomic.AtomicInteger()
    private val likesInFlight = java.util.concurrent.atomic.AtomicInteger()

    /** Refetches when a like/unlike ran meanwhile: the response may predate it and would undo it in the UI. */
    private suspend fun fetchLiked(): List<TrackInfo> {
        while (true) {
            val before = likeWrites.get()
            val inFlight = likesInFlight.get()
            val tracks = core().likedTracks()
            if (inFlight == 0 && likeWrites.get() == before) {
                likedFetchedAt = System.currentTimeMillis()
                _likedError.value = null
                return tracks
            }
            AppLog.d("Library", "liked tracks changed while fetching, fetching again", repeated = true)
        }
    }

    private val likeLock = Mutex()

    private fun setLikedId(id: String, liked: Boolean) = _likedIds.update { ids ->
        if (liked) ids?.plus(id) else ids?.minus(id)
    }

    /**
     * Creates a private playlist (core puts it at the top of the rootlist) and adds it to the home
     * snapshot right away, so lists show it before the next refresh. Throws the core's error.
     */
    suspend fun createPlaylist(name: String, username: String?, source: String): Collection = withContext(Dispatchers.IO) {
        val start = System.currentTimeMillis()
        val id = try {
            core().playlistCreate(name)
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            AppLog.w("Library", "create playlist from $source failed after ${System.currentTimeMillis() - start} ms", e)
            throw e
        }
        AppLog.i("Library", "create playlist $id from $source: ok in ${System.currentTimeMillis() - start} ms")
        // Display name from another own playlist in the snapshot (the core fetched it); the next home fetch fills it anyway.
        val ownerName = cachedHome()?.playlists?.firstOrNull { it.owner == username }?.ownerName
        val playlist = Collection(
            CollectionKind.PLAYLIST, id, name, librarySubtitle("Playlist", ownerName ?: username, 0u), null,
            owner = username, ownerName = ownerName, creator = ownerName ?: username,
        )
        updateHome { it.copy(playlists = listOf(playlist) + it.playlists.filter { p -> p.id != id }) }
        playlist
    }

    /** Renames a playlist; updates its title in the home snapshot. Throws the core's error. */
    suspend fun renamePlaylist(playlist: Collection, name: String) = withContext(Dispatchers.IO) {
        val start = System.currentTimeMillis()
        try {
            core().playlistRename(playlist.id, name)
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            AppLog.w("Library", "rename playlist ${playlist.id} from UI failed after ${System.currentTimeMillis() - start} ms", e)
            throw e
        }
        AppLog.i("Library", "rename playlist ${playlist.id} from UI: ok in ${System.currentTimeMillis() - start} ms")
        updateHome { h ->
            h.copy(
                playlists = h.playlists.map { if (it.id == playlist.id) it.copy(title = name) else it },
                madeForYou = h.madeForYou.map { if (it.id == playlist.id) it.copy(title = name) else it },
                played = h.played.map { p -> if (p.collection.id == playlist.id) p.copy(collection = p.collection.copy(title = name)) else p },
            )
        }
    }

    /** Collaborative flag + members (owner first) of an own playlist. Throws the core's error. */
    suspend fun playlistCollaborators(playlistId: String): PlaylistCollab =
        collabCall("load collaborators of playlist $playlistId", write = false) { core().playlistCollaborators(playlistId) }

    suspend fun setPlaylistCollaborative(playlistId: String, on: Boolean) =
        collabCall("set playlist $playlistId collaborative=$on from UI") { core().playlistSetCollaborative(playlistId, on) }

    /** Contributor invite link to share. */
    suspend fun playlistInviteLink(playlistId: String): String =
        collabCall("create invite link for playlist $playlistId from UI") { core().playlistInviteLink(playlistId) }

    suspend fun removePlaylistCollaborator(playlistId: String, username: String) =
        collabCall("remove collaborator $username from playlist $playlistId from UI") {
            core().playlistRemoveCollaborator(playlistId, username)
        }

    /** Runs a collaborator call on IO: writes log INFO, reads DEBUG; failures WARN and rethrow. */
    private suspend fun <T> collabCall(what: String, write: Boolean = true, block: suspend () -> T): T = withContext(Dispatchers.IO) {
        val start = System.currentTimeMillis()
        val result = try {
            block()
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            AppLog.w("Library", "$what failed after ${System.currentTimeMillis() - start} ms", e)
            throw e
        }
        val msg = "$what: ok in ${System.currentTimeMillis() - start} ms"
        if (write) AppLog.i("Library", msg) else AppLog.d("Library", msg)
        result
    }

    /** Whether the playlist is in the library (home snapshot = rootlist). */
    fun inLibrary(playlist: Collection): Boolean =
        cachedHome()?.playlists?.any { it.id == playlist.id } == true

    /**
     * Removes a playlist from the library (rootlist): "delete" for own playlists, "unfollow" for
     * others' (same op in Spotify). Drops it from the home snapshot right away. Throws the core's error.
     */
    suspend fun removeFromLibrary(playlist: Collection, source: String) = withContext(Dispatchers.IO) {
        val start = System.currentTimeMillis()
        val own = try {
            core().removeFromLibrary(playlist.id)
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            AppLog.w("Library", "remove playlist ${playlist.id} from library from $source failed after ${System.currentTimeMillis() - start} ms", e)
            throw e
        }
        AppLog.i("Library", "remove playlist ${playlist.id} (${if (own) "own, deleted" else "followed, unfollowed"}) from library from $source: ok in ${System.currentTimeMillis() - start} ms")
        updateHome { h -> h.copy(playlists = h.playlists.filter { it.id != playlist.id }) }
    }

    /** Owner of a playlist: from the collection itself, else the home snapshot; null = unknown. */
    fun playlistOwner(playlist: Collection): String? =
        playlist.owner ?: cachedHome()?.playlists?.firstOrNull { it.id == playlist.id }?.owner

    /** Rewrites the home snapshot (if there is one) and tells the home screen. */
    private fun updateHome(change: (HomeData) -> HomeData) {
        val home = cachedHome() ?: return
        store.write(HOME, HomeData.serializer(), change(home))
        _changes.tryEmit(HOME)
    }

    fun clear() {
        store.clear()
        _likedIds.value = null
        _likedError.value = null
        likedFetchedAt = 0L
    }

    private fun updateSnapshot(key: String, tracks: List<Track>) {
        store.write(key, TRACKS, tracks)
        if (key == Collection.Liked.cacheKey) _likedIds.value = tracks.mapTo(HashSet()) { it.id }
        _changes.tryEmit(key)
    }

    private fun <T : Any> swr(key: String, serializer: KSerializer<T>, fetch: suspend () -> T) = flow {
        val cached = store.read(key, serializer)
        emit(Loadable(cached, refreshing = true))
        try {
            val fresh = fetch()
            store.write(key, serializer, fresh)
            emit(Loadable(fresh, refreshing = false))
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            AppLog.w("Library", "refresh $key failed", e, repeated = true)
            emit(Loadable(cached, refreshing = false, error = "${e.javaClass.simpleName}: ${e.message}"))
        }
    }.flowOn(Dispatchers.IO)

    private suspend fun fetchHome(): HomeData = coroutineScope {
        // Playlists are the core of the screen; the other parts failing shouldn't blank it.
        val playlists = async { timed("playlists") { core().playlists() } }
        val albums = async {
            runCatching { timed("albums") { core().savedAlbums() } }
                .onFailure { AppLog.w("Library", "saved albums failed: ${it.message}") }
                .getOrDefault(emptyList())
        }
        // Made-for-you playlists aren't in the rootlist; keep the cached ones when the lookup fails.
        val madeForYou = async {
            runCatching { timed("made for you") { core().madeForYou() }.map { it.toLibraryCollection() } }
                .onFailure { AppLog.w("Library", "made for you playlists failed: ${it.message}") }
                .getOrElse { cachedHome()?.madeForYou.orEmpty() }
        }
        val played = async { runCatching { timed("recently played") { core().recentlyPlayed() } } }
        val home = HomeData(
            playlists = playlists.await().map { it.toLibraryCollection() },
            albums = albums.await().map { it.toLibraryCollection() },
            madeForYou = madeForYou.await(),
        )
        val withPlayed = played.await().fold(
            onSuccess = { home.copy(played = resolvePlayed(it, home)) },
            onFailure = {
                AppLog.w("Library", "recently played failed: ${it.message}")
                home.copy(played = cachedHome()?.played.orEmpty(), playedError = "${it.javaClass.simpleName}: ${it.message}")
            },
        )
        // Recently played often comes from the last snapshot (no header fetch), whose owner names
        // may be usernames (lookup failed back then): resolve those, also for Fastify's own history.
        val history = contextHistory()
        val names = fetchOwnerNames(withPlayed.allCollections() + history.items.value.map { it.collection }, "home")
        history.updateOwnerNames(names)
        withPlayed.withOwnerNames(names)
    }

    /**
     * Display names for owners of [collections] that only show a username ([Collection.ownerNameMissing]).
     * Failures are logged (with [why]) and left out: callers keep showing the username.
     */
    private suspend fun fetchOwnerNames(collections: List<Collection>, why: String): Map<String, String> {
        val owners = collections.filter { it.ownerNameMissing }.mapNotNullTo(LinkedHashSet()) { it.owner }
        if (owners.isEmpty()) return emptyMap()
        AppLog.d("Library", "owner names ($why): resolving ${owners.joinToString()}")
        val names = try {
            timed("owner names") { core().displayNames(owners.toList()) }
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            AppLog.w("Library", "owner names ($why) failed for ${owners.joinToString()}: ${e.javaClass.simpleName}: ${e.message}")
            return emptyMap()
        }
        val unresolved = owners - names.keys
        if (unresolved.isNotEmpty()) AppLog.w("Library", "owner names ($why): no name for ${unresolved.joinToString()}, showing username")
        return names
    }

    /**
     * Owner display name for an opened playlist: its own, else a resolved one from the home snapshot,
     * else fetched (home snapshot + played history get it too). Null: unknown, show the username.
     */
    suspend fun ownerName(playlist: Collection): String? = withContext(Dispatchers.IO) {
        val owner = playlistOwner(playlist) ?: return@withContext playlist.ownerName
        val c = if (playlist.owner == null) playlist.copy(owner = owner) else playlist
        if (!c.ownerNameMissing) return@withContext c.ownerName
        cachedHome()?.allCollections()?.firstOrNull { it.owner == owner && !it.ownerNameMissing }?.ownerName?.let {
            AppLog.d("Library", "owner name of ${c.cacheKey}: $owner -> $it from home snapshot")
            return@withContext it
        }
        val names = fetchOwnerNames(listOf(c), "playlist ${c.cacheKey}")
        if (names.isNotEmpty()) {
            updateHome { it.withOwnerNames(names) }
            contextHistory().updateOwnerNames(names)
        }
        names[owner]
    }

    /**
     * Recently played contexts as collections: library/made-for-you ones from [home], the rest
     * (not saved, e.g. an album from search) from the last snapshot or, among the first
     * [PLAYED_RESOLVE] only, fetched headers. Unresolvable ones are dropped (logged).
     */
    private suspend fun resolvePlayed(played: List<PlayedContext>, home: HomeData): List<PlayedCollection> {
        // Artists have no Collection kind (yet): leave them out before the header budget.
        val contexts = played.filter { it.kind != "artist" }
        val known = HashMap<String, Collection>()
        cachedHome()?.played?.forEach { known[it.collection.cacheKey] = it.collection }
        (home.playlists + home.albums + home.madeForYou).forEach { known[it.cacheKey] = it }
        known[Collection.Liked.cacheKey] = Collection.Liked
        fun key(p: PlayedContext) = "${p.kind}_${p.id}"
        val missing = contexts.take(PLAYED_RESOLVE).filter { key(it) !in known }
        if (missing.isNotEmpty()) {
            val playlistIds = missing.filter { it.kind == "playlist" }.map { it.id }
            val albumIds = missing.filter { it.kind == "album" }.map { it.id }
            if (playlistIds.isNotEmpty()) {
                runCatching { timed("played playlist headers") { core().playlistInfos(playlistIds) } }
                    .onSuccess { l -> l.forEach { p -> p.toLibraryCollection().let { known[it.cacheKey] = it } } }
                    .onFailure { AppLog.w("Library", "played playlist headers failed: ${it.message}") }
            }
            if (albumIds.isNotEmpty()) {
                runCatching { timed("played album headers") { core().albums(albumIds) } }
                    .onSuccess { l -> l.forEach { a -> a.toLibraryCollection().let { known[it.cacheKey] = it } } }
                    .onFailure { AppLog.w("Library", "played album headers failed: ${it.message}") }
            }
        }
        val resolved = contexts.mapNotNull { p -> known[key(p)]?.let { PlayedCollection(it, p.lastPlayedMs) } }
        AppLog.d("Library", "recently played: ${resolved.size} of ${contexts.size} resolved, ${missing.size} headers fetched")
        return resolved
    }

    private suspend fun fetchTracks(c: Collection): List<Track> = timed("tracks ${c.cacheKey}") {
        when (c.kind) {
            CollectionKind.LIKED -> fetchLiked()
            CollectionKind.PLAYLIST -> core().playlistTracks(c.id)
            CollectionKind.ALBUM -> {
                val page = core().album(c.id)
                val a = page.album
                store.write("albumheader_${c.id}", AlbumHeader.serializer(),
                    AlbumHeader(a.id, a.artistRefs.map { ArtistRef(it.id, it.name) }, a.year, a.albumType))
                page.tracks
            }
            CollectionKind.ARTIST_LIKED -> error("artist liked songs are filtered from Liked Songs, never fetched")
        }
    }.map { it.toTrack() }.also { tracks ->
        if (c.kind == CollectionKind.LIKED) _likedIds.value = tracks.mapTo(HashSet()) { it.id }
    }

    private suspend fun <T> timed(what: String, block: suspend () -> T): T {
        val start = System.currentTimeMillis()
        val result = block()
        val size = (result as? kotlin.collections.Collection<*>)?.size
        AppLog.d("Library", "$what: ${size ?: "ok"} in ${System.currentTimeMillis() - start} ms")
        return result
    }

    companion object {
        const val HOME = "home"
        private const val LIKED_MAX_AGE_MS = 60_000L
        private const val FOLLOWED_ARTISTS = "followed_artists"
        /** App-side lyrics cache before the core cached them (line-only); superseded. */
        private const val LEGACY_LYRICS_PREFIX = "lyrics_"
        private val IDS = ListSerializer(String.serializer())
        private const val NEW_RELEASES = "new_releases"
        private const val NEW_RELEASE_DAYS = 60
        private const val ARTWORK_PARALLEL = 4
        /** Recently played contexts outside the library whose headers get fetched (Home shows 6). */
        private const val PLAYED_RESOLVE = 12
        private val TRACKS = ListSerializer(Track.serializer())
        private fun playlistArtworkKey(c: Collection) = "playlist_artwork_${c.id}"
        private val COLLECTIONS = ListSerializer(Collection.serializer())
    }
}

fun TrackInfo.toTrack() = Track(
    id, title, artists, album, imageUrl, durationMs.toLong(),
    artistRefs = artistRefs.map { ArtistRef(it.id, it.name) },
    albumId = albumId,
)

fun Track.toTrackInfo() = TrackInfo(
    id, title, artists, album, imageUrl, durationMs.toULong(),
    artistRefs.map { com.rutger.fastify.core.ArtistRef(it.id, it.name) }, albumId,
)

fun ArtistInfo.toArtistItem() = ArtistItem(id, name, imageUrl)

fun Lyrics.toData() = LyricsData(
    synced = synced,
    lines = lines.map { line ->
        LyricLineData(
            startMs = line.startMs.toLong(),
            words = line.words,
            endMs = line.endMs?.toLong(),
            wordTimings = line.wordTimings.map { LyricWordData(it.text, it.startMs.toLong(), it.endMs.toLong()) },
        )
    },
    provider = provider,
    sync = sync,
    source = source,
)

/** Subtitle "N songs" (home, like Spotify: no owner) or "By <owner> • N songs" ([showOwner], search); search results don't know the length. */
fun PlaylistInfo.toCollection(showOwner: Boolean = false) = Collection(
    CollectionKind.PLAYLIST, id, name.ifEmpty { "Untitled" },
    listOfNotNull(
        ownerLabel().takeIf { showOwner }?.let { "By $it" },
        length.takeIf { it > 0u }?.let { "$it songs" },
    ).joinToString(" • "),
    imageUrl,
    owner = owner.takeIf(String::isNotEmpty),
    ownerName = ownerDisplayName(),
)

/** Display name, else username (profile lookup failed); null when neither is known. For subtitles/creator. */
private fun PlaylistInfo.ownerLabel(): String? = ownerName.ifEmpty { owner }.takeIf(String::isNotEmpty)

/** Display name only: null when the lookup failed, so [Collection.ownerNameMissing] retries it later. */
private fun PlaylistInfo.ownerDisplayName(): String? = ownerName.takeIf(String::isNotEmpty)

private val typeLabels = mapOf("album" to "Album", "single" to "Single", "ep" to "EP", "compilation" to "Compilation")

/** Library row subtitle: "Playlist · <owner> · N songs" (parts left out when unknown). */
fun librarySubtitle(kind: String, owner: String?, length: UInt): String =
    listOfNotNull(kind, owner?.takeIf(String::isNotEmpty), length.takeIf { it > 0u }?.let { "$it songs" }).joinToString(" · ")

/** Library/home row: "Playlist · <owner> · N songs". */
fun PlaylistInfo.toLibraryCollection() = Collection(
    CollectionKind.PLAYLIST, id, name.ifEmpty { "Untitled" },
    librarySubtitle("Playlist", ownerLabel(), length),
    imageUrl,
    owner = owner.takeIf(String::isNotEmpty),
    ownerName = ownerDisplayName(),
    creator = ownerLabel(),
)

/** Library/home row: "Album · <artists>" (or Single/EP/Compilation). */
fun AlbumInfo.toLibraryCollection() = Collection(
    CollectionKind.ALBUM, id, name,
    listOf(typeLabels[albumType] ?: "Album", artists).filter(String::isNotEmpty).joinToString(" · "),
    imageUrl,
    creator = artists,
)

/** New release card: "<artists> · Single". */
fun AlbumInfo.toReleaseCollection() = Collection(
    CollectionKind.ALBUM, id, name,
    listOfNotNull(artists.takeIf(String::isNotEmpty), typeLabels[albumType]).joinToString(" · "),
    imageUrl,
    creator = artists,
)

/** Album card: "2024 • Single", or with artists for releases by others ("Appears on", new releases). */
fun AlbumInfo.toCollection(showArtists: Boolean = false) = Collection(
    CollectionKind.ALBUM, id, name,
    listOfNotNull(
        if (showArtists) releaseDate ?: year?.toString() else year?.toString(),
        typeLabels[albumType],
        artists.takeIf { showArtists && it.isNotEmpty() },
    ).joinToString(" • "),
    imageUrl,
)

/** Lowercase letters/digits only, so "Open Your Eyes - Live" and "Open Your Eyes (Live)" compare equal. */
private fun normalized(s: String) = s.lowercase().replace(Regex("[^\\p{L}\\p{N}]+"), " ").trim()

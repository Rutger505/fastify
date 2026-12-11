package com.rutger.fastify.ui.screens

import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import com.rutger.fastify.data.ArtistPageData
import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.data.Collection
import com.rutger.fastify.data.CollectionKind
import com.rutger.fastify.data.HomeData
import com.rutger.fastify.data.LibraryRepository
import com.rutger.fastify.data.Loadable
import com.rutger.fastify.data.SearchResults
import com.rutger.fastify.data.Track
import com.rutger.fastify.data.ERROR_DISMISS_MS
import com.rutger.fastify.data.TransientError
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.FlowPreview
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.debounce
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.flow.filter
import kotlinx.coroutines.flow.flatMapLatest
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.withLock

/**
 * Cache-first screen state: the snapshot for the first frame, then network refreshes.
 * Subclasses call [refresh] at the end of their init (after their own properties exist).
 */
open class SwrViewModel<T>(initial: T?, private val load: () -> Flow<Loadable<T>>) : ViewModel() {
    protected val _state = MutableStateFlow(Loadable(initial, refreshing = true))
    val state: StateFlow<Loadable<T>> = _state
    private var job: Job? = null

    fun refresh() {
        job?.cancel()
        job = viewModelScope.launch { load().collect { onLoaded(it) } }
    }

    protected open fun onLoaded(value: Loadable<T>) {
        _state.value = value
    }
}

/** [refreshOnStart] false: snapshot only until pull-to-refresh (Home already refreshed it); a missing snapshot still loads. */
class HomeViewModel(repo: LibraryRepository, refreshOnStart: Boolean = true) : SwrViewModel<HomeData>(repo.cachedHome(), repo::home) {
    init {
        // Playlist created/renamed here: show it before the next refresh.
        viewModelScope.launch {
            repo.changes.filter { it == LibraryRepository.HOME }.collect {
                _state.update { s -> s.copy(data = repo.cachedHome() ?: s.data) }
            }
        }
        if (refreshOnStart || _state.value.data == null) refresh() else _state.update { it.copy(refreshing = false) }
    }
}

class NewReleasesViewModel(repo: LibraryRepository) :
    SwrViewModel<List<Collection>>(repo.cachedNewReleases(), repo::newReleases) {
    init {
        refresh()
    }
}

class ArtistViewModel(private val repo: LibraryRepository, private val id: String) :
    SwrViewModel<ArtistPageData>(repo.cachedArtist(id), { repo.artist(id) }) {
    /** Optimistic value while a follow/unfollow call runs. */
    private val pending = MutableStateFlow<Boolean?>(null)
    private var followJob: Job? = null

    /** Last follow/unfollow failure ("Follow failed" title + error), cleared on the next attempt or after [ERROR_DISMISS_MS]. */
    private val _followError = TransientError<Pair<String, String>>(viewModelScope, "Artist")
    val followError: StateFlow<Pair<String, String>?> = _followError.value

    /** Pending change, else the followed id set, else the artist snapshot; null = unknown. */
    val followed: StateFlow<Boolean?> = combine(_state, repo.followedIds, pending) { s, ids, p ->
        p ?: ids?.contains(id) ?: s.data?.followed
    }.stateIn(viewModelScope, SharingStarted.Eagerly, null)

    /** This artist's tracks in Liked Songs (newest like first), live; null = Liked Songs not loaded. */
    val liked: StateFlow<List<Track>?> = repo.observeLikedByArtist(id).stateIn(viewModelScope, SharingStarted.Eagerly, null)

    init {
        viewModelScope.launch { repo.loadFollowedIds() }
        viewModelScope.launch { repo.loadLikedIfMissing() }
        refresh()
    }

    fun toggleFollow() {
        val current = followed.value
        val name = _state.value.data?.name.orEmpty()
        if (current == null || followJob?.isActive == true) {
            AppLog.d("Artist", "follow tap on $id ignored: followed=$current, call running=${followJob?.isActive == true}")
            return
        }
        val target = !current
        _followError.clear()
        pending.value = target
        followJob = viewModelScope.launch {
            try {
                repo.setFollowed(id, name, target)
                _state.update { it.copy(data = it.data?.copy(followed = target)) }
            } catch (e: Exception) {
                if (e is kotlinx.coroutines.CancellationException) throw e
                AppLog.d("Artist", "follow $id: rolled back to followed=$current")
                _followError.show((if (target) "Follow failed" else "Unfollow failed") to describe(e))
            } finally {
                pending.value = null
            }
        }
    }
}

class CollectionViewModel private constructor(
    private val repo: LibraryRepository,
    private val collection: Collection,
    opened: java.util.concurrent.atomic.AtomicBoolean,
) : SwrViewModel<List<Track>>(repo.cachedTracks(collection), { repo.tracks(collection, revalidate = opened.getAndSet(true)) }) {
    // First load may skip the network (artist's liked songs: cached filter); pull-to-refresh doesn't.
    constructor(repo: LibraryRepository, collection: Collection) : this(repo, collection, java.util.concurrent.atomic.AtomicBoolean(false))

    init {
        // Local edits (remove from playlist, like) rewrite the snapshot: show them right away.
        // An artist's liked songs are derived from the Liked snapshot.
        val key = if (collection.kind == CollectionKind.ARTIST_LIKED) Collection.Liked.cacheKey else collection.cacheKey
        viewModelScope.launch {
            repo.changes.filter { it == key }.collect {
                _state.update { it.copy(data = repo.cachedTracks(collection)) }
            }
        }
        refresh()
    }
}

/** `catalogError`: album/playlist/artist search failed while track search worked (or vice versa via [error]). */
data class SearchState(
    val query: String = "",
    val loading: Boolean = false,
    val results: SearchResults? = null,
    val error: String? = null,
    val catalogError: String? = null,
)

@OptIn(ExperimentalCoroutinesApi::class, FlowPreview::class)
class SearchViewModel(private val repo: LibraryRepository) : ViewModel() {
    val query = MutableStateFlow("")

    /** Tracks and albums/playlists/artists load in parallel; each shows as soon as it's there. */
    val state: StateFlow<SearchState> = query
        .drop(1)
        .debounce(250)
        .distinctUntilChanged()
        .flatMapLatest { q ->
            kotlinx.coroutines.flow.channelFlow {
                if (q.isBlank()) {
                    send(SearchState(q))
                    return@channelFlow
                }
                val lock = kotlinx.coroutines.sync.Mutex()
                var tracks: Result<SearchResults>? = null
                var catalog: Result<SearchResults>? = null
                suspend fun publish() = lock.withLock {
                    val t = tracks?.getOrNull()
                    val cat = catalog?.getOrNull()
                    val results = if (t == null && cat == null) null
                    else SearchResults(t?.tracks.orEmpty(), cat?.albums.orEmpty(), cat?.playlists.orEmpty(), cat?.artists.orEmpty())
                    send(
                        SearchState(
                            q,
                            loading = tracks == null || catalog == null,
                            results = results,
                            error = tracks?.exceptionOrNull()?.let(::describe),
                            catalogError = catalog?.exceptionOrNull()?.let(::describe),
                        ),
                    )
                }
                send(SearchState(q, loading = true))
                launch { tracks = attempt(q, "tracks") { repo.search(q) }; publish() }
                launch { catalog = attempt(q, "catalog") { repo.searchCatalog(q) }; publish() }
            }
        }
        .stateIn(viewModelScope, SharingStarted.WhileSubscribed(5_000), SearchState())
}

private suspend fun <T> attempt(q: String, what: String, block: suspend () -> T): Result<T> = try {
    Result.success(block())
} catch (e: Exception) {
    if (e is kotlinx.coroutines.CancellationException) throw e
    com.rutger.fastify.diag.AppLog.w("Search", "search $what '$q' failed", e)
    Result.failure(e)
}

private fun describe(e: Throwable) = "${e.javaClass.simpleName}: ${e.message}"

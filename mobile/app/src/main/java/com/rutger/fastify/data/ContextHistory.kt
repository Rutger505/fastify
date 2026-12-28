package com.rutger.fastify.data

import com.rutger.fastify.core.CollectionHeader
import com.rutger.fastify.core.CollectionHistoryStore
import com.rutger.fastify.core.RecentCollection
import com.rutger.fastify.diag.AppLog
import java.io.File
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch

/**
 * Playlists/albums/Liked Songs played in Fastify, newest first (one entry each), so Home's recently played list shows them
 * right away; Spotify's recently-played only catches up on the next refresh, if at all. Kept by the core
 * ([CollectionHistoryStore]).
 */
class ContextHistory(file: File, private val scope: CoroutineScope) {
    /** One thread: changes land in call order. */
    private val io = Dispatchers.IO.limitedParallelism(1)
    private val store = CollectionHistoryStore(file.absolutePath)
    private val _items = MutableStateFlow(store.items().toPlayed())
    val items: StateFlow<List<PlayedCollection>> = _items

    /** Started playback of [col] (main thread is fine: saved on IO). */
    fun record(col: Collection) {
        val playedAt = System.currentTimeMillis()
        // Library passes Liked Songs with a "Pinned" subtitle; store the plain one.
        val c = if (col.kind == CollectionKind.LIKED) Collection.Liked else col
        scope.launch(io) {
            // The played Collection may still show the owner's username (e.g. a stale nav entry): keep a resolved name.
            val old = _items.value.firstOrNull { it.collection.cacheKey == c.cacheKey }?.collection
            val entry = if (c.ownerNameMissing && old != null && old.owner == c.owner && !old.ownerNameMissing) {
                c.withOwnerName(old.ownerName!!)
            } else c
            _items.value = store.record(PlayedCollection(entry, playedAt).toCore()).toPlayed()
        }
    }

    /** Owner display names resolved elsewhere (home refresh, opened playlist): entries showing the username get them. */
    fun updateOwnerNames(names: Map<String, String>) {
        if (names.isEmpty()) return
        scope.launch(io) {
            val updated = _items.value.mapNotNull { p ->
                p.collection.withOwnerNames(names).takeIf { it != p.collection }?.let { p.copy(collection = it) }
            }
            if (updated.isNotEmpty()) _items.value = store.update(updated.map { it.toCore() }).toPlayed()
        }
    }

    fun clear() {
        scope.launch(io) {
            store.clear()
            _items.value = emptyList()
        }
    }
}

private fun PlayedCollection.toCore() = RecentCollection(
    with(collection) { CollectionHeader(kind.name, id, title, subtitle, imageUrl, owner, ownerName, creator) },
    playedAt,
)

private fun List<RecentCollection>.toPlayed(): List<PlayedCollection> = mapNotNull { r ->
    val h = r.collection
    val kind = CollectionKind.entries.firstOrNull { it.name == h.kind }
    if (kind == null) {
        AppLog.w("History", "played context ${h.id} has unknown kind ${h.kind}, left out")
        return@mapNotNull null
    }
    PlayedCollection(Collection(kind, h.id, h.title, h.subtitle, h.imageUrl, h.owner, h.ownerName, h.creator), r.playedAt)
}

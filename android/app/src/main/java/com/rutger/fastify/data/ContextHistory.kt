package com.rutger.fastify.data

import com.rutger.fastify.diag.AppLog
import java.io.File
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.serialization.builtins.ListSerializer
import kotlinx.coroutines.launch
import kotlinx.serialization.json.Json

/**
 * Playlists/albums/Liked Songs played in Fastify, newest first (one entry each), so Home's recently played list shows them
 * right away; Spotify's recently-played only catches up on the next refresh, if at all.
 */
class ContextHistory(private val file: File, private val scope: CoroutineScope) {
    /** One writer, so saves land in record order. */
    private val io = Dispatchers.IO.limitedParallelism(1)
    private val json = Json { ignoreUnknownKeys = true }
    private val serializer = ListSerializer(PlayedCollection.serializer())
    private val _items = MutableStateFlow(load())
    val items: StateFlow<List<PlayedCollection>> = _items

    /** Started playback of [col] (main thread is fine: saved on IO); an artist's liked songs aren't tracked. */
    @Synchronized
    fun record(col: Collection) {
        if (col.kind == CollectionKind.ARTIST_LIKED) return
        // Library passes Liked Songs with a "Pinned" subtitle; store the plain one.
        val c = if (col.kind == CollectionKind.LIKED) Collection.Liked else col
        // The played Collection may still show the owner's username (e.g. a stale nav entry): keep a resolved name.
        val old = _items.value.firstOrNull { it.collection.cacheKey == c.cacheKey }?.collection
        val entry = if (c.ownerNameMissing && old != null && old.owner == c.owner && !old.ownerNameMissing) {
            c.withOwnerName(old.ownerName!!)
        } else c
        val list = listOf(PlayedCollection(entry, System.currentTimeMillis())) +
            _items.value.filter { it.collection.cacheKey != c.cacheKey }.take(MAX - 1)
        _items.value = list
        scope.launch(io) { save(list, "played context ${c.cacheKey}") }
    }

    /** Owner display names resolved elsewhere (home refresh, opened playlist): entries showing the username get them. */
    @Synchronized
    fun updateOwnerNames(names: Map<String, String>) {
        if (names.isEmpty()) return
        val updated = ArrayList<String>()
        val list = _items.value.map { p ->
            val c = p.collection.withOwnerNames(names)
            if (c == p.collection) p else p.copy(collection = c).also { updated += c.cacheKey }
        }
        if (updated.isEmpty()) return
        _items.value = list
        scope.launch(io) { save(list, "owner names of ${updated.joinToString()}") }
    }

    private fun save(list: List<PlayedCollection>, what: String) {
        try {
            val tmp = File(file.parentFile, file.name + ".tmp")
            tmp.writeText(json.encodeToString(serializer, list))
            tmp.renameTo(file)
            AppLog.d("History", "saved $what")
        } catch (e: Exception) {
            AppLog.w("History", "saving $what failed: ${e.message}")
        }
    }

    @Synchronized
    fun clear() {
        _items.value = emptyList()
        scope.launch(io) { file.delete() }
    }

    private fun load(): List<PlayedCollection> = if (!file.exists()) emptyList() else try {
        json.decodeFromString(serializer, file.readText())
    } catch (e: Exception) {
        AppLog.w("History", "played contexts unreadable, starting empty: ${e.message}")
        emptyList()
    }

    private companion object {
        const val MAX = 50
    }
}

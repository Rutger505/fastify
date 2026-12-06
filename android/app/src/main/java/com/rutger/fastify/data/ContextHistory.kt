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
 * Playlists/albums/Liked Songs played in Fastify, newest first (one entry each), so "Jump back in" shows them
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
        val list = listOf(PlayedCollection(c, System.currentTimeMillis())) +
            _items.value.filter { it.collection.cacheKey != c.cacheKey }.take(MAX - 1)
        _items.value = list
        scope.launch(io) { save(list, c) }
    }

    private fun save(list: List<PlayedCollection>, c: Collection) {
        try {
            val tmp = File(file.parentFile, file.name + ".tmp")
            tmp.writeText(json.encodeToString(serializer, list))
            tmp.renameTo(file)
            AppLog.d("History", "played context ${c.cacheKey}")
        } catch (e: Exception) {
            AppLog.w("History", "saving played context ${c.cacheKey} failed: ${e.message}")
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

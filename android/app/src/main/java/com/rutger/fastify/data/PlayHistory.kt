package com.rutger.fastify.data

import com.rutger.fastify.core.TrackHistoryStore
import java.io.File
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow

/** Fastify's own "recently played" tracks, kept by the core ([TrackHistoryStore]). */
class PlayHistory(file: File) {
    private val store = TrackHistoryStore(file.absolutePath)
    private val _live = MutableStateFlow(store.items().map { it.toTrack() })

    /** Newest first, updated on every play. */
    val live: StateFlow<List<Track>> = _live

    @Synchronized
    fun record(track: Track) {
        _live.value = store.record(track.toTrackInfo()).map { it.toTrack() }
    }

    @Synchronized
    fun clear() {
        store.clear()
        _live.value = emptyList()
    }
}

package com.rutger.fastify.playback

import android.content.SharedPreferences
import java.io.File
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow

/**
 * Shuffle mode per context (spotify:playlist:..., album, artist, collection), not global:
 * playing a context starts in the mode it was last left in (off for new ones). Kept by the core.
 * [legacy]: where it lived before, moved over once.
 */
class ShuffleStore(file: File, legacy: SharedPreferences) {
    private val store = com.rutger.fastify.core.ShuffleStore(file.absolutePath)

    init {
        val old = legacy.all.filterValues { it == true }.keys
        if (old.isNotEmpty() && store.import(old.toList())) legacy.edit().clear().apply()
    }

    /** Contexts with shuffle on; absent = off. */
    private val _on = MutableStateFlow(store.all().toSet())
    val on: StateFlow<Set<String>> = _on

    fun get(contextUri: String): Boolean = contextUri in _on.value

    @Synchronized
    fun set(contextUri: String, on: Boolean) {
        if (get(contextUri) == on) return
        store.set(contextUri, on)
        _on.value = if (on) _on.value + contextUri else _on.value - contextUri
    }
}

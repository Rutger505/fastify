package com.rutger.fastify.data

import com.rutger.fastify.diag.AppLog
import java.io.File
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.serialization.Serializable
import kotlinx.serialization.builtins.MapSerializer
import kotlinx.serialization.builtins.serializer
import kotlinx.serialization.json.Json

/** Part of a track that plays locally: [startMs] up to [endMs] (null = the track's end). */
@Serializable
data class Trim(val startMs: Long = 0, val endMs: Long? = null) {
    override fun toString() = "start=${startMs}ms end=${endMs?.let { "${it}ms" } ?: "-"}"
}

/**
 * Per-track trims (`filesDir/trims.json`, track id -> [Trim]), applied to every local play
 * (`playback/Trim.kt`). Keys are bare track ids; `spotify:track:<id>` is accepted everywhere.
 */
class TrimStore(private val file: File, private val scope: CoroutineScope) {
    /** One writer, so saves land in change order. */
    private val io = Dispatchers.IO.limitedParallelism(1)
    private val json = Json { ignoreUnknownKeys = true }
    private val serializer = MapSerializer(String.serializer(), Trim.serializer())
    private val _trims = MutableStateFlow(load())
    val trims: StateFlow<Map<String, Trim>> = _trims

    fun get(trackId: String): Trim? = _trims.value[key(trackId)]

    /**
     * Stores a trim; false (and a WARN) when invalid: start < 0, or end not at least
     * [MIN_LENGTH_MS] after start. A trim of start 0 + no end clears it.
     */
    @Synchronized
    fun set(trackId: String, startMs: Long, endMs: Long?): Boolean {
        val id = key(trackId)
        val trim = Trim(startMs, endMs)
        if (!trim.isValid()) {
            AppLog.w("Trim", "rejected invalid trim track=$id $trim (min length ${MIN_LENGTH_MS}ms)")
            return false
        }
        if (startMs == 0L && endMs == null) {
            clear(id)
            return true
        }
        if (_trims.value[id] == trim) return true
        val map = _trims.value + (id to trim)
        _trims.value = map
        AppLog.i("Trim", "trim set track=$id $trim")
        scope.launch(io) { save(map, "set $id") }
        return true
    }

    @Synchronized
    fun clear(trackId: String) {
        val id = key(trackId)
        if (id !in _trims.value) return
        val map = _trims.value - id
        _trims.value = map
        AppLog.i("Trim", "trim cleared track=$id")
        scope.launch(io) { save(map, "clear $id") }
    }

    private fun save(map: Map<String, Trim>, what: String) {
        try {
            val tmp = File(file.parentFile, file.name + ".tmp")
            tmp.writeText(json.encodeToString(serializer, map))
            tmp.renameTo(file)
            AppLog.d("Trim", "saved trims.json ($what, ${map.size} trims)")
        } catch (e: Exception) {
            AppLog.w("Trim", "saving trims.json ($what) failed: ${e.message}")
        }
    }

    private fun load(): Map<String, Trim> {
        if (!file.exists()) return emptyMap()
        val all = try {
            json.decodeFromString(serializer, file.readText())
        } catch (e: Exception) {
            AppLog.w("Trim", "trims.json unreadable, starting empty: ${e.message}")
            return emptyMap()
        }
        val (valid, invalid) = all.entries.partition { it.value.isValid() }
        if (invalid.isNotEmpty()) {
            AppLog.w("Trim", "trims.json: ignoring ${invalid.size} invalid trims: " +
                invalid.joinToString { "${it.key} ${it.value}" })
        }
        return valid.associate { it.key to it.value }
    }

    companion object {
        /** Shortest trimmed part. */
        const val MIN_LENGTH_MS = 5_000L

        private fun key(trackId: String) = trackId.removePrefix("spotify:track:")

        private fun Trim.isValid() = startMs >= 0 && (endMs == null || endMs >= startMs + MIN_LENGTH_MS)
    }
}

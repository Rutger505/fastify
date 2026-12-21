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
    /** Saved trims. */
    val trims: StateFlow<Map<String, Trim>> = _trims
    /** Unsaved trim from the editor (track id -> trim, null trim = untrimmed), heard live until saved or dropped. */
    private var preview: Pair<String, Trim?>? = null
    private val _effective = MutableStateFlow(_trims.value)
    /** What plays: saved trims with the editor's preview on top. The player follows this live. */
    val effective: StateFlow<Map<String, Trim>> = _effective

    fun get(trackId: String): Trim? = _effective.value[key(trackId)]

    fun saved(trackId: String): Trim? = _trims.value[key(trackId)]

    /** Editor preview of an unsaved trim; same rules as [set]. Ends with [set], [clear] or [endPreview]. */
    @Synchronized
    fun preview(trackId: String, startMs: Long, endMs: Long?): Boolean {
        val id = key(trackId)
        val trim = Trim(startMs, endMs)
        if (!trim.isValid()) {
            AppLog.w("Trim", "rejected invalid preview track=$id $trim (min length ${MIN_LENGTH_MS}ms)")
            return false
        }
        val wanted = trim.takeUnless { startMs == 0L && endMs == null }
        preview = if (wanted == _trims.value[id]) null else id to wanted
        AppLog.d("Trim", "preview track=$id ${wanted ?: "untrimmed"}${if (preview == null) " (= saved)" else ""}")
        publish()
        return true
    }

    @Synchronized
    fun endPreview(trackId: String) {
        val id = key(trackId)
        if (preview?.first != id) return
        preview = null
        AppLog.d("Trim", "preview dropped track=$id, back to ${_trims.value[id] ?: "untrimmed"}")
        publish()
    }

    private fun publish() {
        val (id, trim) = preview ?: run {
            _effective.value = _trims.value
            return
        }
        _effective.value = if (trim == null) _trims.value - id else _trims.value + (id to trim)
    }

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
        if (preview?.first == id) preview = null
        if (_trims.value[id] == trim) {
            publish()
            return true
        }
        val map = _trims.value + (id to trim)
        _trims.value = map
        publish()
        AppLog.i("Trim", "trim set track=$id $trim")
        scope.launch(io) { save(map, "set $id") }
        return true
    }

    @Synchronized
    fun clear(trackId: String) {
        val id = key(trackId)
        if (preview?.first == id) preview = null
        if (id !in _trims.value) {
            publish()
            return
        }
        val map = _trims.value - id
        _trims.value = map
        publish()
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

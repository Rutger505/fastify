package com.rutger.fastify.data

import android.util.Log
import com.rutger.fastify.diag.AppLog
import java.io.File
import java.io.IOException
import java.util.concurrent.ConcurrentHashMap
import kotlinx.serialization.KSerializer
import kotlinx.serialization.json.Json

/**
 * Cache-first storage: one JSON file per screen, plus an in-memory copy.
 * Reads are a single small file, fast enough to do synchronously for the very first frame.
 *
 * A snapshot has two writers: fetches ([refresh]) and local edits ([update]). Both go one at a time
 * per key, and a fetch that an edit overtook is done again instead of undoing the edit.
 */
class SnapshotStore(private val dir: File) {
    private val memory = ConcurrentHashMap<String, Any>()
    private val json = Json { ignoreUnknownKeys = true }
    private val removedPrefixes = ConcurrentHashMap.newKeySet<String>()

    /** Local edits so far; also the key's write lock. */
    private class Edits(var count: Int = 0)
    private val edits = ConcurrentHashMap<String, Edits>()
    private fun edits(key: String) = edits.computeIfAbsent(key) { Edits() }

    init {
        dir.mkdirs()
    }

    @Suppress("UNCHECKED_CAST")
    fun <T : Any> read(key: String, serializer: KSerializer<T>): T? {
        memory[key]?.let { return it as T }
        val file = file(key)
        if (!file.exists()) return null
        return try {
            json.decodeFromString(serializer, file.readText()).let { read ->
                // A write that landed meanwhile is newer.
                (memory.putIfAbsent(key, read) ?: read) as T
            }
        } catch (e: Exception) {
            Log.w("FastifySnapshots", "dropping unreadable snapshot $key", e)
            file.delete()
            null
        }
    }

    fun <T : Any> write(key: String, serializer: KSerializer<T>, value: T) = synchronized(edits(key)) { save(key, serializer, value) }

    /**
     * Local edit of what's stored (null: no snapshot, nothing to change). [change] can run on a list
     * that already has the edit (fetched right after the write), so it must be idempotent.
     * [overtakes] false: a running [refresh] may replace the result.
     */
    fun <T : Any> update(key: String, serializer: KSerializer<T>, overtakes: Boolean = true, change: (T) -> T): T? = synchronized(edits(key)) {
        if (overtakes) edits(key).count++
        read(key, serializer)?.let(change)?.also { save(key, serializer, it) }
    }

    /** Stores what [fetch] returns; fetches again when an [update] came in meanwhile, the response may predate it. */
    suspend fun <T : Any> refresh(key: String, serializer: KSerializer<T>, fetch: suspend () -> T): T {
        val e = edits(key)
        while (true) {
            val before = synchronized(e) { e.count }
            val fresh = fetch()
            synchronized(e) {
                if (e.count == before) {
                    save(key, serializer, fresh)
                    return fresh
                }
            }
            AppLog.d("Snapshots", "$key edited while fetching, fetching again", repeated = true)
        }
    }

    /** Memory always has it; a failed file write only costs the next start. */
    private fun <T : Any> save(key: String, serializer: KSerializer<T>, value: T) {
        memory[key] = value
        try {
            file(key).writeAtomic(json.encodeToString(serializer, value))
        } catch (e: IOException) {
            AppLog.w("Snapshots", "saving $key failed", e, repeated = true)
        }
    }

    /** Deletes every snapshot whose key starts with [prefix]; once per process per prefix. */
    fun removePrefix(prefix: String) {
        if (!removedPrefixes.add(prefix)) return
        memory.keys.removeAll { it.startsWith(prefix) }
        val name = file(prefix).name.removeSuffix(".json")
        val gone = dir.listFiles()?.filter { it.name.startsWith(name) }?.count { it.delete() } ?: 0
        if (gone > 0) Log.i("FastifySnapshots", "removed $gone snapshots with prefix $prefix")
    }

    fun clear() {
        memory.clear()
        dir.listFiles()?.forEach { it.delete() }
    }

    private fun file(key: String) = File(dir, key.replace(Regex("[^A-Za-z0-9_-]"), "_") + ".json")
}

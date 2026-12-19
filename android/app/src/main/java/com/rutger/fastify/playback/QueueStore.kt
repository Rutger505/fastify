package com.rutger.fastify.playback

import com.rutger.fastify.data.Track
import java.io.File
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json

@Serializable
data class SavedQueue(
    val tracks: List<Track>,
    val index: Int,
    val positionMs: Long,
    val shuffle: Boolean = false,
    val repeatMode: Int = 0,
    /** What the queue was started from (spotify:playlist:..., ...), seeds autoplay. */
    val contextUri: String? = null,
    /** Indices of autoplay recommendations in `tracks`. */
    val autoplay: List<Int> = emptyList(),
    /** Indices of hand-queued tracks in `tracks`. */
    val queued: List<Int> = emptyList(),
    /** Connect uid per track; empty in older files (new uids then). */
    val uids: List<String> = emptyList(),
    /** Indices of `tracks` in play order while shuffling (history, current, upcoming); empty = random. */
    val order: List<Int> = emptyList(),
    /** Repeat-context round per track; empty = all 0. */
    val rounds: List<Int> = emptyList(),
    /** The context's tracks for the next repeat round; null = the round-0 context items of `tracks`. */
    val context: List<Track>? = null,
)

/** Last queue + position, restored paused on launch so play is instant. */
class QueueStore(private val file: File) {
    private val json = Json { ignoreUnknownKeys = true }

    fun load(): SavedQueue? = runCatching {
        if (file.exists()) json.decodeFromString(SavedQueue.serializer(), file.readText()) else null
    }.getOrNull()?.takeIf { it.tracks.isNotEmpty() }

    @Synchronized
    fun save(queue: SavedQueue) {
        val tmp = File(file.parentFile, file.name + ".tmp")
        tmp.writeText(json.encodeToString(SavedQueue.serializer(), queue))
        tmp.renameTo(file)
    }

    fun clear() {
        file.delete()
    }
}

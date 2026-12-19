package com.rutger.fastify.playback

import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.Player
import com.rutger.fastify.core.Origin
import com.rutger.fastify.core.Repeat
import com.rutger.fastify.core.queuedInsertIndex

// ExoPlayer holds the queue; the core decides about it (rust/core/src/playback/rules.rs). Glue between the two.

val MediaItem.origin: Origin get() = when {
    isQueued -> Origin.QUEUED
    isAutoplay -> Origin.AUTOPLAY
    else -> Origin.CONTEXT
}

val Origin.provider: String get() = when (this) {
    Origin.QUEUED -> "queue"
    Origin.AUTOPLAY -> "autoplay"
    Origin.CONTEXT -> "context"
}

/** [Player.getRepeatMode] as the core's. */
var Player.repeat: Repeat
    get() = when (repeatMode) {
        Player.REPEAT_MODE_ONE -> Repeat.TRACK
        Player.REPEAT_MODE_ALL -> Repeat.CONTEXT
        else -> Repeat.OFF
    }
    set(value) {
        repeatMode = when (value) {
            Repeat.TRACK -> Player.REPEAT_MODE_ONE
            Repeat.CONTEXT -> Player.REPEAT_MODE_ALL
            Repeat.OFF -> Player.REPEAT_MODE_OFF
        }
    }

/** "Add to queue": plays after the current track and earlier queued ones, before the rest. */
fun Player.addQueued(item: MediaItem) {
    if (mediaItemCount == 0) {
        setMediaItem(item)
        prepare()
        return
    }
    val current = currentMediaItemIndex
    val following = ArrayList<Origin>()
    for (i in current + 1 until mediaItemCount) {
        val origin = getMediaItemAt(i).origin
        following += origin
        if (origin != Origin.QUEUED) break
    }
    addMediaItem(queuedInsertIndex(current.toUInt(), following).toInt(), item)
}

/**
 * Repeat context keeps ExoPlayer in REPEAT_MODE_ALL, but rounds are appended instead of wrapping,
 * so the history must not wrap either: on the oldest played track previous restarts it.
 */
fun Player.seekToPreviousInHistory(seekToPrevious: () -> Unit) {
    val atOldest = currentTimeline.isEmpty ||
        currentTimeline.getPreviousWindowIndex(currentMediaItemIndex, Player.REPEAT_MODE_OFF, shuffleModeEnabled) == C.INDEX_UNSET
    if (atOldest && repeatMode == Player.REPEAT_MODE_ALL) seekTo(currentMediaItemIndex, 0) else seekToPrevious()
}

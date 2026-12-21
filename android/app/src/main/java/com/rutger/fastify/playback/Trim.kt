package com.rutger.fastify.playback

import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.util.UnstableApi
import androidx.media3.exoplayer.drm.DrmSessionManagerProvider
import androidx.media3.exoplayer.source.MediaSource
import androidx.media3.exoplayer.source.WrappingMediaSource
import androidx.media3.exoplayer.upstream.LoadErrorHandlingPolicy
import com.rutger.fastify.data.Trim
import com.rutger.fastify.data.TrimStore
import com.rutger.fastify.diag.AppLog

/*
 * Track trims on local playback. Every item the local ExoPlayer plays goes through
 * [TrimmingMediaSourceFactory], which clips it with [withTrim] (ClippingMediaSource over the
 * seekable Ogg stream). With a clip, player positions and durations are relative to the clip:
 * convert with [toTrackPositionMs] / [toClipPositionMs] wherever a real track position goes out
 * or comes in (Spotify Connect, saved queue).
 */

/** The central helper: [this] clipped to its current trim in [trims] (no trim: clipping removed). */
fun MediaItem.withTrim(trims: TrimStore): MediaItem {
    val trim = trims.get(mediaId)?.takeIf { fits(it) }
    val clip = if (trim == null) {
        MediaItem.ClippingConfiguration.UNSET
    } else {
        MediaItem.ClippingConfiguration.Builder()
            .setStartPositionMs(trim.startMs)
            .setEndPositionMs(trim.endMs ?: C.TIME_END_OF_SOURCE)
            .build()
    }
    return if (clip == clippingConfiguration) this else buildUpon().setClippingConfiguration(clip).build()
}

/** A start past the track's end would fail the item (ClippingMediaSource); the end is clamped by ExoPlayer. */
private fun MediaItem.fits(trim: Trim): Boolean {
    val duration = mediaMetadata.durationMs ?: return true
    if (duration <= 0 || trim.startMs < duration) return true
    AppLog.w("Trim", "trim ignored track=$mediaId: $trim starts past the track end ${duration}ms")
    return false
}

/** Where the clip starts in the track (0 without a trim). */
val MediaItem.trimStartMs: Long get() = clippingConfiguration.startPositionMs

/** Clip end in the track, null without one (plays to the track's end). */
val MediaItem.trimEndMs: Long? get() = clippingConfiguration.endPositionMs.takeIf { it != C.TIME_END_OF_SOURCE }

/** Clip length when trimmed and known, else null (use the track duration). */
fun MediaItem.clipDurationMs(): Long? {
    if (!isTrimmed) return null
    val end = trimEndMs ?: mediaMetadata.durationMs?.takeIf { it > 0 } ?: return null
    return (end - trimStartMs).coerceAtLeast(0)
}

val MediaItem.isTrimmed: Boolean get() = clippingConfiguration != MediaItem.ClippingConfiguration.UNSET

val MediaItem.trimLabel: String get() = if (isTrimmed) "start=${trimStartMs}ms end=${trimEndMs?.let { "${it}ms" } ?: "-"}" else "untrimmed"

/** Player position (relative to the clip) -> position in the full track. */
fun MediaItem.toTrackPositionMs(clipMs: Long): Long = clipMs.coerceAtLeast(0) + trimStartMs

/** Position in the full track (Connect seek/transfer) -> player position, clamped to the clip. */
fun MediaItem.toClipPositionMs(trackMs: Long): Long = clipPositionMs(trackMs, trimStartMs, trimEndMs)

/** Same for an item not built yet: what [withTrim] will give it. */
fun TrimStore.toClipPositionMs(trackId: String, trackMs: Long): Long =
    get(trackId)?.let { clipPositionMs(trackMs, it.startMs, it.endMs) } ?: trackMs

private fun clipPositionMs(trackMs: Long, startMs: Long, endMs: Long?): Long {
    val clipped = (trackMs - startMs).coerceAtLeast(0)
    return if (endMs == null) clipped else clipped.coerceAtMost(endMs - startMs)
}

/**
 * Applies [withTrim] to every item when ExoPlayer creates its source, so no queue path (own
 * queue, Connect target, restored queue, autoplay, ...) can skip it. Items already in the player
 * get a changed trim from PlaybackService.applyTrimsLive.
 */
@UnstableApi
class TrimmingMediaSourceFactory(
    private val delegate: MediaSource.Factory,
    private val trims: TrimStore,
) : MediaSource.Factory {
    override fun setDrmSessionManagerProvider(drmSessionManagerProvider: DrmSessionManagerProvider): MediaSource.Factory {
        delegate.setDrmSessionManagerProvider(drmSessionManagerProvider)
        return this
    }

    override fun setLoadErrorHandlingPolicy(loadErrorHandlingPolicy: LoadErrorHandlingPolicy): MediaSource.Factory {
        delegate.setLoadErrorHandlingPolicy(loadErrorHandlingPolicy)
        return this
    }

    override fun getSupportedTypes(): IntArray = delegate.supportedTypes

    override fun createMediaSource(mediaItem: MediaItem): MediaSource {
        val item = mediaItem.withTrim(trims)
        if (item.isTrimmed) AppLog.d("Trim", "source clipped track=${item.mediaId} ${item.trimLabel}")
        return ClipChangeRecreates(delegate.createMediaSource(item))
    }
}

/**
 * Media3 updates an unclipped source in place when only the clip changes (ProgressiveMediaSource
 * ignores clipping), so a live trim on an untrimmed item wouldn't clip. A changed clip always gets
 * a new source.
 */
@UnstableApi
private class ClipChangeRecreates(source: MediaSource) : WrappingMediaSource(source) {
    override fun canUpdateMediaItem(mediaItem: MediaItem): Boolean =
        mediaItem.clippingConfiguration == getMediaItem().clippingConfiguration && super.canUpdateMediaItem(mediaItem)
}

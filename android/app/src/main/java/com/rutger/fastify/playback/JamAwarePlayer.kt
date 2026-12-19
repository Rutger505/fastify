package com.rutger.fastify.playback

import androidx.media3.common.ForwardingPlayer
import androidx.media3.common.Player
import com.rutger.fastify.core.RemoteCommand
import com.rutger.fastify.core.RemoteTrack
import com.rutger.fastify.diag.AppLog

private const val TAG = "Session"

/**
 * The session's player (notification, lock screen, Bluetooth, the app's controller): while a
 * Jam guest plays the Jam here, skips and seeks go to the Jam ([JamController.redirect]) and
 * come back as Connect commands on the raw player. Play/queue add: [PlayerConnection].
 */
class JamAwarePlayer(
    player: Player,
    private val jam: JamController,
    /** Package of the controller calling now, for the log (who paused?). */
    private val caller: () -> String,
) : ForwardingPlayer(player) {
    // The PLAY/PAUSE line (PlaybackLog) names the controller.
    override fun play() = PlaySource.with(caller()) { super.play() }
    override fun pause() = PlaySource.with(caller()) { super.pause() }
    override fun stop() { AppLog.i(TAG, "stop by ${caller()}"); super.stop() }
    override fun setPlayWhenReady(playWhenReady: Boolean) = PlaySource.with(caller()) { super.setPlayWhenReady(playWhenReady) }


    override fun seekToNext() { if (!redirect("skip next", RemoteCommand.SkipNext)) super.seekToNext() }
    override fun seekToNextMediaItem() { if (!redirect("skip next", RemoteCommand.SkipNext)) super.seekToNextMediaItem() }
    override fun seekToPrevious() { if (!redirect("skip prev", RemoteCommand.SkipPrev)) previousInHistory { super.seekToPrevious() } }
    override fun seekToPreviousMediaItem() { if (!redirect("skip prev", RemoteCommand.SkipPrev)) previousInHistory { super.seekToPreviousMediaItem() } }

    /** On the raw player: [seekTo] here would go to the Jam redirect again. */
    private fun previousInHistory(previous: () -> Unit) = wrappedPlayer.seekToPreviousInHistory(previous)

    override fun seekTo(positionMs: Long) {
        // positionMs is in the clip (trim); the Jam gets the track position, comes back via ConnectTarget.
        if (!redirect("seek to ${positionMs / 1000}s", RemoteCommand.SeekTo(trackPosition(positionMs)))) super.seekTo(positionMs)
    }

    /** Logs the action with its source; true: the Jam host does it (comes back via Connect). */
    private fun trackPosition(clipMs: Long): ULong =
        (currentMediaItem?.toTrackPositionMs(clipMs) ?: clipMs.coerceAtLeast(0)).toULong()

    private fun redirect(what: String, cmd: RemoteCommand): Boolean =
        jam.redirect(cmd).also { AppLog.i(TAG, "$what by ${caller()}" + if (it) " (sent to the Jam)" else "") }

    /** Queue tap: the Jam knows our items by the uids ConnectTarget publishes. */
    override fun seekTo(mediaItemIndex: Int, positionMs: Long) {
        val sameTrack = mediaItemIndex == currentMediaItemIndex
        val cmd = when {
            mediaItemIndex !in 0 until mediaItemCount -> null
            sameTrack -> RemoteCommand.SeekTo(trackPosition(positionMs))
            else -> getMediaItemAt(mediaItemIndex).let { item ->
                val provider = if (item.isQueued) "queue" else if (item.isAutoplay) "autoplay" else "context"
                RemoteCommand.SkipTo(RemoteTrack("spotify:track:${item.mediaId}", item.uid, provider, "", item.queueMeta))
            }
        }
        if (cmd == null || !redirect("jump to item $mediaItemIndex", cmd)) super.seekTo(mediaItemIndex, positionMs)
    }
}

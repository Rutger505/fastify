package com.rutger.fastify.playback

import android.content.Context
import android.database.ContentObserver
import android.media.AudioManager
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.provider.Settings
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import androidx.media3.exoplayer.ExoPlayer
import com.rutger.fastify.container
import com.rutger.fastify.core.ConnectReceiver
import com.rutger.fastify.core.ConnectRequest
import com.rutger.fastify.core.FastifyCore
import com.rutger.fastify.core.IncomingRequest
import com.rutger.fastify.core.LocalPlayer
import com.rutger.fastify.core.Origin
import com.rutger.fastify.core.RemoteCommand
import com.rutger.fastify.core.RemoteTrack
import com.rutger.fastify.core.TrackInfo
import com.rutger.fastify.core.UpcomingEntry
import com.rutger.fastify.core.planSetQueue
import com.rutger.fastify.core.repeatFromFlags
import com.rutger.fastify.core.skipTarget
import com.rutger.fastify.core.startIndex
import com.rutger.fastify.data.toTrack
import com.rutger.fastify.diag.AppLog
import kotlin.coroutines.cancellation.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/**
 * This phone as a real Spotify Connect device, while the playback service runs: other devices
 * (desktop app) list it, transfer playback here and control it. Their commands arrive through
 * the Rust core and run on [player]; every local change is published back so they show the
 * phone's live state. Playing here makes the phone the account's active device (the other one
 * stops); when another device takes over, the phone pauses.
 *
 * Queue items are identified by their [uid] extra (SkipNext/SetQueue refer to them).
 */
@UnstableApi
class ConnectTarget(
    context: Context,
    private val player: ExoPlayer,
    private val core: () -> FastifyCore,
    private val playOrder: () -> List<Int>,
    /** What the queue was started from (spotify:playlist:...), and setting it for a new queue. */
    private val contextUri: () -> String?,
    private val setContext: (String?) -> Unit,
    /** Puts upcoming items (uids) in this order and these sections; the others stay behind them. */
    private val arrangeUpcoming: (List<String>, Map<String, Origin>) -> Unit,
) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val audio = context.getSystemService(AudioManager::class.java)
    private val resolver = context.contentResolver
    private val trims = context.container.trims
    private val name = "Fastify (${Build.MODEL})"
    /**
     * Calls into the core, off the main thread but in order: the state must be in before a
     * reply or activation, which PUT it right away (else the other device sees the old track).
     */
    private val ops = Channel<Op>(Channel.UNLIMITED)
    private var debounce: Job? = null
    /** First use is off the main thread ([ops], the request loop): it loads the core. */
    private val receiver by lazy { ConnectReceiver(core()) }

    private sealed interface Op {
        /** [volumeStep] of [volumeMax]: the core turns it into [LocalPlayer.volume]. */
        data class Publish(val player: LocalPlayer, val volumeStep: UInt, val volumeMax: UInt, val playing: Boolean, val idle: Boolean) : Op
        data class Complete(val id: ULong, val ok: Boolean, val note: String) : Op
    }

    fun start() {
        player.addListener(listener)
        // Volume keys etc. aren't player events: publish the phone's volume right when it changes.
        lastVolumeIndex = audio.getStreamVolume(AudioManager.STREAM_MUSIC)
        resolver.registerContentObserver(Settings.System.CONTENT_URI, true, volumeObserver)
        scope.launch(Dispatchers.IO) {
            for (op in ops) {
                runCatching {
                    when (op) {
                        // Forced: player events are already coalesced, and a short seek must get out too.
                        is Op.Publish -> receiver.publish(
                            op.player.copy(volume = receiver.volumeOut(op.volumeStep, op.volumeMax)), op.playing, op.idle, force = true,
                        )
                        is Op.Complete -> receiver.complete(op.id, op.ok, op.note)
                    }
                }.onFailure { AppLog.w(TAG, "core ${op.javaClass.simpleName}", it, repeated = true) }
            }
        }
        publishNow()
        scope.launch {
            while (isActive) {
                try {
                    handle(withContext(Dispatchers.IO) { receiver.nextRequest() })
                } catch (e: CancellationException) {
                    throw e
                } catch (e: Exception) {
                    // The core retries failed polls itself: this is the core not starting.
                    AppLog.w(TAG, "requests", e, repeated = true)
                    delay(REQUESTS_RETRY_MS)
                }
            }
        }
    }

    fun stop() {
        player.removeListener(listener)
        resolver.unregisterContentObserver(volumeObserver)
        scope.cancel()
        // Back to a hidden observer: the device can't be reached without the service.
        Thread { runCatching { receiver.detach() } }.start()
    }

    /** Runs a request; the core logs it with what it did and replies. */
    private fun handle(req: IncomingRequest) {
        val source = if (req.command is ConnectRequest.Deactivated) "Connect: another device took over (event #${req.id})"
            else "Connect request #${req.id}"
        val result = runCatching { PlaySource.with(source) { execute(req.command) } }
        val note = result.fold({ it }, { "${it.javaClass.simpleName}: ${it.message}" })
        publishNow()
        ops.trySend(Op.Complete(req.id, result.isSuccess, "$note; now ${playerState()}"))
    }

    private fun playerState() = "${player.currentMediaItem?.mediaId ?: "-"} @${player.currentPosition / 1000}s, " +
        "${if (player.playWhenReady) "playing" else "paused"}, ${player.mediaItemCount} items"

    /** Runs cmd on the player; returns what it did, for the log. */
    private fun execute(cmd: ConnectRequest): String = when (cmd) {
        is ConnectRequest.Load -> load(cmd)
        ConnectRequest.Pause, ConnectRequest.Deactivated -> {
            val was = player.playWhenReady
            player.pause()
            if (was) "paused" else "already paused"
        }
        ConnectRequest.Resume -> {
            check(player.mediaItemCount > 0) { "nothing loaded" }
            if (player.playbackState == Player.STATE_IDLE) player.prepare()
            if (player.playbackState == Player.STATE_ENDED) player.seekTo(player.currentMediaItemIndex, 0)
            val was = player.playWhenReady
            player.play()
            if (was) "already playing" else "resumed"
        }
        is ConnectRequest.SkipNext -> skipNext(cmd.track)
        ConnectRequest.SkipPrev -> { player.seekToPreviousInHistory(player::seekToPrevious); "skip prev" }
        is ConnectRequest.SeekTo -> {
            // Remotes seek in the full track; the player is in the trimmed clip.
            val track = cmd.positionMs.toLong()
            val clip = player.currentMediaItem?.toClipPositionMs(track) ?: track
            player.seekTo(clip)
            "seek to ${track / 1000}s" + if (clip != track) " (clip ${clip / 1000}s)" else ""
        }
        is ConnectRequest.SetOptions -> {
            cmd.shuffle?.let { player.shuffleModeEnabled = it }
            repeatFromFlags(player.repeat, cmd.repeatContext, cmd.repeatTrack)?.let { player.repeat = it }
            "options shuffle ${cmd.shuffle}, repeat context ${cmd.repeatContext}, track ${cmd.repeatTrack}"
        }
        is ConnectRequest.AddToQueue -> {
            player.addQueued(cmd.track.toTrack().toMediaItem(queued = true, addedBy = cmd.meta.addedBy, queueMeta = cmd.meta.metadata))
            "queued ${cmd.track.id}" + if (cmd.meta.addedBy.isNotEmpty()) " (added by ${cmd.meta.addedBy})" else ""
        }
        is ConnectRequest.SetQueue -> { setQueue(cmd.next, cmd.added); "queue set: ${cmd.next.size} next, ${cmd.added.size} added" }
        is ConnectRequest.Metadata -> { fillStubs(cmd); "metadata for ${cmd.tracks.size} tracks, ${cmd.missing.size} missing" }
        is ConnectRequest.Volume -> {
            val max = audio.getStreamMaxVolume(AudioManager.STREAM_MUSIC)
            val index = receiver.volumeIn(cmd.volume, max.toUInt()).toInt()
            audio.setStreamVolume(AudioManager.STREAM_MUSIC, index, 0)
            "volume $index/$max"
        }
    }

    private fun upcoming(): List<Int> = playOrder().let { it.drop(it.indexOf(player.currentMediaItemIndex) + 1) }

    /** Another device's edit of the upcoming list ([planSetQueue]; Jam guests queue this way). */
    private fun setQueue(next: List<RemoteTrack>, added: List<TrackInfo>) {
        val plan = planSetQueue(upcoming().map(::uid), next, added.map { it.id })
        for (a in plan.add) {
            val t = next[a.nextIndex.toInt()]
            player.addQueued(
                added[a.addedIndex.toInt()].toTrack().toMediaItem(
                    autoplay = t.provider == Origin.AUTOPLAY.provider, queued = t.provider == Origin.QUEUED.provider, uid = a.uid,
                    addedBy = t.addedBy, queueMeta = t.metadata,
                ),
            )
        }
        val remove = plan.remove.toSet()
        upcoming().filter { uid(it) in remove }.sortedDescending().forEach(player::removeMediaItem)
        val sections = next.mapNotNull { t -> Origin.entries.find { it.provider == t.provider }?.let { t.uid to it } }.toMap()
        arrangeUpcoming(plan.order, sections)
    }

    /** The upcoming list with [order] (uids) and [sections] applied, as a command for a Jam. */
    fun setQueueCommand(order: List<String>, sections: Map<String, Origin>, revision: String): RemoteCommand {
        val byUid = upcoming().associateBy(::uid)
        val next = order.take(MAX_NEXT).mapNotNull { byUid[it] }.map { i ->
            val t = remoteTrack(i)
            val section = sections[t.uid]?.provider ?: t.provider
            if (section == t.provider) t else t.copy(provider = section, addedBy = "", metadata = emptyMap())
        }
        val played = playOrder().takeWhile { it != player.currentMediaItemIndex }
        return RemoteCommand.SetQueue(next, played.takeLast(MAX_PREV).map(::remoteTrack), revision)
    }

    private fun isStub(index: Int) = player.getMediaItemAt(index).mediaMetadata.title.isNullOrEmpty()

    /** Metadata for the stubs of a big Load: replace them in runs (one timeline change each). */
    private fun fillStubs(cmd: ConnectRequest.Metadata) {
        val byId = cmd.tracks.associateBy { it.id }
        var i = 0
        while (i < player.mediaItemCount) {
            val run = ArrayList<MediaItem>()
            var j = i
            while (j < player.mediaItemCount && isStub(j)) {
                val old = player.getMediaItemAt(j)
                val info = byId[old.mediaId] ?: break
                // Same clipping as the old item, else ExoPlayer can't update it in place (re-prepares the current one).
                run += info.toTrack().toMediaItem(old.isAutoplay, old.isQueued, old.uid)
                    .buildUpon().setClippingConfiguration(old.clippingConfiguration).build()
                j++
            }
            if (run.isEmpty()) i++ else { player.replaceMediaItems(i, j, run); i = j }
        }
        val missing = cmd.missing.toSet()
        (0 until player.mediaItemCount)
            .filter { it != player.currentMediaItemIndex && isStub(it) && player.getMediaItemAt(it).mediaId in missing }
            .sortedDescending()
            .forEach(player::removeMediaItem)
    }

    private fun load(cmd: ConnectRequest.Load): String {
        val items = cmd.tracks.map { it.toTrack().toMediaItem() }
        check(items.isNotEmpty()) { "no tracks" }
        val shuffle = cmd.shuffle ?: player.shuffleModeEnabled
        val start = startIndex(cmd.startIndex, shuffle, cmd.tracks.map { it.title.isNotEmpty() }).toInt()
        setContext(cmd.contextUri)
        // Off and on again: the service reshuffles with the start track first.
        player.shuffleModeEnabled = false
        // Transfers carry the full-track position; the start item may be trimmed.
        player.setMediaItems(items, start, trims.toClipPositionMs(items[start].mediaId, cmd.positionMs.toLong()))
        if (cmd.queued.isNotEmpty()) {
            // Who queued what (Jam): the sender's entries in order, matched by uri.
            val meta = cmd.queuedMeta.toMutableList()
            player.addMediaItems(start + 1, cmd.queued.map { t ->
                val m = meta.indexOfFirst { it.uri == "spotify:track:${t.id}" }.takeIf { it >= 0 }?.let(meta::removeAt)
                t.toTrack().toMediaItem(queued = true, addedBy = m?.addedBy.orEmpty(), queueMeta = m?.metadata.orEmpty())
            })
        }
        player.shuffleModeEnabled = shuffle
        repeatFromFlags(player.repeat, cmd.repeatContext, cmd.repeatTrack)?.let { player.repeat = it }
        player.prepare()
        player.playWhenReady = !cmd.paused
        return "loaded ${items.size} tracks (+${cmd.queued.size} queued) at $start @${cmd.positionMs.toLong() / 1000}s, " +
            if (cmd.paused) "paused" else "play"
    }

    private fun skipNext(track: RemoteTrack?): String {
        if (track != null) {
            val upcoming = upcoming()
            val target = skipTarget(upcoming.map { UpcomingEntry(uid(it), player.getMediaItemAt(it).mediaId) }, track)
            if (target != null) {
                val index = upcoming[target.toInt()]
                player.seekTo(index, 0)
                player.play()
                return "skip to item $index"
            }
        }
        player.seekToNext()
        return if (track != null) "skip next (${track.uri} not in the queue)" else "skip next"
    }

    private fun uid(index: Int) = player.getMediaItemAt(index).uid

    /** Full track length (player.duration is only the clip when trimmed). */
    private fun trackDurationMs(): Long {
        val item = player.currentMediaItem
        val playerMs = player.duration.takeIf { it != C.TIME_UNSET && it > 0 }
        val metaMs = item?.mediaMetadata?.durationMs?.takeIf { it > 0 }
        if (item == null || !item.isTrimmed) return playerMs ?: metaMs ?: 0
        return metaMs ?: playerMs?.let { it + item.trimStartMs } ?: 0
    }

    private fun remoteTrack(index: Int): RemoteTrack {
        val item = player.getMediaItemAt(index)
        // Our own adds have no Spotify metadata; never publish the local marker.
        val addedBy = item.addedBy?.takeUnless { it == ADDED_BY_YOU }.orEmpty()
        return RemoteTrack("spotify:track:${item.mediaId}", uid(index), item.origin.provider, addedBy, item.queueMeta)
    }

    private fun publish() {
        debounce?.cancel()
        debounce = scope.launch {
            delay(PUBLISH_DEBOUNCE_MS)
            publishNow()
        }
    }

    private fun publishNow() {
        debounce?.cancel()
        val count = player.mediaItemCount
        val cur = player.currentMediaItemIndex
        val order = if (count > 0) playOrder() else emptyList()
        val pos = order.indexOf(cur)
        val playing = player.playWhenReady && player.playbackState in setOf(Player.STATE_READY, Player.STATE_BUFFERING)
        val max = audio.getStreamMaxVolume(AudioManager.STREAM_MUSIC)
        val volumeIndex = audio.getStreamVolume(AudioManager.STREAM_MUSIC)
        val state = LocalPlayer(
            name = name,
            track = if (count > 0 && cur in 0 until count) remoteTrack(cur) else null,
            isPlaying = playing,
            isBuffering = player.playbackState == Player.STATE_BUFFERING,
            // Real track position + full duration: remotes know nothing of the trim (player is clip-relative).
            positionMs = (player.currentMediaItem?.toTrackPositionMs(player.currentPosition)
                ?: player.currentPosition.coerceAtLeast(0)).toULong(),
            positionAtMs = System.currentTimeMillis().toULong(),
            durationMs = trackDurationMs().toULong(),
            shuffle = player.shuffleModeEnabled,
            repeatContext = player.repeatMode != Player.REPEAT_MODE_OFF,
            repeatTrack = player.repeatMode == Player.REPEAT_MODE_ONE,
            contextUri = contextUri(),
            prevTracks = if (pos > 0) order.subList((pos - MAX_PREV).coerceAtLeast(0), pos).map(::remoteTrack) else emptyList(),
            nextTracks = if (pos >= 0) order.drop(pos + 1).take(MAX_NEXT).map(::remoteTrack) else emptyList(),
            volume = 0u,
        )
        ops.trySend(Op.Publish(state, volumeIndex.toUInt(), max.toUInt(), playing = player.isPlaying, idle = count == 0))
    }

    /** STREAM_MUSIC index last seen by [volumeObserver]; other settings changes don't count. */
    private var lastVolumeIndex = 0

    private val volumeObserver = object : ContentObserver(Handler(Looper.getMainLooper())) {
        override fun onChange(selfChange: Boolean) {
            val index = audio.getStreamVolume(AudioManager.STREAM_MUSIC)
            if (index == lastVolumeIndex) return
            lastVolumeIndex = index
            AppLog.i(TAG, "phone volume -> $index/${audio.getStreamMaxVolume(AudioManager.STREAM_MUSIC)}")
            publishNow()
        }
    }

    private val listener = object : Player.Listener {
        override fun onIsPlayingChanged(isPlaying: Boolean) {
            // Playing here takes over from whatever device was active (with the playing state).
            if (isPlaying) publishNow()
        }

        override fun onTimelineChanged(timeline: androidx.media3.common.Timeline, reason: Int) {
            if (timeline.isEmpty) publishNow()
        }

        override fun onEvents(player: Player, events: Player.Events) = publish()
    }

    private companion object {
        const val TAG = "ConnectTarget"
        const val PUBLISH_DEBOUNCE_MS = 150L
        const val REQUESTS_RETRY_MS = 2_000L
        const val MAX_PREV = 10
        const val MAX_NEXT = 80
    }
}

package com.rutger.fastify.playback

import android.content.ComponentName
import android.content.Context
import android.os.Bundle
import androidx.core.content.ContextCompat
import androidx.media3.common.DeviceInfo
import androidx.media3.common.MediaItem
import androidx.media3.common.PlaybackException
import androidx.media3.common.Player
import androidx.media3.session.MediaController
import androidx.media3.session.SessionCommand
import androidx.media3.session.SessionToken
import com.google.common.util.concurrent.ListenableFuture
import com.rutger.fastify.core.RemoteCommand
import com.rutger.fastify.core.queuedToCarry
import com.rutger.fastify.core.startIndex
import com.rutger.fastify.data.Track
import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.diag.UiLog
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch

data class PlayerUiState(
    val connected: Boolean = false,
    val current: Track? = null,
    val isPlaying: Boolean = false,
    val buffering: Boolean = false,
    /** Epoch ms since which play is on but the player is buffering (no audio yet), 0 = not waiting. */
    val waitingSinceMs: Long = 0,
    /** Local trimmed track: relative to the clip, like [durationMs] (see playback/Trim.kt). */
    val positionMs: Long = 0,
    val durationMs: Long = 0,
    val shuffle: Boolean = false,
    val repeatMode: Int = Player.REPEAT_MODE_OFF,
    val queue: List<Track> = emptyList(),
    /** Queue indices in play order: shuffled order when shuffle is on. */
    val order: List<Int> = emptyList(),
    val index: Int = 0,
    /** Queue index where autoplay recommendations start, -1 when there are none. */
    val autoplayFrom: Int = -1,
    /** Queue indices added by hand. */
    val queued: Set<Int> = emptySet(),
    /** Queued items' adder (Jam): Spotify username/id or [ADDED_BY_YOU]; unknown ones missing. */
    val addedBy: Map<Int, String> = emptyMap(),
    val error: String? = null,
    /** Name of the Spotify Connect device being controlled, null = playing on this phone. */
    val remoteDevice: String? = null,
    /** What the queue was started from (spotify:playlist:...), null = unknown/none. */
    val contextUri: String? = null,
    /** Device a transfer is moving playback to, until it's active there. */
    val switchingTo: String? = null,
)

/**
 * UI-side handle to the playback service through a MediaController. Main thread only.
 * While [remote] controls another Spotify Connect device, [state] and the commands go there.
 */
class PlayerConnection(
    private val context: Context,
    val remote: ConnectRemote,
    private val shuffles: ShuffleStore,
    val contextTitles: ContextTitles,
    /** Why the service skipped a track (unplayable), shown like a player error. */
    private val skipped: StateFlow<String?>,
    private val jam: () -> JamController,
) {
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val _state = MutableStateFlow(PlayerUiState())
    val state: StateFlow<PlayerUiState> = combine(_state, remote.ui, remote.switching, skipped) { local, r, sw, skip ->
        (r ?: local.copy(error = local.error ?: skip)).let { if (sw != null) it.copy(switchingTo = sw.name) else it }
    }
        .stateIn(scope, SharingStarted.Eagerly, PlayerUiState())

    /** Local playback state, also while a remote device is controlled. */
    val localState: StateFlow<PlayerUiState> = _state
    private val remoteOn get() = remote.target.value != null

    private var future: ListenableFuture<MediaController>? = null
    private var controller: MediaController? = null
    private var ticker: Job? = null
    private var pending: (MediaController.() -> Unit)? = null
    /** The session showed the Connect device ([ConnectRemotePlayer]) at the last refresh. */
    private var sessionRemote = false

    fun connect() {
        if (future != null) return
        val token = SessionToken(context, ComponentName(context, PlaybackService::class.java))
        val f = MediaController.Builder(context, token)
            .setListener(object : MediaController.Listener {
                override fun onExtrasChanged(controller: MediaController, extras: Bundle) = refresh(full = false)
            })
            .buildAsync()
        future = f
        f.addListener({
            val c = runCatching { f.get() }.getOrNull() ?: return@addListener
            controller = c
            c.addListener(listener)
            refresh(full = true)
            pending?.invoke(c)
            pending = null
        }, ContextCompat.getMainExecutor(context))
        ticker = scope.launch {
            while (isActive) {
                controller?.let { c ->
                    if (c.isPlaying && !c.isRemote) _state.value = _state.value.copy(positionMs = c.currentPosition)
                }
                delay(500)
            }
        }
    }

    fun disconnect() {
        ticker?.cancel()
        future?.let { MediaController.releaseFuture(it) }
        future = null
        controller = null
        _state.value = _state.value.copy(connected = false)
    }

    /**
     * Play [tracks] from [startIndex] (-1 = from the top: a random track when shuffling).
     * `contextUri`: what the tracks are (spotify:playlist:..., album, artist, collection), seeds autoplay.
     * `contextTitle`: its name, shown in the player header.
     * [shuffle] null: the context's own shuffle mode ([ShuffleStore]); no context keeps the
     * current mode. Shuffle is switched off and back on around the swap so the service
     * reshuffles with the start track first. Unplayed hand-queued tracks stay, right after the
     * start track; the history starts fresh.
     */
    fun play(tracks: List<Track>, startIndex: Int = -1, shuffle: Boolean? = null, contextUri: String? = null, contextTitle: String? = null) {
        tap("play ${tracks.getOrNull(startIndex.coerceAtLeast(0))?.id ?: "-"} (index $startIndex of ${tracks.size}, context ${contextUri ?: "-"}, shuffle ${shuffle ?: "stored"})")
        if (contextUri != null && contextTitle != null) contextTitles.set(contextUri, contextTitle)
        val sh = shuffle ?: contextUri?.let(shuffles::get)
        // Jam guest listening here: the Jam plays it (on every device), then relays it back.
        if (!remoteOn && tracks.isNotEmpty() && jam().guestSessionId != null) {
            val start = if (startIndex >= 0) startIndex.coerceAtMost(tracks.lastIndex) else 0
            if (jam().redirect(RemoteCommand.Play(contextUri, tracks.map { it.id }, start.toUInt(), 0UL, sh))) return
        }
        if (remoteOn && tracks.isNotEmpty()) {
            val on = sh ?: state.value.shuffle
            val start = startOf(tracks, startIndex, on)
            return remote.play(tracks, start, sh, contextUri)
        }
        playLocal(tracks, startIndex, sh, contextUri)
    }

    private fun startOf(tracks: List<Track>, index: Int, shuffle: Boolean): Int =
        startIndex(index, shuffle, tracks.map { it.title.isNotEmpty() }).toInt()

    private fun playLocal(tracks: List<Track>, startIndex: Int, shuffle: Boolean?, contextUri: String?) = withController {
        if (tracks.isEmpty()) return@withController
        val sh = shuffle ?: shuffleModeEnabled
        val start = startOf(tracks, startIndex, sh)
        val carried = carriedQueued()
        if (carried.isNotEmpty()) AppLog.i("Playback", "new context: ${carried.size} unplayed queued tracks stay after the start track")
        val items = tracks.map { it.toMediaItem() }.toMutableList().apply { addAll(start + 1, carried) }
        setContext(contextUri)
        shuffleModeEnabled = false
        setMediaItems(items, start, 0)
        shuffleModeEnabled = sh
        prepare()
        play()
    }

    /** Hand-queued items not played yet, as they are (uid, adder, metadata), in play order. */
    private fun MediaController.carriedQueued(): List<MediaItem> {
        if (mediaItemCount == 0 || isRemote) return emptyList()
        val items = (0 until mediaItemCount).map(::getMediaItemAt)
        val carry = queuedToCarry(items.map { it.origin }, playOrder(this).map { it.toUInt() }, currentMediaItemIndex.toUInt())
        return carry.map { items[it.toInt()] }
    }

    fun togglePlay() = tap(if (_state.value.isPlaying) "pause" else "play").let { if (remoteOn) remote.togglePlay() else withController {
        if (playbackState == Player.STATE_IDLE) prepare()
        // Buffering with play on counts as playing (UI shows pause): tapping pauses, no repeat play().
        if (isPlaying || (playWhenReady && playbackState == Player.STATE_BUFFERING)) pause() else play()
    } }

    fun next() = tap("next").let { if (remoteOn) remote.next() else withController { seekToNext() } }
    fun previous() = tap("previous").let { if (remoteOn) remote.previous() else withController { seekToPrevious() } }

    /** Always the previous track (no restart-current-track rule), for the mini player swipe. */
    fun previousTrack() = tap("previous track").let { if (remoteOn) remote.previous() else withController { seekToPreviousMediaItem() } }
    fun seekTo(ms: Long) = tap("seek ${_state.value.positionMs / 1000} s -> ${ms / 1000} s").let { if (remoteOn) remote.seekTo(ms) else withController { seekTo(ms) } }
    fun playQueueIndex(index: Int) = tap("queue item $index").let { if (remoteOn) remote.playQueueIndex(index) else withController { seekTo(index, 0); play() } }
    /** The player's shuffle button: the loaded queue (the service remembers it for its context). */
    fun toggleShuffle() {
        tap("shuffle ${if (_state.value.shuffle) "off" else "on"}")
        if (!remoteOn) return withController { shuffleModeEnabled = !shuffleModeEnabled }
        val s = state.value
        s.contextUri?.let { shuffles.set(it, !s.shuffle) }
        remote.toggleShuffle()
    }

    /** Shuffle mode of [contextUri]: live when it's what's loaded, else what it'll start in. */
    fun shuffleOf(contextUri: String?, s: PlayerUiState, stored: Set<String>): Boolean =
        if (contextUri == null || isLoaded(contextUri, s)) s.shuffle else contextUri in stored

    /** Shuffle button on a playlist/album/artist page: only that context, not what's playing elsewhere. */
    fun toggleShuffle(contextUri: String?) {
        val s = state.value
        if (contextUri == null || isLoaded(contextUri, s)) toggleShuffle()
        else {
            UiLog.tap("shuffle ${if (shuffles.get(contextUri)) "off" else "on"} for $contextUri (not loaded: stored for its next play)")
            shuffles.set(contextUri, !shuffles.get(contextUri))
        }
    }

    private fun isLoaded(contextUri: String, s: PlayerUiState) = s.current != null && s.contextUri == contextUri
    fun cycleRepeat() = tap("repeat (was ${_state.value.repeatMode})").let { if (remoteOn) remote.cycleRepeat() else withController {
        repeatMode = when (repeatMode) {
            Player.REPEAT_MODE_OFF -> Player.REPEAT_MODE_ALL
            Player.REPEAT_MODE_ALL -> Player.REPEAT_MODE_ONE
            else -> Player.REPEAT_MODE_OFF
        }
    } }

    fun stopAndClear() {
        tap("stop and clear")
        if (remoteOn) { remote.pause(); remote.detach(dismiss = true) }
        withController { setContext(null); stop(); clearMediaItems() }
    }

    /** Device picker "This phone": transfer playback from the active device here. */
    fun transferHere() {
        tap("device picker: this phone")
        val active = remote.state.value?.activeDeviceId
        if (active == null) remote.detach(dismiss = true) else remote.transfer(from = active, to = null)
    }

    /**
     * Device picker: move playback to [deviceId], from whichever device plays now (this phone
     * included). Nothing loaded anywhere: just control that device.
     */
    /**
     * Device picker / cast: move what the player UI shows to [deviceId]. The source is the device
     * whose state the UI shows: the attached remote, else this phone when it has something loaded
     * (also when another device is active but paused: the user sees and casts the phone's queue),
     * else the active device.
     */
    fun transferTo(deviceId: String) {
        tap("device picker: ${remote.state.value?.devices?.find { it.id == deviceId }?.name ?: deviceId}")
        val cluster = remote.state.value
        val active = cluster?.activeDeviceId
        val attached = remote.target.value
        val local = _state.value.current
        fun nameOf(id: String) = cluster?.devices?.find { it.id == id }?.name ?: id
        val toName = nameOf(deviceId)
        AppLog.d(TAG, "transfer to $toName: decide source (active ${active?.let { nameOf(it) } ?: "none/phone"}, " +
            "attached ${attached?.let { nameOf(it) } ?: "none"}, phone track ${local?.id ?: "none"})")
        when {
            active == deviceId -> {
                AppLog.i(TAG, "transfer to $toName: already active, attach only")
                remote.attach(deviceId)
            }
            attached != null && active != null -> {
                AppLog.i(TAG, "transfer to $toName: source ${nameOf(active)} (player UI shows that device)")
                remote.transfer(from = active, to = deviceId)
            }
            local != null -> {
                AppLog.i(TAG, "transfer to $toName: source this phone (track ${local.id}" +
                    (active?.let { ", active ${nameOf(it)} ignored" } ?: "") + ")")
                remote.transfer(from = null, to = deviceId)
            }
            active != null -> {
                AppLog.i(TAG, "transfer to $toName: source ${nameOf(active)} (phone has nothing loaded)")
                remote.transfer(from = active, to = deviceId)
            }
            else -> {
                AppLog.i(TAG, "transfer to $toName: nothing loaded anywhere, attach only")
                remote.attach(deviceId)
            }
        }
    }

    private fun MediaController.setContext(uri: String?) {
        sendCustomCommand(
            SessionCommand(CMD_SET_CONTEXT, Bundle.EMPTY),
            Bundle().apply { uri?.let { putString(ARG_CONTEXT_URI, it) } },
        )
    }

    // "Add to queue" items play after the current track and earlier queued ones, before the rest
    // of the playlist (like Spotify). In shuffle mode the service keeps them in that spot.
    fun addToQueue(track: Track) = tap("add to queue ${track.id}").let { if (remoteOn) remote.addToQueue(track)
    else if (jam().redirect(RemoteCommand.AddToQueue(track.id))) Unit
    else withController {
        addQueued(track.toMediaItem(queued = true))
    } }

    fun removeFromQueue(index: Int) = tap("remove queue item $index").let { if (remoteOn) remote.removeFromQueue(index) else withController {
        val order = playOrder(this)
        if (index in 0 until mediaItemCount && order.indexOf(index) > order.indexOf(currentMediaItemIndex)) removeMediaItem(index)
        else AppLog.d(TAG, "remove queue item $index ignored (current, played or out of range, $mediaItemCount items)")
    } }

    /**
     * Live position in the full track, for lyrics sync (the state ticker only updates twice a
     * second). Unlike [PlayerUiState.positionMs], which is relative to a trimmed track's clip.
     */
    fun position(): Long = if (remoteOn) remote.position() else controller?.let { c ->
        c.currentMediaItem?.toTrackPositionMs(c.currentPosition) ?: c.currentPosition
    } ?: _state.value.positionMs

    private fun tap(action: String) = UiLog.tap(action, remote.target.value?.let { id -> "Connect device " + (remote.state.value?.devices?.find { it.id == id }?.name ?: id) } ?: "this phone")

    private fun withController(block: MediaController.() -> Unit) {
        val c = controller
        if (c != null) block(c) else {
            AppLog.d(TAG, "no MediaController yet: command waits for the connection" + if (pending != null) ", replaces the one waiting" else "")
            pending = block
            connect()
        }
    }

    /** Session player is the Connect device, not the phone's ExoPlayer (see PlaybackService.route). */
    private val MediaController.isRemote get() = deviceInfo.playbackType == DeviceInfo.PLAYBACK_TYPE_REMOTE

    private fun refresh(full: Boolean) {
        val c = controller ?: return
        // Remote state comes from [remote]; keep the phone's last state until the session is back.
        if (c.isRemote) { sessionRemote = true; return }
        val whole = full || sessionRemote
        sessionRemote = false
        val before = _state.value
        // Playing on the phone (notification, Bluetooth, a transfer here) ends remote control.
        if (c.isPlaying && !before.isPlaying) remote.detach(dismiss = false)
        val queue = if (whole) (0 until c.mediaItemCount).map { c.getMediaItemAt(it).toTrack() } else _state.value.queue
        val autoplayFrom = if (whole) (0 until c.mediaItemCount).firstOrNull { c.getMediaItemAt(it).isAutoplay } ?: -1
        else _state.value.autoplayFrom
        _state.value = PlayerUiState(
            connected = true,
            current = c.currentMediaItem?.toTrack(),
            isPlaying = c.isPlaying,
            buffering = c.playbackState == Player.STATE_BUFFERING,
            waitingSinceMs = if (c.playWhenReady && c.playbackState == Player.STATE_BUFFERING) {
                before.waitingSinceMs.takeIf { it > 0 } ?: System.currentTimeMillis()
            } else 0,
            positionMs = c.currentPosition,
            // Trimmed tracks: position and duration are the clip's (seekbar shows 0..clip length).
            durationMs = c.duration.takeIf { it > 0 }
                ?: c.currentMediaItem?.let { it.clipDurationMs() ?: it.mediaMetadata.durationMs } ?: 0,
            shuffle = c.shuffleModeEnabled,
            repeatMode = c.repeatMode,
            queue = queue,
            order = if (whole) playOrder(c) else _state.value.order,
            index = c.currentMediaItemIndex,
            autoplayFrom = autoplayFrom,
            queued = if (whole) (0 until c.mediaItemCount).filter { c.getMediaItemAt(it).isQueued }.toSet() else _state.value.queued,
            addedBy = if (whole) {
                (0 until c.mediaItemCount).mapNotNull { i ->
                    c.getMediaItemAt(i).takeIf { it.isQueued }?.addedBy?.takeIf { it.isNotEmpty() }?.let { i to it }
                }.toMap()
            } else _state.value.addedBy,
            error = c.playerError?.let(::describe),
            contextUri = c.sessionExtras.getString(ARG_CONTEXT_URI),
        )
        // E.g. another device took over and paused the phone: the remote may attach to it now.
        if (before.isPlaying != c.isPlaying || before.current?.id != _state.value.current?.id) remote.localChanged()
    }

    private val listener = object : Player.Listener {
        override fun onEvents(player: Player, events: Player.Events) {
            refresh(full = events.contains(Player.EVENT_TIMELINE_CHANGED) || events.contains(Player.EVENT_SHUFFLE_MODE_ENABLED_CHANGED))
        }

        override fun onMediaItemTransition(mediaItem: MediaItem?, reason: Int) = refresh(full = false)
    }

    private fun playOrder(c: MediaController): List<Int> {
        val t = c.currentTimeline
        if (t.isEmpty) return emptyList()
        val out = ArrayList<Int>(t.windowCount)
        var i = t.getFirstWindowIndex(c.shuffleModeEnabled)
        while (i != androidx.media3.common.C.INDEX_UNSET && out.size < t.windowCount) {
            out += i
            i = t.getNextWindowIndex(i, Player.REPEAT_MODE_OFF, c.shuffleModeEnabled)
        }
        return out
    }

    private fun describe(e: PlaybackException): String =
        e.errorCodeName + (e.cause?.message?.let { ": $it" } ?: "")

    private companion object {
        const val TAG = "Connect"
    }
}

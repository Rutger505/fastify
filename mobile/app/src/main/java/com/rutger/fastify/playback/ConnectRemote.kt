package com.rutger.fastify.playback

import androidx.media3.common.Player
import com.rutger.fastify.core.FastifyCore
import com.rutger.fastify.core.LocalPlay
import com.rutger.fastify.core.Origin
import com.rutger.fastify.core.RemoteAction
import com.rutger.fastify.core.RemoteCommand
import com.rutger.fastify.core.RemoteControl
import com.rutger.fastify.core.RemoteState
import com.rutger.fastify.core.RemoteSwitch
import com.rutger.fastify.core.RemoteTrack
import com.rutger.fastify.data.Track
import com.rutger.fastify.data.toTrack
import com.rutger.fastify.data.toTrackInfo
import com.rutger.fastify.diag.AppLog
import java.util.concurrent.ConcurrentHashMap
import kotlin.coroutines.cancellation.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock

/**
 * Spotify Connect remote: shows what another device on the account (e.g. the desktop app) plays
 * and controls it. While [target] is set, [PlayerConnection] routes the player UI here.
 *
 * Which device that is, transfers and the commands are the core's ([RemoteControl], shared with
 * the TUI); here: its state as flows for the UI, track metadata and the volume sliders.
 */
class ConnectRemote(private val core: () -> FastifyCore, private val local: () -> PlayerUiState) {
    /** One at a time: [render] publishes the core's view in order. */
    @OptIn(kotlinx.coroutines.ExperimentalCoroutinesApi::class)
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default.limitedParallelism(1))
    private val control by lazy { RemoteControl(core(), "this phone") }
    private val _state = MutableStateFlow<RemoteState?>(null)
    /** Latest cluster state with our own commands applied, null until the first one arrives. */
    val state: StateFlow<RemoteState?> = _state

    private val _target = MutableStateFlow<String?>(null)
    /** Device being controlled, null = this phone. */
    val target: StateFlow<String?> = _target

    private val _ui = MutableStateFlow<PlayerUiState?>(null)
    /** Player UI state for [target], null when controlling this phone. */
    val ui: StateFlow<PlayerUiState?> = _ui

    private val _switching = MutableStateFlow<RemoteSwitch?>(null)
    /** Device switch in progress: set on tap, cleared once playback arrived (or it failed). */
    val switching: StateFlow<RemoteSwitch?> = _switching

    /** Last failed volume change; the core keeps the other errors. */
    @Volatile private var volumeError: String? = null
    private val meta = ConcurrentHashMap<String, Track>()
    private val hydrating = Mutex()
    private var sender: Job? = null
    private var watcher: Job? = null
    private var ticker: Job? = null
    /** Started activities; an old activity's onStop can come after the new one's onStart. */
    private var starts = 0

    /** Volume set here (0..65535) and when, per device: wins over the cluster until it settles. */
    private data class Held(val volume: Int, val atMs: Long)
    private val held = MutableStateFlow<Map<String, Held>>(emptyMap())
    private val volumeWake = Channel<Unit>(Channel.CONFLATED)

    /**
     * Device volumes (0..65535) as the UI should show them: what was just set here (slider,
     * volume keys) for [VOLUME_HOLD_MS] after the last change, else the cluster's.
     */
    val volumes: StateFlow<Map<String, Int>> = combine(_state, held) { s, h ->
        s?.devices.orEmpty().associate { it.id to it.volume.toInt() } + h.mapValues { it.value.volume }
    }.stateIn(scope, SharingStarted.Eagerly, emptyMap())

    /** [volumes] for one device, current right after [setVolume] (the flow follows a bit later). */
    fun volume(deviceId: String): Int? =
        held.value[deviceId]?.volume ?: _state.value?.devices?.find { it.id == deviceId }?.volume?.toInt()

    init {
        scope.launch { sendVolumes() }
    }

    /** Watch the cluster while the app is visible. Pair every call with [stop]. */
    @Synchronized
    fun start() {
        starts++
        if (sender == null) sender = scope.launch { loop("send", control::run) }
        if (watcher?.isActive == true) return
        watcher = scope.launch {
            setLocal()
            loop("watch", control::watch)
        }
        ticker = scope.launch {
            while (isActive) {
                delay(500)
                val ui = _ui.value ?: continue
                if (ui.isPlaying) _ui.value = ui.copy(positionMs = position())
            }
        }
    }

    @Synchronized
    fun stop() {
        starts = (starts - 1).coerceAtLeast(0)
        if (starts > 0) return
        watcher?.cancel()
        ticker?.cancel()
        watcher = null
        ticker = null
    }

    /** [step] over and over; the core logs and retries what goes wrong on the network itself. */
    private suspend fun loop(what: String, step: suspend () -> Unit) {
        while (true) {
            try {
                step()
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                AppLog.w(TAG, "$what loop failed", e, repeated = true)
                delay(RETRY_MS)
            }
            render()
        }
    }

    /** Live position of the remote track, extrapolated from the last update. */
    fun position(): Long = control.position().toLong()

    /** The phone's own playback changed (paused by a takeover, started, cleared). */
    fun localChanged() {
        scope.launch { setLocal(); render() }
    }

    private fun setLocal() {
        val l = local()
        control.setLocal(LocalPlay(playing = l.isPlaying, hasTrack = l.current != null, listed = true))
    }

    /** Playback started on the phone: that ends remote control. */
    fun playingHere() {
        control.playingHere()
        update()
    }

    /** The user chose the phone: stop controlling the device (it keeps its state). */
    fun choosePhone() {
        control.chooseLocal()
        update()
    }

    private fun update() {
        scope.launch { render() }
    }

    private fun trackOf(r: RemoteTrack): Track {
        val id = r.uri.removePrefix("spotify:track:")
        return meta[id] ?: Track(id, "", "", "", null, 0)
    }

    private fun render() {
        val v = control.view()
        val s = v.state
        val changed = s != null && s.version != _state.value?.version
        val t = v.target
        _state.value = s
        _switching.value = v.switching
        _ui.value = if (s != null && t != null) uiState(s, t, v.error) else null
        _target.value = t
        // Not inline: a slow metadata fetch would hold up the watcher, which then skips states
        // (e.g. a short "active me" between two cluster updates).
        if (changed && s != null) scope.launch { hydrate(s) }
    }

    private fun uiState(s: RemoteState, target: String, error: String?): PlayerUiState {
        val name = s.devices.find { it.id == target }?.name ?: "another device"
        val prev = s.prevTracks.filter(::playable)
        val all = buildList {
            addAll(prev)
            s.track?.let(::add)
            addAll(s.nextTracks.filter(::playable))
        }
        val index = if (s.track != null) prev.size else -1
        return PlayerUiState(
            connected = true,
            current = s.track?.let(::trackOf),
            isPlaying = s.isPlaying,
            positionMs = position(),
            durationMs = s.durationMs.toLong(),
            shuffle = s.shuffle,
            repeatMode = when {
                s.repeatTrack -> Player.REPEAT_MODE_ONE
                s.repeatContext -> Player.REPEAT_MODE_ALL
                else -> Player.REPEAT_MODE_OFF
            },
            queue = all.map(::trackOf),
            order = all.indices.toList(),
            index = index.coerceAtLeast(0),
            uids = uniqueUids(all.map { it.uid.ifEmpty { it.uri } }),
            autoplay = all.indices.filter { all[it].provider == "autoplay" }.toSet(),
            queued = all.indices.filter { all[it].provider == "queue" }.toSet(),
            addedBy = all.indices.filter { all[it].provider == "queue" && all[it].addedBy.isNotEmpty() }.associateWith { all[it].addedBy },
            error = error ?: volumeError ?: s.error,
            remoteDevice = name,
            contextUri = s.contextUri,
        )
    }

    /** Delimiters, episodes etc. stay in the state (set_queue sends them back), not in the UI. */
    private fun playable(t: RemoteTrack) = t.uri.startsWith("spotify:track:")

    /** Fetch titles/covers for the visible part of the queue. */
    private suspend fun hydrate(s: RemoteState) = hydrating.withLock {
        val ids = (listOfNotNull(s.track) + s.nextTracks.filter(::playable).take(HYDRATE_AHEAD) +
            s.prevTracks.filter(::playable).takeLast(HYDRATE_BEHIND))
            .map { it.uri.removePrefix("spotify:track:") }
            .filter { !meta.containsKey(it) }
            .distinct()
        if (ids.isEmpty()) return@withLock
        runCatching { core().tracks(ids) }
            .onSuccess { infos -> infos.forEach { meta[it.id] = it.toTrack() }; render() }
            .onFailure { AppLog.w(TAG, "track metadata", it) }
    }

    // ---- Commands, to [target] ----

    private fun send(action: RemoteAction) {
        control.command(action, "app")
        update()
    }

    fun togglePlay() = send(RemoteAction.PlayPause)
    fun next() = send(RemoteAction.Next)
    /** Restarts the track after a few seconds, like the phone's own button. */
    fun previous() = send(RemoteAction.RestartOrPrevious)
    fun previousTrack() = send(RemoteAction.Previous)
    fun seekTo(ms: Long) = send(RemoteAction.SeekTo(ms.coerceAtLeast(0).toULong()))
    fun toggleShuffle() = send(RemoteAction.ToggleShuffle)
    fun cycleRepeat() = send(RemoteAction.CycleRepeat)

    fun addToQueue(track: Track) {
        meta[track.id] = track
        send(RemoteAction.Queue(track.toTrackInfo()))
    }

    /** [index] in [ui]'s queue (prev + current + next, playable only). */
    fun playQueueIndex(index: Int) {
        val cur = currentIndex() ?: return
        when {
            index > cur -> send(RemoteAction.SkipTo((index - cur - 1).toUInt()))
            index < cur -> send(RemoteAction.SkipBack((cur - index).toUInt()))
        }
    }

    fun removeFromQueue(index: Int) {
        val cur = currentIndex() ?: return
        if (index > cur) send(RemoteAction.Remove((index - cur - 1).toUInt()))
    }

    fun moveInQueue(index: Int, target: Int, section: Origin) {
        val cur = currentIndex() ?: return
        if (index > cur && target > cur) send(RemoteAction.Move((index - cur - 1).toUInt(), (target - cur - 1).toUInt(), section))
    }

    private fun currentIndex(): Int? = _state.value?.prevTracks?.count(::playable)

    fun play(tracks: List<Track>, start: Int, shuffle: Boolean?, contextUri: String?) {
        tracks.forEach { if (it.title.isNotEmpty()) meta[it.id] = it }
        send(RemoteAction.Play(contextUri, tracks.map { it.toTrackInfo() }, start.coerceAtLeast(0).toUInt(), shuffle))
    }

    fun pause() = send(RemoteAction.Pause)
    fun resume() = send(RemoteAction.Resume)
    fun setShuffle(on: Boolean) = send(RemoteAction.SetShuffle(on))

    fun setRepeatMode(mode: Int) = send(RemoteAction.SetRepeat(
        context = mode != Player.REPEAT_MODE_OFF,
        track = mode == Player.REPEAT_MODE_ONE,
    ))

    /**
     * Optimistic: [volumes] shows it right away; PUTs go out one at a time, the latest value wins
     * (volume keys repeat faster than the server answers).
     */
    fun setVolume(deviceId: String, volume: Int) {
        val v = volume.coerceIn(0, 65535)
        held.update { it + (deviceId to Held(v, System.currentTimeMillis())) }
        volumeWake.trySend(Unit)
    }

    /** Sends [held] volumes, then drops each hold [VOLUME_HOLD_MS] after its last change/PUT. */
    private suspend fun sendVolumes() {
        val sent = HashMap<String, Int>()
        while (true) {
            val h = held.value
            val todo = h.entries.firstOrNull { sent[it.key] != it.value.volume }
            if (todo != null) {
                val (device, want) = todo
                runCatching { core().connectCommand(device, RemoteCommand.Volume(want.volume.toUInt())) }
                    .onSuccess { if (volumeError != null) { volumeError = null; render() } }
                    .onFailure { e ->
                        if (e is CancellationException) throw e
                        AppLog.w(TAG, "volume ${want.volume} on $device failed", e)
                        volumeError = "Connect volume: ${e.message}"
                        render()
                    }
                sent[device] = want.volume
                // Hold from when the PUT is done: the cluster echoing it comes after that.
                held.update { m -> m[device]?.takeIf { it.volume == want.volume }?.let { m + (device to it.copy(atMs = System.currentTimeMillis())) } ?: m }
                continue
            }
            if (h.isEmpty()) {
                sent.clear()
                volumeWake.receive()
                continue
            }
            val now = System.currentTimeMillis()
            val expired = h.filterValues { now - it.atMs >= VOLUME_HOLD_MS }
            if (expired.isNotEmpty()) {
                // Only if unchanged meanwhile (a key press between the read and now).
                held.update { m -> m.filter { (id, v) -> expired[id] != v } }
                expired.keys.forEach(sent::remove)
                continue
            }
            withTimeoutOrNull(h.values.minOf { VOLUME_HOLD_MS - (now - it.atMs) }) { volumeWake.receive() }
        }
    }

    /**
     * Device picked: move playback (queue, position, play/pause) to [to], null = this phone. From
     * the device the UI shows, else the phone when it has something loaded, else the active device.
     * Nothing plays anywhere: only controls it. The receiving phone loads it in [ConnectTarget].
     */
    fun transfer(to: String?) {
        setLocal()
        control.transfer(to)
        // Right away: the UI shows the switch before the (slow) POST and cluster update.
        _switching.value = control.view().switching
        update()
    }

    /**
     * A switch that can't start a transfer yet (Chromecast still launching Spotify): shows it to
     * [name] under the placeholder [key] until [transfer] replaces it or [endPendingSwitch].
     */
    fun beginPendingSwitch(key: String, name: String) {
        control.beginPending(key, name)
        _switching.value = RemoteSwitch(key, name)
    }

    /** Ends the pending switch [key], unless something else replaced it already. */
    fun endPendingSwitch(key: String) {
        control.endPending(key)
        update()
    }

    companion object {
        private const val TAG = "Connect"
        private const val HYDRATE_AHEAD = 50
        private const val HYDRATE_BEHIND = 10
        private const val RETRY_MS = 5_000L
        /** Cluster volumes are ignored this long after a local change (stale ones lag behind). */
        private const val VOLUME_HOLD_MS = 2_000L
    }
}

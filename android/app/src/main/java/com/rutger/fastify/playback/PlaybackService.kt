package com.rutger.fastify.playback

import androidx.media3.exoplayer.source.ShuffleOrder
import com.rutger.fastify.core.ErrorAction
import com.rutger.fastify.core.ErrorSkip
import com.rutger.fastify.core.LiveTrimAction
import com.rutger.fastify.core.Origin
import com.rutger.fastify.core.PlaybackErrorKind
import com.rutger.fastify.core.Repeat
import com.rutger.fastify.core.autoplayDue
import com.rutger.fastify.core.autoplayRequest
import com.rutger.fastify.core.errorSkip
import com.rutger.fastify.core.historyOverflow
import com.rutger.fastify.core.liveTrimAction
import com.rutger.fastify.core.movedOrigin
import com.rutger.fastify.core.playbackError
import com.rutger.fastify.core.repeatRoundOrder
import com.rutger.fastify.core.shuffledOrder
import kotlin.random.Random
import android.app.PendingIntent
import android.content.Intent
import android.os.Bundle
import androidx.media3.common.AudioAttributes
import androidx.media3.common.C
import androidx.media3.common.MediaItem
import androidx.media3.common.Player
import androidx.media3.common.util.UnstableApi
import androidx.media3.exoplayer.DefaultLoadControl
import androidx.media3.exoplayer.ExoPlayer
import androidx.media3.exoplayer.source.DefaultMediaSourceFactory
import androidx.media3.session.MediaSession
import androidx.media3.session.MediaSessionService
import androidx.media3.session.SessionCommand
import androidx.media3.session.SessionResult
import com.google.common.util.concurrent.Futures
import com.google.common.util.concurrent.ListenableFuture
import com.rutger.fastify.container
import com.rutger.fastify.data.Unplayable
import com.rutger.fastify.data.toTrack
import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.ui.MainActivity
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** Controller -> service: the queue being set was started from this context ([ARG_CONTEXT_URI], may be absent). */
const val CMD_SET_CONTEXT = "fastify.setContext"
const val ARG_CONTEXT_URI = "uri"

/** Controller -> service: move upcoming item [ARG_UID] to the place of [ARG_TARGET_UID], into section [ARG_SECTION] ([Origin] name). */
const val CMD_MOVE_UPCOMING = "fastify.moveUpcoming"
const val ARG_UID = "uid"
const val ARG_TARGET_UID = "targetUid"
const val ARG_SECTION = "section"

@UnstableApi
class PlaybackService : MediaSessionService() {
    private var session: MediaSession? = null
    private lateinit var player: ExoPlayer
    private var skippingUnplayable = false
    /** The current track was reached with previous: if it fails, the skip goes backwards ([errorSkip]). */
    private var reachedByPrevious = false
    /** The transition under way is a backwards skip from [onError], so it counts as reached by previous too. */
    private var skippingBack = false
    /** Transient playback errors in a row, for [playbackError]; 0 once a track plays. */
    private var transientErrors = 0u
    /** Unavailable tracks skipped in a row: stops once every track in the queue failed (endless repeat rounds otherwise). */
    private var unavailableRun = 0

    /** The context's tracks as started: the next repeat-context round (the history cap drops the timeline's). */
    private var contextItems: List<MediaItem> = emptyList()
    /** Uid of the current item at the last queue change: gone from the timeline = a new queue. */
    private var currentUid: String? = null
    /** New queue still on its start track: turning shuffle on counts nothing as played. */
    private var freshQueue = false
    /** Saved queue on its way into the player (restore, playback resumption). */
    private var pendingRestore: Restore? = null

    private class Restore(val uids: List<String>, val order: List<Int>, val context: List<MediaItem>?)

    /** What the current queue was started from (spotify:playlist:..., ...), seeds autoplay; album gain (audio renderer thread). */
    @Volatile private var contextUri: String? = null
    private var autoplayJob: Job? = null
    /** Seed + queue size of the last autoplay request that returned nothing: don't repeat it. */
    private var autoplayExhausted: String? = null
    private var connect: ConnectTarget? = null
    private var playbackLog: PlaybackLog? = null
    private var focusGuard: FocusGuard? = null
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main)
    private lateinit var localPlayer: Player
    private var remotePlayer: ConnectRemotePlayer? = null
    /** Holding a [ConnectRemote.start]: the cluster is followed while the session is remote. */
    private var watchingRemote = false
    /** [applyTrimsLive] is swapping items for their re-clipped copies: the queue itself doesn't change. */
    private var replacingTrimmed = false
    /** [arrangeUpcoming] is halfway: the queue is only looked at once it's done. */
    private var arranging = false

    override fun onCreate() {
        super.onCreate()
        val c = container
        // Volume normalisation lives in the audio renderer + sink (gain per media item).
        player = ExoPlayer.Builder(this, NormalisingRenderersFactory(this, c.normalisation) { contextUri })
            // Every local item gets its track trim here (Trim.kt).
            .setMediaSourceFactory(TrimmingMediaSourceFactory(DefaultMediaSourceFactory(SpotifyDataSource.Factory(c.streams)), c.trims))
            .setAudioAttributes(
                AudioAttributes.Builder()
                    .setUsage(C.USAGE_MEDIA)
                    .setContentType(C.AUDIO_CONTENT_TYPE_MUSIC)
                    .build(),
                /* handleAudioFocus = */ true,
            )
            .setHandleAudioBecomingNoisy(true)
            .setWakeMode(C.WAKE_MODE_NETWORK)
            // Start as soon as 250 ms is buffered; keep a minute ahead once playing.
            .setLoadControl(
                DefaultLoadControl.Builder()
                    .setBufferDurationsMs(15_000, 60_000, 250, 1_000)
                    .build(),
            )
            .build()
        player.setShuffleOrder(AppendingShuffleOrder(0))
        player.addListener(PlayerEvents())
        playbackLog = PlaybackLog(this, player).also { it.start() }
        focusGuard = FocusGuard(this, player) { c.core }.also { it.start() }

        localPlayer = JamAwarePlayer(player, c.jam, ::caller)
        session = MediaSession.Builder(this, localPlayer)
            .setCallback(SessionCallback())
            .setSessionActivity(
                PendingIntent.getActivity(
                    this, 0, Intent(this, MainActivity::class.java),
                    PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
                ),
            )
            .build()

        restoreQueue()
        watchTrims()
        c.jam.startWatching()
        connect = ConnectTarget(this, player, { c.core }, ::playOrder, { contextUri }, ::setContext, ::arrangeUpcoming)
            .also { it.start() }
        remotePlayer = ConnectRemotePlayer(c.remote, ::caller)
        scope.launch { c.remote.target.collect(::route) }
    }

    /**
     * Controlling a Connect device: the session exposes it ([ConnectRemotePlayer]), so volume
     * keys, notification, lock screen and Bluetooth control that device, like Spotify. The app's
     * own controller sees it as remote and keeps its last local state ([PlayerConnection]).
     */
    private fun route(target: String?) {
        val s = session ?: return
        val remote = container.remote
        if (target != null && !watchingRemote) remote.start()
        if (target == null && watchingRemote) remote.stop()
        watchingRemote = target != null
        val want = if (target != null) remotePlayer ?: return else localPlayer
        if (s.player === want) return
        val name = target?.let { id -> remote.state.value?.devices?.find { it.id == id }?.name ?: id }
        AppLog.i("Session", "controls ${name ?: "this phone"}")
        s.player = want
    }

    override fun onGetSession(controllerInfo: MediaSession.ControllerInfo): MediaSession? = session

    /** Controller of the session call running now: app UI, notification, Bluetooth, Assistant, ... */
    private fun caller(): String {
        val s = session ?: return "?"
        val c = s.controllerForCurrentRequest ?: return "app (no controller)"
        return when {
            s.isMediaNotificationController(c) -> "notification"
            c.packageName == packageName -> "app UI"
            else -> c.packageName
        }
    }

    override fun onTaskRemoved(rootIntent: Intent?) {
        AppLog.i("Playback", "task removed (swiped away), playWhenReady ${player.playWhenReady}")
        // Controlling a playing Connect device: keep its notification and volume keys, like Spotify.
        val remotePlaying = session?.player === remotePlayer && remotePlayer?.playWhenReady == true
        if (!remotePlaying && (!player.playWhenReady || player.mediaItemCount == 0)) {
            saveQueue()
            stopSelf()
        }
    }

    override fun onDestroy() {
        playbackLog?.stop()
        playbackLog = null
        focusGuard?.stop()
        focusGuard = null
        connect?.stop()
        connect = null
        scope.cancel()
        if (watchingRemote) container.remote.stop()
        watchingRemote = false
        autoplayJob?.cancel()
        saveQueue()
        session?.release()
        session = null
        remotePlayer?.release()
        remotePlayer = null
        player.release()
        super.onDestroy()
    }

    /** Last queue comes back paused and prepared: cached tracks are ready before you tap play. */
    private fun restoreQueue() {
        val saved = container.queueStore.load() ?: return
        val resume = applySavedQueue(saved)
        player.setMediaItems(resume.mediaItems, resume.startIndex, resume.startPositionMs)
        player.prepare()
        AppLog.i("Playback", "restored queue: ${resume.mediaItems.size} tracks @ ${resume.startIndex}")
    }

    /**
     * Sets context/shuffle/repeat from [saved] and returns its items + start, shared by restore and
     * resumption. Play order, uids and repeat context come back once the items are in ([onQueueChanged]).
     */
    private fun applySavedQueue(saved: SavedQueue): MediaSession.MediaItemsWithStartPosition {
        setContext(saved.contextUri)
        val autoplay = saved.autoplay.toSet()
        val queued = saved.queued.toSet()
        val index = saved.index.coerceIn(0, saved.tracks.lastIndex)
        player.shuffleModeEnabled = saved.shuffle
        player.repeatMode = saved.repeatMode
        val items = saved.tracks.mapIndexed { i, t ->
            t.toMediaItem(
                autoplay = i in autoplay, queued = i in queued,
                uid = saved.uids.getOrNull(i) ?: newUid(), round = saved.rounds.getOrNull(i) ?: 0,
            )
        }
        pendingRestore = Restore(items.map { it.uid }, saved.order, saved.context?.map { it.toMediaItem() })
        return MediaSession.MediaItemsWithStartPosition(
            items,
            index,
            // Saved as a track position: the trim may have changed since.
            container.trims.toClipPositionMs(saved.tracks[index].id, saved.positionMs),
        )
    }

    private fun saveQueue() {
        if (player.mediaItemCount == 0) return
        val items = (0 until player.mediaItemCount).map { player.getMediaItemAt(it) }
        val queue = SavedQueue(
            tracks = items.map { it.toTrack() },
            index = player.currentMediaItemIndex,
            positionMs = player.currentMediaItem?.toTrackPositionMs(player.currentPosition) ?: player.currentPosition,
            shuffle = player.shuffleModeEnabled,
            repeatMode = player.repeatMode,
            contextUri = contextUri,
            autoplay = items.indices.filter { items[it].isAutoplay },
            queued = items.indices.filter { items[it].isQueued },
            uids = items.map { it.uid },
            order = if (player.shuffleModeEnabled) playOrder() else emptyList(),
            rounds = items.map { it.round }.takeIf { r -> r.any { it > 0 } }.orEmpty(),
            context = contextItems.takeIf { ctx -> ctx.map { it.mediaId } != startedContext(items).map { it.mediaId } }
                ?.map { it.toTrack() },
        )
        container.scope.launch(Dispatchers.IO) { container.queueStore.save(queue) }
    }

    private fun prefetchUpcoming() {
        val timeline = player.currentTimeline
        if (timeline.isEmpty) return
        val ids = mutableListOf<String>()
        var index = player.currentMediaItemIndex
        if (index !in 0 until timeline.windowCount) return
        for (i in 0 until PREFETCH_AHEAD) {
            index = timeline.getNextWindowIndex(index, player.repeatMode, player.shuffleModeEnabled)
            // End of the queue: stop (passing INDEX_UNSET back in crashes the timeline).
            if (index == C.INDEX_UNSET) break
            ids += player.getMediaItemAt(index).mediaId
        }
        container.prefetcher.prefetch(ids)
    }

    private fun watchTrims() {
        var last = container.trims.effective.value
        scope.launch {
            container.trims.effective.collect { now ->
                val changed = (last.keys + now.keys).filterTo(HashSet()) { last[it] != now[it] }
                last = now
                if (changed.isNotEmpty()) applyTrimsLive(changed)
            }
        }
    }

    /**
     * A trim changed (saved or previewed in the editor): items of those tracks already in the player
     * get the new clip right away. The current one keeps its absolute position in the track
     * ([liveTrimAction]). Same item (uid, index, play order), so history, Connect and the queue see
     * no track change; Connect just gets the new position.
     */
    private fun applyTrimsLive(trackIds: Set<String>) {
        val updates = (0 until player.mediaItemCount).mapNotNull { i ->
            val old = player.getMediaItemAt(i)
            if (old.mediaId !in trackIds) return@mapNotNull null
            val new = old.withTrim(container.trims)
            if (new.clippingConfiguration == old.clippingConfiguration) null else Triple(i, old, new)
        }
        if (updates.isEmpty()) {
            AppLog.d("Trim", "trim changed for ${trackIds.joinToString()}: not in the player")
            return
        }
        val cur = player.currentMediaItemIndex
        val current = updates.find { it.first == cur }
        val action = current?.let { (_, old, new) ->
            liveTrimAction(old.toTrackPositionMs(player.currentPosition).toULong(), new.trimStartMs.toULong(), new.trimEndMs?.toULong())
        }
        // Replacing a clipped item re-adds it (ClippingMediaSource can't change its clip in place), which reshuffles it.
        val order = player.shuffleOrder
        replacingTrimmed = true
        try {
            for ((i, _, new) in updates) player.replaceMediaItem(i, new)
            player.setShuffleOrder(order)
        } finally {
            replacingTrimmed = false
        }
        for ((i, old, new) in updates) {
            val what = if (i == cur) "playing, ${actionLabel(action)}" else "queued at $i"
            AppLog.i("Trim", "trim applied live track=${new.mediaId} (${old.trimLabel} -> ${new.trimLabel}), $what")
        }
        if (current != null && action != null) {
            val new = current.third
            PlaySource.with("trim") {
                when (action) {
                    is LiveTrimAction.Seek -> player.seekTo(cur, action.clipPositionMs.toLong())
                    is LiveTrimAction.JumpToStart -> player.seekTo(cur, 0)
                    is LiveTrimAction.SkipNext ->
                        if (player.hasNextMediaItem()) player.seekToNextMediaItem()
                        else player.seekTo(cur, new.clipDurationMs() ?: C.TIME_UNSET)
                }
            }
        }
        saveQueue()
    }

    private fun actionLabel(action: LiveTrimAction?) = when (action) {
        is LiveTrimAction.Seek -> "continues at ${action.clipPositionMs}ms in the clip"
        is LiveTrimAction.JumpToStart -> "was before the new start: jump to it"
        is LiveTrimAction.SkipNext -> "was past the new end: next track"
        null -> "-"
    }

    /** Queue indices in play order (shuffle order when shuffling). */
    private fun playOrder(): List<Int> {
        val timeline = player.currentTimeline
        if (timeline.isEmpty) return emptyList()
        val order = ArrayList<Int>(timeline.windowCount)
        var i = timeline.getFirstWindowIndex(player.shuffleModeEnabled)
        while (i != C.INDEX_UNSET) {
            order += i
            i = timeline.getNextWindowIndex(i, Player.REPEAT_MODE_OFF, player.shuffleModeEnabled)
        }
        return order
    }

    private fun setPlayOrder(order: List<Int>) =
        player.setShuffleOrder(AppendingShuffleOrder(ShuffleOrder.DefaultShuffleOrder(order.toIntArray(), Random.nextLong())))

    /**
     * Two queues, like Spotify: hand-queued tracks play right after the current one in the order
     * they were added, then the playlist (shuffled when shuffle is on), then recommendations.
     * [reshuffle]: new random order for everything after the current track (shuffle turned on).
     */
    private fun arrangeShuffle(reshuffle: Boolean) {
        val n = player.mediaItemCount
        if (!player.shuffleModeEnabled || n < 2) return
        val cur = player.currentMediaItemIndex.coerceIn(0, n - 1)
        val origins = (0 until n).map { player.getMediaItemAt(it).origin }
        // Turning shuffle on: ExoPlayer's fresh random order isn't what played, the item order is.
        val before = when {
            !reshuffle -> playOrder()
            freshQueue -> emptyList()
            else -> (0 until n).toList()
        }
        // None = `before` is right, but after turning shuffle on ExoPlayer plays its own random order.
        val wanted = shuffledOrder(origins, before.map { it.toUInt() }, cur.toUInt(), reshuffle)?.map { it.toInt() }
            ?: before.takeIf { reshuffle } ?: return
        if (wanted != playOrder()) setPlayOrder(wanted)
    }

    /** Round-0 context items: the context as it was started. */
    private fun startedContext(items: List<MediaItem>) = items.filter { it.origin == Origin.CONTEXT && it.round == 0 }

    private fun items() = (0 until player.mediaItemCount).map { player.getMediaItemAt(it) }

    /** Indexes before the current item in play order, nearest first; history doesn't wrap (repeat rounds are appended). */
    private fun earlierIndexes(): List<Int> {
        val timeline = player.currentTimeline
        if (timeline.isEmpty) return emptyList()
        return generateSequence(player.currentMediaItemIndex) { timeline.getPreviousWindowIndex(it, Player.REPEAT_MODE_OFF, player.shuffleModeEnabled) }
            .drop(1).takeWhile { it != C.INDEX_UNSET }.toList()
    }

    private fun uidAfterCurrent(): String? {
        val timeline = player.currentTimeline
        if (timeline.isEmpty) return null
        val next = timeline.getNextWindowIndex(player.currentMediaItemIndex, Player.REPEAT_MODE_OFF, player.shuffleModeEnabled)
        return if (next == C.INDEX_UNSET) null else player.getMediaItemAt(next).uid
    }

    /**
     * After every playlist change: a new queue (the current item's uid is gone) starts a fresh
     * history and remembers its context; a saved queue gets its play order back.
     */
    private fun onQueueChanged() {
        val items = items()
        val uid = player.currentMediaItem?.uid
        val restore = pendingRestore
        if (restore != null && items.map { it.uid } == restore.uids) {
            pendingRestore = null
            contextItems = restore.context ?: startedContext(items)
            freshQueue = false
            val order = restore.order.takeIf { player.shuffleModeEnabled && it.sorted() == items.indices.toList() }
            // Older files have no play order: what's before the current item counts as played.
            if (order != null) setPlayOrder(order) else arrangeShuffle(reshuffle = true)
            AppLog.d("Queue", "restored: ${contextItems.size} context tracks, play order ${if (order != null) "saved" else "from the item order"}")
        } else if (uid != null && items.none { it.uid == currentUid }) {
            contextItems = startedContext(items)
            freshQueue = true
            AppLog.d("Queue", "new queue: ${items.size} items, ${contextItems.size} context tracks, history starts fresh")
        }
        currentUid = uid
        arrangeShuffle(reshuffle = false)
        ensureNextRound()
    }

    /** Removes [indices] in contiguous runs from the back, one timeline change per run. */
    private fun removeItems(indices: Collection<Int>) {
        val sorted = indices.sortedDescending()
        var i = 0
        while (i < sorted.size) {
            var j = i
            while (j + 1 < sorted.size && sorted[j + 1] == sorted[j] - 1) j++
            player.removeMediaItems(sorted[j], sorted[i] + 1)
            i = j + 1
        }
    }

    private fun upcoming(): List<Int> = playOrder().let { order ->
        val pos = order.indexOf(player.currentMediaItemIndex)
        if (pos < 0) emptyList() else order.drop(pos + 1)
    }

    /** Queue row dragged to another place. By uid: the queue may have moved on since the drag started. */
    private fun moveUpcoming(uid: String?, targetUid: String?, wanted: Origin) {
        val upcoming = upcoming().map(player::getMediaItemAt)
        val from = upcoming.indexOfFirst { it.uid == uid }
        val to = upcoming.indexOfFirst { it.uid == targetUid }
        val section = if (from < 0 || to < 0) null else movedOrigin(upcoming.map { it.origin }, from.toUInt(), to.toUInt(), wanted)
        if (section == null) {
            AppLog.i("Queue", "move of $uid to the place of $targetUid ignored: not upcoming anymore")
            return
        }
        val item = upcoming[from]
        val order = upcoming.map { it.uid }.toMutableList().apply { add(to, removeAt(from)) }
        val sections = mapOf(item.uid to section)
        // Jam guest listening here: the Jam's queue changes and comes back as a Connect command.
        val toJam = container.jam.guestSessionId != null && connect?.let {
            container.jam.redirect(it.setQueueCommand(order, sections, container.remote.state.value?.queueRevision.orEmpty()))
        } == true
        AppLog.i("Queue", "moved ${item.mediaId} from upcoming $from to $to (${item.origin} -> $section)" + if (toJam) " (sent to the Jam)" else "")
        if (!toJam) arrangeUpcoming(order, sections)
    }

    /**
     * Upcoming items in this [order] (uids) and in these [sections]; ones not in [order] stay
     * behind them. Not shuffling, the item order is the play order. Shuffling, the item order is
     * what plays once shuffle goes off, so the context keeps its own there: only hand-queued items
     * move, to right after the current one ([shuffledOrder] goes by it), and items that went to or
     * came from the recommendations, which are last.
     */
    private fun arrangeUpcoming(order: List<String>, sections: Map<String, Origin>) {
        val all = items().map { it.uid }
        if (all.isEmpty()) return
        if (all.toSet().size != all.size) {
            AppLog.w("Queue", "upcoming tracks not rearranged: uids repeat")
            return
        }
        val upcoming = upcoming().map { all[it] }
        val known = upcoming.toSet()
        val played = playOrder().map { all[it] }.dropLast(upcoming.size)
        val listed = order.filter { it in known }.distinct()
        val wanted = listed + (upcoming - listed.toSet())
        arranging = true
        try {
            val recommended = ArrayList<String>()
            val adopted = ArrayList<String>()
            for ((i, uid) in all.withIndex()) {
                val section = sections[uid]?.takeIf { uid in known } ?: continue
                val item = player.getMediaItemAt(i)
                if (item.origin == section) continue
                player.replaceMediaItem(i, item.withOrigin(section))
                if (section == Origin.AUTOPLAY) recommended += uid
                else if (section == Origin.CONTEXT && item.isAutoplay) adopted += uid
            }
            if (player.shuffleModeEnabled) {
                val (queued, rest) = wanted.partition { uid -> player.getMediaItemAt(all.indexOf(uid)).isQueued }
                val now = all.toMutableList()
                fun move(from: Int, to: Int) {
                    if (from == to) return
                    player.moveMediaItem(from, to)
                    now.add(to, now.removeAt(from))
                }
                var last = player.currentMediaItemIndex
                for (uid in queued) {
                    val from = now.indexOf(uid)
                    // Coming from before `last`, taking it out shifts `last` down one.
                    val to = if (from < last) last else last + 1
                    move(from, to)
                    last = to
                }
                for (uid in recommended) move(now.indexOf(uid), now.lastIndex)
                for (uid in adopted) {
                    val from = now.indexOf(uid)
                    val first = (last + 1 until from).firstOrNull { player.getMediaItemAt(it).isAutoplay } ?: continue
                    move(from, first)
                }
                val index = now.withIndex().associate { (i, uid) -> uid to i }
                setPlayOrder((played + queued + rest).map(index::getValue))
            } else {
                val now = upcoming.toMutableList()
                val first = player.currentMediaItemIndex + 1
                for (i in wanted.indices) {
                    if (now[i] == wanted[i]) continue
                    // One track dragged down is one move, not one for every track it passed.
                    val down = now[i + 1] == wanted[i]
                    val from = if (down) i else now.indexOf(wanted[i])
                    val to = if (down) wanted.indexOf(now[i]) else i
                    player.moveMediaItem(first + from, first + to)
                    now.add(to, now.removeAt(from))
                }
            }
        } finally {
            arranging = false
        }
        onQueueChanged()
        maybeAutoplay()
        prefetchUpcoming()
        saveQueue()
    }

    /** At most 100 played items stay ([historyOverflow]); older ones leave the timeline. */
    private fun capHistory() {
        val order = playOrder()
        val pos = order.indexOf(player.currentMediaItemIndex)
        if (pos <= 0) return
        val drop = historyOverflow(pos.toUInt()).toInt()
        if (drop == 0) return
        removeItems(order.take(drop))
        AppLog.d("Queue", "history cap: dropped the $drop oldest played tracks")
    }

    /**
     * Repeat context without ExoPlayer wrapping around (that would replay hand-queued tracks in the
     * same order): when the last item in play order is current, the next round (context tracks
     * only, [repeatRoundOrder]) is appended, so it preloads gaplessly and history runs on across it.
     * ExoPlayer stays in REPEAT_MODE_ALL, so session, UI and Connect report repeat context as-is.
     */
    private fun ensureNextRound() {
        val n = player.mediaItemCount
        if (player.repeat != Repeat.CONTEXT || contextItems.isEmpty() || n == 0) return
        val cur = player.currentMediaItemIndex
        if (player.currentTimeline.getNextWindowIndex(cur, Player.REPEAT_MODE_OFF, player.shuffleModeEnabled) != C.INDEX_UNSET) return
        val items = items()
        val round = items.maxOf { it.round } + 1
        // A Connect load's stubs get their metadata later: take the filled-in item when there is one.
        val filled = items.filter { !it.mediaMetadata.title.isNullOrEmpty() }.associateBy { it.mediaId }
        val shuffle = player.shuffleModeEnabled
        val order = repeatRoundOrder(contextItems.size.toUInt(), shuffle).map { n + it.toInt() }
        val before = playOrder()
        // Item order = context order (shuffle off later continues in context order); play order = the round's.
        player.addMediaItems(contextItems.map { (filled[it.mediaId] ?: it).toTrack().toMediaItem(round = round) })
        if (shuffle) setPlayOrder(before + order)
        AppLog.i("Queue", "repeat context: round $round appended after ${player.getMediaItemAt(cur).mediaId}, ${order.size} tracks" +
            if (shuffle) " (reshuffled)" else "")
    }

    /** Repeat context turned off (or to track): the next round, not started yet, goes again. */
    private fun dropRoundsAhead() {
        val cur = player.currentMediaItem ?: return
        val ahead = upcoming().filter { player.getMediaItemAt(it).round > cur.round }
        if (ahead.isEmpty()) return
        removeItems(ahead)
        AppLog.i("Queue", "repeat ${player.repeat}: dropped the next round (${ahead.size} tracks)")
    }

    /** Repeat context turned on: rounds hold no recommendations, also not the ones already appended. */
    private fun dropAutoplayAhead() {
        val ahead = upcoming().filter { player.getMediaItemAt(it).isAutoplay }
        if (ahead.isEmpty()) return
        removeItems(ahead)
        AppLog.i("Queue", "repeat context: dropped ${ahead.size} upcoming recommendations")
    }

    /**
     * Spotify-style autoplay: when the queue is about to run out ([autoplayDue]), append
     * recommendations for the queue's context, so playback just continues when the playlist/album ends. Without a context (search, recently played) the last track seeds it.
     */
    private fun maybeAutoplay() {
        if (player.mediaItemCount == 0 || autoplayJob?.isActive == true) return
        val indices = playOrder()
        val pos = indices.indexOf(player.currentMediaItemIndex).takeIf { it >= 0 } ?: return
        if (!autoplayDue(player.repeat, indices.size.toUInt(), pos.toUInt())) return
        val request = autoplayRequest(
            contextUri, player.repeat, indices.map { player.getMediaItemAt(it).mediaId }, pos.toUInt(), autoplayExhausted,
        ) ?: return
        val seed = request.seed
        val count = player.mediaItemCount
        val context = contextUri
        autoplayJob = container.scope.launch(Dispatchers.Main) {
            try {
                val tracks = withContext(Dispatchers.IO) {
                    container.core.autoplay(seed, request.recentTrackIds).map { it.toTrack() }
                }
                // The queue changed meanwhile (other playlist started, track removed): drop it.
                if (player.mediaItemCount != count || contextUri != context) return@launch
                AppLog.i("Autoplay", "$seed: +${tracks.size} tracks")
                if (tracks.isEmpty()) {
                    autoplayExhausted = request.key
                    return@launch
                }
                val ended = player.playbackState == Player.STATE_ENDED
                player.addMediaItems(tracks.map { it.toMediaItem(autoplay = true) })
                if (ended) {
                    player.seekTo(count, 0)
                    PlaySource.with("autoplay") { player.play() }
                }
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                AppLog.w("Autoplay", "$seed failed", e)
            }
        }
    }

    private fun setContext(uri: String?) {
        contextUri = uri
        autoplayJob?.cancel()
        autoplayExhausted = null
        // Controllers read it from here, e.g. to show a playlist's shuffle state.
        session?.sessionExtras = Bundle().apply { uri?.let { putString(ARG_CONTEXT_URI, it) } }
    }

    /** Unavailable tracks are skipped, transient errors too until [playbackError] says stop. */
    private fun onError(error: androidx.media3.common.PlaybackException) {
        val item = player.currentMediaItem
        if (item == null) {
            AppLog.e("Player", "playback error ${error.errorCodeName} without a current item", error)
            return
        }
        val id = item.mediaId
        val unplayable = Unplayable.cause(error)
        val reason = unplayable?.message ?: (error.errorCodeName + (error.cause?.message?.let { ": $it" } ?: ""))
        if (unplayable != null) {
            container.unplayable.mark(id, unplayable.message)
            unavailableRun++
        } else {
            AppLog.e("Player", "playback error ${error.errorCodeName} on $id", error)
        }
        val decision = playbackError(if (unplayable != null) PlaybackErrorKind.UNAVAILABLE else PlaybackErrorKind.TRANSIENT, transientErrors)
        transientErrors = decision.transientInRow
        val kind = if (unplayable != null) "unplayable" else "error ${decision.transientInRow} in a row"
        val earlier = if (reachedByPrevious) earlierIndexes() else emptyList()
        val skip = errorSkip(reachedByPrevious, earlier.map { player.getMediaItemAt(it).mediaId in container.unplayable })
        val stop = when {
            decision.action == ErrorAction.STOP -> "too many errors in a row"
            skip !is ErrorSkip.Back && !player.hasNextMediaItem() -> "nothing after it"
            unavailableRun >= items().map { it.mediaId }.toSet().size -> "every track in the queue is unplayable"
            else -> null
        }
        if (stop != null) {
            AppLog.i("Player", "stop at $id ($kind, $reason): $stop")
            return
        }
        val title = item.mediaMetadata.title ?: id
        container.unplayable.reportSkip("Skipped $title: $reason")
        skippingUnplayable = true
        if (skip is ErrorSkip.Back) {
            val target = earlier[skip.steps.toInt() - 1]
            AppLog.i("Player", "skip $id back ${skip.steps} to ${player.getMediaItemAt(target).mediaId} (source: $kind after previous, $reason)")
            skippingBack = true
            player.seekTo(target, 0)
        } else {
            val why = if (reachedByPrevious) "after previous, nothing playable before it" else "forward"
            AppLog.i("Player", "skip $id to next (source: $kind, $why, $reason)")
            player.seekToNextMediaItem()
        }
        player.prepare()
    }

    private inner class PlayerEvents : Player.Listener {
        override fun onPlayerError(error: androidx.media3.common.PlaybackException) = onError(error)

        override fun onMediaItemTransition(mediaItem: MediaItem?, reason: Int) {
            if (replacingTrimmed && mediaItem?.uid == currentUid) {
                AppLog.d("Trim", "current item re-clipped (${mediaItem?.mediaId}): not a track change")
                return
            }
            if (reason != Player.MEDIA_ITEM_TRANSITION_REASON_PLAYLIST_CHANGED) freshQueue = false
            reachedByPrevious = skippingBack || (reason == Player.MEDIA_ITEM_TRANSITION_REASON_SEEK && currentUid != null && uidAfterCurrent() == currentUid)
            skippingBack = false
            if (reachedByPrevious) AppLog.d("Player", "${mediaItem?.mediaId} reached by previous: a failure skips backwards")
            currentUid = mediaItem?.uid
            // The skip notice stays for the track we skipped to, until the next change.
            if (skippingUnplayable) skippingUnplayable = false else container.unplayable.reportSkip(null)
            mediaItem?.let { item ->
                if (item.isTrimmed) AppLog.i("Trim", "trim applied track=${item.mediaId} ${item.trimLabel}")
                container.scope.launch(Dispatchers.IO) { container.history.record(item.toTrack()) }
            }
            capHistory()
            ensureNextRound()
            saveQueue()
            prefetchUpcoming()
            maybeAutoplay()
        }

        override fun onTimelineChanged(timeline: androidx.media3.common.Timeline, reason: Int) {
            if (reason == Player.TIMELINE_CHANGE_REASON_PLAYLIST_CHANGED && !replacingTrimmed && !arranging) {
                onQueueChanged()
                maybeAutoplay()
            }
        }

        override fun onPlaybackStateChanged(playbackState: Int) {
            if (playbackState == Player.STATE_ENDED) maybeAutoplay()
        }

        override fun onIsPlayingChanged(isPlaying: Boolean) {
            if (isPlaying) {
                unavailableRun = 0
                transientErrors = 0u
            }
            // Playing here (transfer, Connect command) ends remote control, also with the app closed.
            if (isPlaying && container.remote.target.value != null) {
                AppLog.i("Session", "phone plays: stop controlling the Connect device")
                container.remote.playingHere()
            }
            if (!isPlaying) saveQueue() else prefetchUpcoming()
        }

        override fun onShuffleModeEnabledChanged(shuffleModeEnabled: Boolean) {
            // Every press reshuffles what's left; current track stays put.
            if (shuffleModeEnabled) arrangeShuffle(reshuffle = true)
            ensureNextRound()
            // Shuffle is per context: remembered for the next time it's played.
            contextUri?.let { container.shuffle.set(it, shuffleModeEnabled) }
            saveQueue()
            maybeAutoplay()
        }

        override fun onRepeatModeChanged(repeatMode: Int) {
            if (player.repeat == Repeat.CONTEXT) {
                dropAutoplayAhead()
                ensureNextRound()
            } else {
                dropRoundsAhead()
            }
            saveQueue()
            maybeAutoplay()
        }
    }

    private inner class SessionCallback : MediaSession.Callback {
        override fun onConnect(
            session: MediaSession,
            controller: MediaSession.ControllerInfo,
        ): MediaSession.ConnectionResult =
            MediaSession.ConnectionResult.AcceptedResultBuilder(session)
                .setAvailableSessionCommands(
                    MediaSession.ConnectionResult.DEFAULT_SESSION_COMMANDS.buildUpon()
                        .add(SessionCommand(CMD_SET_CONTEXT, Bundle.EMPTY))
                        .add(SessionCommand(CMD_MOVE_UPCOMING, Bundle.EMPTY))
                        .build(),
                )
                .build()

        override fun onCustomCommand(
            session: MediaSession,
            controller: MediaSession.ControllerInfo,
            customCommand: SessionCommand,
            args: Bundle,
        ): ListenableFuture<SessionResult> {
            if (customCommand.customAction == CMD_SET_CONTEXT) {
                setContext(args.getString(ARG_CONTEXT_URI))
                return Futures.immediateFuture(SessionResult(SessionResult.RESULT_SUCCESS))
            }
            if (customCommand.customAction == CMD_MOVE_UPCOMING) {
                moveUpcoming(args.getString(ARG_UID), args.getString(ARG_TARGET_UID), Origin.valueOf(args.getString(ARG_SECTION) ?: Origin.CONTEXT.name))
                return Futures.immediateFuture(SessionResult(SessionResult.RESULT_SUCCESS))
            }
            return super.onCustomCommand(session, controller, customCommand, args)
        }

        override fun onMediaButtonEvent(
            session: MediaSession,
            controllerInfo: MediaSession.ControllerInfo,
            intent: Intent,
        ): Boolean {
            val key = intent.getParcelableExtra(Intent.EXTRA_KEY_EVENT, android.view.KeyEvent::class.java)
            if (key?.action == android.view.KeyEvent.ACTION_DOWN) {
                AppLog.i("Playback", "media button ${android.view.KeyEvent.keyCodeToString(key.keyCode)} from ${controllerInfo.packageName}")
            }
            return super.onMediaButtonEvent(session, controllerInfo, intent)
        }

        override fun onAddMediaItems(
            mediaSession: MediaSession,
            controller: MediaSession.ControllerInfo,
            mediaItems: MutableList<MediaItem>,
        ): ListenableFuture<MutableList<MediaItem>> =
            Futures.immediateFuture(mediaItems.map { it.withPlayableUri() }.toMutableList())

        // Bluetooth / lock-screen "play" while the player is empty (process was dead: woken via MediaButtonReceiver).
        override fun onPlaybackResumption(
            mediaSession: MediaSession,
            controller: MediaSession.ControllerInfo,
            isForPlayback: Boolean,
        ): ListenableFuture<MediaSession.MediaItemsWithStartPosition> {
            val saved = container.queueStore.load()
            if (saved == null) {
                AppLog.w("Playback", "playback resumption from ${controller.packageName}: nothing to resume")
                return Futures.immediateFailedFuture(IllegalStateException("nothing to resume"))
            }
            val resume = applySavedQueue(saved)
            AppLog.i(
                "Playback",
                "playback resumption from ${controller.packageName} (play=$isForPlayback): " +
                    "${resume.mediaItems.size} tracks @ ${resume.startIndex}",
            )
            return Futures.immediateFuture(resume)
        }
    }

    private companion object {
        const val PREFETCH_AHEAD = 3
    }
}

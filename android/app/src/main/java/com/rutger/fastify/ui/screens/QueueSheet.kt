package com.rutger.fastify.ui.screens

import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.rutger.fastify.container
import com.rutger.fastify.core.Origin
import com.rutger.fastify.playback.PlayerUiState
import kotlinx.coroutines.delay

private sealed interface QueueRow {
    val key: String

    data class Header(override val key: String, val section: Origin) : QueueRow
    /** [index] in [PlayerUiState.queue]. */
    data class Item(override val key: String, val index: Int) : QueueRow
}

private val Origin.title get() = when (this) {
    Origin.QUEUED -> "Next in queue"
    Origin.CONTEXT -> "Next up"
    Origin.AUTOPLAY -> "Recommended"
}

private fun PlayerUiState.section(index: Int) = when (index) {
    in queued -> Origin.QUEUED
    in autoplay -> Origin.AUTOPLAY
    else -> Origin.CONTEXT
}

/** Upcoming tracks under a header per section. */
private fun upcomingRows(state: PlayerUiState, upcoming: List<Int>): List<QueueRow> = buildList {
    var last: Origin? = null
    for (i in upcoming) {
        val section = state.section(i)
        if (section != last) add(QueueRow.Header("header-$size-$section", section))
        last = section
        add(QueueRow.Item(state.uids[i], i))
    }
}

/** How long a dropped row stays where it was put while the player hasn't confirmed it. */
private const val CONFIRM_MS = 3_000L

/** The queue in play order (shuffled when shuffle is on), like Spotify; upcoming tracks can be dragged. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun QueueSheet(state: PlayerUiState, onMenu: (TrackMenu) -> Unit, onDismiss: () -> Unit) {
    val c = LocalContext.current.container
    val player = c.player
    val jam = c.jam
    val jamState by jam.state.collectAsStateWithLifecycle()
    val adderProfiles by jam.profiles.collectAsStateWithLifecycle()
    FastifySheet(onDismiss = onDismiss) {
        val listState = rememberLazyListState()
        // One snapshot: the item lambdas run later, when the state may already be a shorter queue
        // (swipe-remove crashed with IndexOutOfBounds when they read it directly).
        val queue = state.queue
        val order = state.order.takeIf { it.size == queue.size } ?: queue.indices.toList()
        // Played tracks only on request: the sheet opens at the current track.
        var showHistory by remember { mutableStateOf(false) }
        val played = order.indexOf(state.index).coerceAtLeast(0)
        // Expanding keeps the current track in view with the latest played tracks just above it.
        LaunchedEffect(showHistory) { if (showHistory) listState.scrollToItem((played - 2).coerceAtLeast(0)) }

        val started = (if (showHistory) order.take(played + 1) else order.drop(played).take(1)).map { QueueRow.Item(state.uids[it], it) }
        val upcoming = remember(state.uids, order, played, state.queued, state.autoplay) { upcomingRows(state, order.drop(played + 1)) }
        /** The list as dragged, until the player has it (or changed otherwise). */
        var dragged by remember(upcoming) { mutableStateOf<List<QueueRow>?>(null) }
        var dropped by remember(upcoming) { mutableStateOf(false) }
        if (dropped) LaunchedEffect(upcoming) {
            delay(CONFIRM_MS)
            dragged = null
            dropped = false
        }
        val reorder = rememberDragReorder(
            listState,
            onMove = { key, target ->
                val rows = dragged ?: upcoming
                val from = rows.indexOfFirst { it.key == key }
                val to = rows.indexOfFirst { it.key == target }
                // Not above the first header: nothing goes before the current track.
                (from > 0 && to > 0).also { if (it) dragged = rows.toMutableList().apply { add(to, removeAt(from)) } }
            },
            onDrop = { key ->
                val rows = dragged
                val at = rows?.indexOfFirst { it.key == key } ?: -1
                val item = rows?.getOrNull(at) as? QueueRow.Item
                if (rows != null && item != null) {
                    // The header above it says which section it's in now.
                    val section = rows.take(at).filterIsInstance<QueueRow.Header>().last().section
                    val target = upcoming.filterIsInstance<QueueRow.Item>()[rows.take(at).count { it is QueueRow.Item }]
                    if (target != item || section != state.section(item.index)) {
                        dropped = true
                        player.moveInQueue(item.index, target.index, section)
                    } else {
                        dragged = null
                    }
                }
            },
        )

        SheetTitle("Queue")
        LazyColumn(state = listState, modifier = Modifier.fillMaxWidth().fillMaxHeight(0.85f)) {
            if (played > 0) item(key = "history") {
                TextButton(onClick = { showHistory = !showHistory }, modifier = Modifier.padding(start = 8.dp)) {
                    Text(if (showHistory) "Hide history" else "Show history ($played)")
                }
            }
            items(started + (dragged ?: upcoming), key = { it.key }) { row ->
                when (row) {
                    is QueueRow.Header -> Text(
                        row.section.title,
                        style = MaterialTheme.typography.titleSmall,
                        modifier = reorder.item(this, row.key).padding(start = 16.dp, top = 16.dp, bottom = 4.dp),
                    )
                    is QueueRow.Item -> {
                        val i = row.index
                        val t = queue[i]
                        // Played tracks stay as history: only upcoming ones can be moved or removed.
                        val isUpcoming = started.none { it.index == i }
                        // Jam: who queued it (members from the session, else their public profile).
                        val rawAdder = state.addedBy[i]?.takeIf { i in state.queued }
                        val jamInfo = jamState.jam
                        val adder = if (rawAdder != null && jamInfo != null) jam.adder(rawAdder, jamInfo, adderProfiles) else null
                        if (rawAdder != null && jamInfo != null && adder == null) LaunchedEffect(rawAdder) { jam.lookupProfile(rawAdder) }
                        TrackRow(
                            t, playing = i == state.index, onClick = { player.playQueueIndex(i) },
                            modifier = if (isUpcoming) reorder.item(this, row.key) else Modifier,
                            onMore = { onMenu(TrackMenu(t, queueIndex = i.takeIf { isUpcoming })) }, queued = i in state.queued,
                            addedBy = adder,
                            onSwipeQueue = { player.addToQueue(t) },
                            onSwipeRemove = if (isUpcoming) { { player.removeFromQueue(i) } } else null,
                            openPlayerIfPlaying = false,
                            dragHandle = if (isUpcoming) reorder.handle(row.key) else null,
                        )
                    }
                }
            }
        }
    }
}

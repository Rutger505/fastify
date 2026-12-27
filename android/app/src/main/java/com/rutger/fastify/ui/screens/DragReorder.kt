package com.rutger.fastify.ui.screens

import androidx.compose.animation.core.Animatable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.drag
import androidx.compose.foundation.gestures.scrollBy
import androidx.compose.foundation.lazy.LazyItemScope
import androidx.compose.foundation.lazy.LazyListItemInfo
import androidx.compose.foundation.lazy.LazyListLayoutInfo
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.hapticfeedback.HapticFeedback
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.positionChange
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.unit.dp
import androidx.compose.ui.zIndex
import com.rutger.fastify.ui.fast
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch

/**
 * Dragging rows of a LazyColumn to another place by a handle. [onMove]: row `key` takes the place
 * of row `target` in the list shown (false: it can't); [onDrop]: released.
 */
@Composable
fun rememberDragReorder(list: LazyListState, onMove: (key: Any, target: Any) -> Boolean, onDrop: (key: Any) -> Unit): DragReorder {
    val scope = rememberCoroutineScope()
    val haptics = LocalHapticFeedback.current
    val edge = with(LocalDensity.current) { 72.dp.toPx() }
    val move by rememberUpdatedState(onMove)
    val drop by rememberUpdatedState(onDrop)
    return remember(list) { DragReorder(list, scope, haptics, edge, { k, t -> move(k, t) }, { drop(it) }) }
}

class DragReorder(
    private val list: LazyListState,
    private val scope: CoroutineScope,
    private val haptics: HapticFeedback,
    /** Dragging this close to the top or bottom scrolls the list. */
    private val edge: Float,
    private val onMove: (Any, Any) -> Boolean,
    private val onDrop: (Any) -> Unit,
) {
    private var dragged by mutableStateOf<Any?>(null)
    /** Top of the dragged row in the viewport, under the finger. */
    private var top by mutableFloatStateOf(0f)
    /** [top] where the drag started: a row picked up near an edge only scrolls once dragged towards it. */
    private var startTop = 0f
    private var settling by mutableStateOf<Any?>(null)
    private val settle = Animatable(0f)
    private var scroller: Job? = null
    /** Layout from before the last move: rows aren't where it says anymore. */
    private var stale: LazyListLayoutInfo? = null

    private fun row(key: Any): LazyListItemInfo? = list.layoutInfo.visibleItemsInfo.find { it.key == key }

    fun isDragging(key: Any) = dragged == key

    fun handle(key: Any): Modifier = Modifier.pointerInput(this, key) {
        awaitEachGesture {
            awaitFirstDown().let { down ->
                down.consume()
                start(key)
                try {
                    drag(down.id) {
                        val dy = it.positionChange().y
                        it.consume()
                        top += dy
                        moveRows()
                    }
                } finally {
                    stop()
                }
            }
        }
    }

    /** For every row that can move or be passed. */
    fun item(scope: LazyItemScope, key: Any): Modifier = when (key) {
        dragged -> Modifier.zIndex(1f).graphicsLayer { translationY = row(key)?.let { top - it.offset } ?: 0f }
        settling -> Modifier.zIndex(1f).graphicsLayer { translationY = settle.value }
        else -> with(scope) { Modifier.animateItem(fadeInSpec = null, placementSpec = fast(), fadeOutSpec = null) }
    }

    private fun start(key: Any) {
        val row = row(key) ?: return
        dragged = key
        settling = null
        stale = null
        top = row.offset.toFloat()
        startTop = top
        haptics.performHapticFeedback(HapticFeedbackType.LongPress)
        scroller?.cancel()
        scroller = scope.launch { scrollAtEdges(key) }
    }

    private fun stop() {
        val key = dragged ?: return
        scroller?.cancel()
        val offset = row(key)?.let { top - it.offset } ?: 0f
        dragged = null
        settling = key
        scope.launch {
            settle.snapTo(offset)
            settle.animateTo(0f, fast())
            if (settling == key) settling = null
        }
        onDrop(key)
    }

    /** Swaps with the rows whose middle the dragged one's middle has passed, one per layout. */
    private fun moveRows() {
        val key = dragged ?: return
        val layout = list.layoutInfo
        if (layout === stale) return
        val row = row(key) ?: return
        val middle = top + row.size / 2f
        fun LazyListItemInfo.middle() = offset + size / 2f
        val passed = layout.visibleItemsInfo.filter { it.index > row.index && it.middle() < middle }.asReversed() +
            layout.visibleItemsInfo.filter { it.index < row.index && it.middle() > middle }
        val target = passed.firstOrNull { onMove(key, it.key) } ?: return
        stale = layout
        haptics.performHapticFeedback(HapticFeedbackType.SegmentFrequentTick)
        // The list keeps its first visible row in place by key: moving that one would scroll along.
        val first = list.firstVisibleItemIndex
        if (row.index == first || target.index == first) list.requestScrollToItem(first, list.firstVisibleItemScrollOffset)
    }

    private suspend fun scrollAtEdges(key: Any) {
        var last = withFrameNanos { it }
        while (true) {
            val now = withFrameNanos { it }
            val seconds = (now - last) / 1e9f
            last = now
            val size = row(key)?.size ?: continue
            val layout = list.layoutInfo
            val above = layout.viewportStartOffset + edge - top
            val below = top + size - (layout.viewportEndOffset - edge)
            val push = when {
                above > 0 && top < startTop -> -above
                below > 0 && top > startTop -> below
                else -> 0f
            }
            if (push != 0f) list.scrollBy((push / edge).coerceIn(-1.5f, 1.5f) * SCROLL_PER_SECOND * edge * seconds)
            moveRows()
        }
    }

    private companion object {
        /** Scroll speed with the row at the edge, in [edge]s. */
        const val SCROLL_PER_SECOND = 10f
    }
}

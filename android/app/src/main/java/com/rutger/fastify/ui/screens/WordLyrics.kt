package com.rutger.fastify.ui.screens

import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.LongState
import androidx.compose.runtime.MutableState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.drawWithContent
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.drawscope.clipRect
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.TextLayoutResult
import androidx.compose.ui.text.drawText
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.rutger.fastify.container
import com.rutger.fastify.core.LyricsSync
import com.rutger.fastify.data.LyricLineData
import com.rutger.fastify.data.LyricWordData
import com.rutger.fastify.data.LyricsData
import kotlinx.coroutines.delay

/**
 * A word-synced line as one string (so it wraps exactly like plain text) plus each word's char
 * range in it: [starts] inclusive, [ends] exclusive without the trailing space.
 */
internal class WordLine(val text: String, val words: List<LyricWordData>, val starts: IntArray, val ends: IntArray)

internal fun LyricLineData.wordLine(): WordLine? {
    if (wordTimings.isEmpty()) return null
    val sb = StringBuilder()
    val starts = IntArray(wordTimings.size)
    val ends = IntArray(wordTimings.size)
    wordTimings.forEachIndexed { i, w ->
        starts[i] = sb.length + (w.text.length - w.text.trimStart().length)
        ends[i] = maxOf(starts[i], sb.length + w.text.trimEnd().length)
        sb.append(w.text)
    }
    val text = sb.toString().trimEnd()
    for (i in ends.indices) { ends[i] = ends[i].coerceAtMost(text.length); starts[i] = starts[i].coerceAtMost(ends[i]) }
    return WordLine(text, wordTimings, starts, ends)
}

/** Per line: its [WordLine] when the lyrics are word-synced and the line has timings, else null. */
internal fun LyricsData.wordLines(): List<WordLine?> =
    if (sync == LyricsSync.WORD) lines.map { it.wordLine() } else lines.map { null }

private const val RESYNC_NS = 250_000_000L
private const val MAX_BACKSTEP_MS = 300L

/**
 * Playback position for the word fill: while [enabled] and playing, advanced every frame from the
 * last sampled position (resampled every 250 ms), so the fill moves smoothly. Read it only in the
 * draw phase (see [wordFill]) so a frame redraws one line instead of recomposing the list.
 */
@Composable
internal fun rememberFramePosition(enabled: Boolean): LongState {
    val player = LocalContext.current.container.player
    val state by player.state.collectAsStateWithLifecycle()
    val playing = state.isPlaying
    val pos = remember { mutableLongStateOf(player.position()) }
    LaunchedEffect(enabled, playing) {
        if (!enabled) return@LaunchedEffect
        if (!playing) {
            while (true) { pos.longValue = player.position(); delay(200) }
        }
        var anchor = player.position()
        var anchorAt = -1L
        while (true) {
            withFrameNanos { now ->
                if (anchorAt < 0 || now - anchorAt > RESYNC_NS) { anchor = player.position(); anchorAt = now }
                val next = anchor + (now - anchorAt) / 1_000_000
                val prev = pos.longValue
                // A resample landing a few ms behind the interpolation would make the fill twitch back;
                // real seeks are bigger than that.
                pos.longValue = if (next < prev && prev - next < MAX_BACKSTEP_MS) prev else next
            }
        }
    }
    return pos
}

/**
 * Draws the sung part of [line] over the (dimmed) text in [sung]: earlier words fully, the current
 * word filled left to right with a soft edge by its progress. [layout] comes from the Text's
 * onTextLayout; place this after any padding so it shares the text's origin. LTR only.
 */
internal fun Modifier.wordFill(line: WordLine, position: LongState, layout: MutableState<TextLayoutResult?>, sung: Color): Modifier =
    drawWithContent {
        drawContent()
        val l = layout.value ?: return@drawWithContent
        if (l.layoutInput.text.text != line.text) return@drawWithContent
        val pos = position.longValue
        val i = line.words.indexOfLast { it.startMs <= pos }
        if (i < 0) return@drawWithContent
        val w = line.words[i]
        val progress = if (w.endMs <= w.startMs) 1f else ((pos - w.startMs).toFloat() / (w.endMs - w.startMs)).coerceIn(0f, 1f)
        val s = line.starts[i]
        val e = line.ends[i]
        val row = l.getLineForOffset(s)
        // Clamped: offsets in an ellipsized tail (one-line preview) can report positions past the line.
        val right = l.getLineRight(row)
        val x0 = l.getHorizontalPosition(s, true).coerceAtMost(right)
        val x1 = (if (e > s && l.getLineForOffset(e) == row) l.getHorizontalPosition(e, true) else right).coerceIn(x0, right)
        val x = x0 + (x1 - x0) * progress
        val top = l.getLineTop(row)
        val bottom = l.getLineBottom(row)
        if (top > 0f) clipRect(0f, 0f, size.width, top) { drawText(l, sung) }
        if (x0 > 0f) clipRect(0f, top, x0, bottom) { drawText(l, sung) }
        if (progress >= 1f) clipRect(x0, top, x1, bottom) { drawText(l, sung) }
        else if (x - x0 >= 0.5f) clipRect(x0, top, size.width, bottom) {
            val brush = Brush.horizontalGradient(
                listOf(sung, sung.copy(alpha = 0f)),
                startX = maxOf(x0, x - 6.dp.toPx()),
                endX = x,
            )
            drawText(l, brush)
        }
    }

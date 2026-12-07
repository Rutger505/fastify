package com.rutger.fastify.ui.screens

import com.rutger.fastify.ui.fastScrollToItem
import com.rutger.fastify.ui.KeepScreenOn
import com.rutger.fastify.ui.fast
import androidx.compose.animation.animateColorAsState
import androidx.compose.animation.core.animateFloatAsState
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.KeyboardArrowDown
import androidx.compose.material.icons.filled.Pause
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.compose.ui.text.TextLayoutResult
import com.rutger.fastify.container
import com.rutger.fastify.core.LyricsSource
import com.rutger.fastify.core.LyricsSync
import com.rutger.fastify.data.LyricsData
import com.rutger.fastify.diag.AppLog
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay

internal sealed interface LyricsState {
    data object Loading : LyricsState
    data object None : LyricsState
    data class Error(val message: String) : LyricsState
    data class Loaded(val lyrics: LyricsData) : LyricsState
}

/** Full-screen lyrics for the current track. Synced lyrics follow playback; tap a line to seek. */
@Composable
fun LyricsScreen(onClose: () -> Unit) {
    KeepScreenOn("lyrics")
    val c = LocalContext.current.container
    val player = c.player
    val playerState by player.state.collectAsStateWithLifecycle()
    val track = playerState.current
    val lyrics = rememberLyrics(track?.id)
    val position = rememberPlaybackPosition()
    LaunchedEffect(lyrics) {
        if (lyrics is LyricsState.Loaded) AppLog.d("Lyrics", "showing lyrics for ${track?.id}: sync=${lyrics.lyrics.sync} source=${lyrics.lyrics.source} lines=${lyrics.lyrics.lines.size}")
    }

    // Pure black + light text: readable in direct sunlight (e.g. on the bike).
    Column(Modifier.fillMaxSize().background(Color.Black)) {
        Row(Modifier.fillMaxWidth().padding(8.dp), verticalAlignment = Alignment.CenterVertically) {
            IconButton(onClick = onClose) { Icon(Icons.Default.KeyboardArrowDown, "Close", tint = Color.White) }
            Column(Modifier.weight(1f)) {
                Text(track?.title.orEmpty(), color = Color.White, fontWeight = FontWeight.Bold, maxLines = 1, overflow = TextOverflow.Ellipsis)
                Text(track?.artists.orEmpty(), color = Color.White.copy(alpha = 0.8f), style = MaterialTheme.typography.bodySmall,
                    maxLines = 1, overflow = TextOverflow.Ellipsis)
            }
            IconButton(onClick = player::togglePlay) {
                Icon(if (playerState.isPlaying) Icons.Default.Pause else Icons.Default.PlayArrow, "Play/pause", tint = Color.White)
            }
        }
        when (val s = lyrics) {
            LyricsState.Loading -> Box(Modifier.fillMaxSize(), Alignment.Center) { CircularProgressIndicator(color = Color.White) }
            LyricsState.None -> Box(Modifier.fillMaxSize(), Alignment.Center) {
                Text("No lyrics for this song", color = Color.White, style = MaterialTheme.typography.titleMedium)
            }
            is LyricsState.Error -> ErrorCard("Couldn't load lyrics", s.message)
            is LyricsState.Loaded -> LyricsLines(s.lyrics, position, onSeek = player::seekTo)
        }
    }
}

/** Lyrics of [trackId] (cached forever by the repository), reloaded when the track changes. */
@Composable
internal fun rememberLyrics(trackId: String?): LyricsState {
    val c = LocalContext.current.container
    var lyrics by remember { mutableStateOf<LyricsState>(LyricsState.Loading) }
    LaunchedEffect(trackId) {
        val id = trackId ?: return@LaunchedEffect
        lyrics = LyricsState.Loading
        lyrics = try {
            c.library.lyrics(id)?.let { LyricsState.Loaded(it) } ?: LyricsState.None
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            LyricsState.Error("${e.javaClass.simpleName}: ${e.message}")
        }
    }
    return lyrics
}

/** Playback position, polled while shown (the player state only updates it coarsely). */
@Composable
internal fun rememberPlaybackPosition(): Long {
    val player = LocalContext.current.container.player
    var position by remember { mutableLongStateOf(player.position()) }
    LaunchedEffect(Unit) {
        while (true) {
            position = player.position()
            delay(200)
        }
    }
    return position
}

/** Index of the line being sung, -1 before the first line or for unsynced lyrics. */
internal fun LyricsData.currentLine(position: Long): Int =
    if (synced) lines.indexOfLast { it.startMs <= position } else -1

@Composable
private fun LyricsLines(lyrics: LyricsData, position: Long, onSeek: (Long) -> Unit) {
    val lines = lyrics.lines
    val current = lyrics.currentLine(position)
    val listState = rememberLazyListState()
    val wordLines = remember(lyrics) { lyrics.wordLines() }
    val framePosition = rememberFramePosition(lyrics.sync == LyricsSync.WORD)
    val wordDim = Color.White.copy(alpha = 0.5f)
    LaunchedEffect(current) {
        // Keep the current line in the upper third, like Spotify.
        if (current >= 0) listState.fastScrollToItem((current - 2).coerceAtLeast(0))
    }
    LazyColumn(state = listState, contentPadding = PaddingValues(horizontal = 24.dp, vertical = 16.dp), modifier = Modifier.fillMaxSize()) {
        itemsIndexed(lines) { i, line ->
            val color by animateColorAsState(
                when {
                    !lyrics.synced -> Color.White
                    // Word sync: the current line's unsung words stay dim, [wordFill] paints the sung part.
                    i == current && wordLines[i] != null -> wordDim
                    i == current -> Color.White
                    i < current -> Color.White.copy(alpha = 0.5f)
                    // Upcoming lines must stay easy to read at a glance; only a bit dimmer than the current one.
                    else -> Color.White.copy(alpha = 0.8f)
                },
                animationSpec = fast(),
                label = "lyric",
            )
            val fontSize by animateFloatAsState(
                if (lyrics.synced && i == current) CURRENT_LINE_SP else LINE_SP,
                animationSpec = fast(),
                label = "lyricSize",
            )
            val word = wordLines[i]
            val layout = remember(word) { mutableStateOf<TextLayoutResult?>(null) }
            Text(
                word?.text ?: line.words.ifBlank { "♪" },
                color = color,
                style = MaterialTheme.typography.headlineSmall,
                fontSize = fontSize.sp,
                lineHeight = (fontSize * 1.25f).sp,
                fontWeight = FontWeight.Bold,
                onTextLayout = { layout.value = it },
                modifier = Modifier.fillMaxWidth()
                    .then(if (lyrics.synced) Modifier.clickable { onSeek(line.startMs) } else Modifier)
                    .padding(vertical = 8.dp)
                    .then(if (word != null && i == current) Modifier.wordFill(word, framePosition, layout, Color.White) else Modifier),
            )
        }
        item {
            Text(lyrics.attribution(), color = Color.White.copy(alpha = 0.6f),
                style = MaterialTheme.typography.bodySmall, modifier = Modifier.padding(top = 24.dp, bottom = 32.dp))
        }
    }
}

/** Spotify's lyrics name their own provider; the fallbacks are the provider themselves. */
private fun LyricsData.attribution(): String = when (source) {
    LyricsSource.SPOTIFY -> "Lyrics provided by $provider"
    LyricsSource.LRCLIB -> "Lyrics: LRCLIB"
    LyricsSource.MUSIXMATCH -> "Lyrics: Musixmatch"
} + if (sync == LyricsSync.WORD) " · word-synced" else ""

private const val LINE_SP = 24f
private const val CURRENT_LINE_SP = 32f

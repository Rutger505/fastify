package com.rutger.fastify.ui.screens

import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.ui.KeepScreenOn
import com.rutger.fastify.ui.fast
import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.core.animate
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.Orientation
import androidx.compose.foundation.gestures.draggable
import androidx.compose.foundation.gestures.rememberDraggableState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.QueueMusic
import androidx.compose.material.icons.filled.Devices
import androidx.compose.material.icons.filled.AddCircleOutline
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.Group
import androidx.compose.material.icons.filled.KeyboardArrowDown
import androidx.compose.material.icons.filled.Lyrics
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material.icons.filled.Person
import androidx.compose.material.icons.filled.Pause
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.Repeat
import androidx.compose.material.icons.filled.RepeatOne
import androidx.compose.material.icons.filled.Shuffle
import androidx.compose.material.icons.filled.SkipNext
import androidx.compose.material.icons.filled.SkipPrevious
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.LocalContentColor
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Slider
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.text.TextLayoutResult
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.media3.common.Player
import com.rutger.fastify.container
import com.rutger.fastify.core.LyricsSync
import com.rutger.fastify.playback.PlayerConnection
import com.rutger.fastify.playback.PlayerUiState
import com.rutger.fastify.ui.LocalNavigator
import com.rutger.fastify.ui.theme.Green
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlin.math.abs

@Composable
fun MiniPlayer(state: PlayerUiState, player: PlayerConnection, onOpen: () -> Unit) {
    val track = state.current ?: return
    val waited = waitingSeconds(state.waitingSinceMs)
    // Spotify-style: swipe the track info left for next, right for previous; play/pause on the far right.
    Column(Modifier.fillMaxWidth().background(MaterialTheme.colorScheme.surfaceContainerHigh)) {
        Row(
            Modifier.fillMaxWidth().clickable(onClick = onOpen).padding(start = 8.dp, top = 6.dp, bottom = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            SwipeToSkip(player, Modifier.weight(1f)) {
                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                    Artwork(track.imageUrl, 44.dp)
                    Spacer(Modifier.width(10.dp))
                    Column(Modifier.weight(1f)) {
                        Text(track.title, maxLines = 1, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.bodyMedium, fontWeight = FontWeight.SemiBold)
                        Text(track.artists, maxLines = 1, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                }
            }
            IconButton(onClick = player::togglePlay) {
                PlayPauseIcon(state, waited != null, 24.dp, 36.dp)
            }
        }
        val labelPad = Modifier.padding(start = 62.dp, bottom = 4.dp)
        when {
            state.switchingTo != null -> SwitchingLabel(state.switchingTo, labelPad)
            state.remoteDevice != null -> RemoteLabel(state.remoteDevice, labelPad)
            waited != null -> WaitingLabel(waited, labelPad)
        }
        LinearProgressIndicator(
            progress = { if (state.durationMs > 0) state.positionMs.toFloat() / state.durationMs else 0f },
            modifier = Modifier.fillMaxWidth().height(2.dp),
            color = MaterialTheme.colorScheme.onSurface,
            trackColor = MaterialTheme.colorScheme.surfaceVariant,
            drawStopIndicator = {},
            gapSize = 0.dp,
        )
    }
}

/** Green "Playing on <device>" line, like Spotify's Connect bar. */
@Composable
fun RemoteLabel(device: String, modifier: Modifier = Modifier) {
    Row(modifier, verticalAlignment = Alignment.CenterVertically) {
        Icon(Icons.Default.Devices, null, tint = Green, modifier = Modifier.size(14.dp))
        Spacer(Modifier.width(6.dp))
        Text("Playing on $device", color = Green, style = MaterialTheme.typography.labelMedium, maxLines = 1, overflow = TextOverflow.Ellipsis)
    }
}

/** Instant feedback for a device switch; the transfer itself takes a few seconds. */
@Composable
fun SwitchingLabel(device: String, modifier: Modifier = Modifier) {
    Row(modifier, verticalAlignment = Alignment.CenterVertically) {
        CircularProgressIndicator(Modifier.size(12.dp), color = Green, strokeWidth = 1.5.dp)
        Spacer(Modifier.width(8.dp))
        Text("Switching to $device…", color = Green, style = MaterialTheme.typography.labelMedium, maxLines = 1, overflow = TextOverflow.Ellipsis)
    }
}

/** Seconds play has been waiting for audio data; null when not waiting or under [WAIT_SHOW_MS]. */
@Composable
fun waitingSeconds(sinceMs: Long): Long? {
    val now by produceState(System.currentTimeMillis(), sinceMs) {
        while (sinceMs > 0) {
            value = System.currentTimeMillis()
            delay(250)
        }
    }
    val waited = now - sinceMs
    return if (sinceMs > 0 && waited >= WAIT_SHOW_MS) waited / 1000 else null
}

/** Pause while play is on (also still buffering); a spinner rings it while waiting for audio. */
@Composable
fun PlayPauseIcon(state: PlayerUiState, waiting: Boolean, size: Dp, ring: Dp) {
    val on = state.isPlaying || state.waitingSinceMs > 0
    Box(contentAlignment = Alignment.Center) {
        if (waiting) CircularProgressIndicator(Modifier.size(ring), color = LocalContentColor.current, strokeWidth = 2.dp)
        Icon(if (on) Icons.Default.Pause else Icons.Default.PlayArrow, if (on) "Pause" else "Play", Modifier.size(size))
    }
}

@Composable
fun WaitingLabel(seconds: Long, modifier: Modifier = Modifier) {
    Text("Buffering: waiting for audio data, ${seconds} s", modifier, color = MaterialTheme.colorScheme.onSurfaceVariant,
        style = MaterialTheme.typography.labelMedium, maxLines = 1, overflow = TextOverflow.Ellipsis)
}

private const val WAIT_SHOW_MS = 1_000L
private const val SWIPE_FRACTION = 0.3f
private const val SWIPE_VELOCITY = 1500f
private const val CLOSE_FRACTION = 0.25f

/**
 * Horizontal swipe on [content]: left = next track, right = previous track. The content follows
 * the finger, flies out, and the new track slides in from the other side.
 */
@Composable
fun SwipeToSkip(player: PlayerConnection, modifier: Modifier = Modifier, content: @Composable () -> Unit) {
    var drag by remember { mutableFloatStateOf(0f) }
    var width by remember { mutableIntStateOf(1) }
    Box(
        modifier
            .onSizeChanged { width = it.width.coerceAtLeast(1) }
            .clipToBounds()
            .draggable(
                orientation = Orientation.Horizontal,
                state = rememberDraggableState { drag += it },
                onDragStopped = { velocity ->
                    val w = width.toFloat()
                    val dir = when {
                        drag < -w * SWIPE_FRACTION || velocity < -SWIPE_VELOCITY -> -1
                        drag > w * SWIPE_FRACTION || velocity > SWIPE_VELOCITY -> 1
                        else -> 0
                    }
                    if (dir == 0) {
                        animate(drag, 0f, animationSpec = fast()) { v, _ -> drag = v }
                    } else {
                        animate(drag, dir * w, animationSpec = fast(70)) { v, _ -> drag = v }
                        if (dir < 0) player.next() else player.previousTrack()
                        animate(-dir * w, 0f, animationSpec = fast()) { v, _ -> drag = v }
                    }
                },
            ),
    ) {
        Box(
            Modifier.graphicsLayer {
                translationX = drag
                alpha = 1f - (abs(drag) / width).coerceIn(0f, 1f) * 0.7f
            },
        ) { content() }
    }
}

/**
 * The line being sung right under the cover (plus the next one, dimmed); tap for full lyrics.
 * Takes no space when the track has no synced lyrics, so the cover keeps its size.
 */
@Composable
private fun LyricsPreview(trackId: String?, onOpen: () -> Unit) {
    val lyrics = (rememberLyrics(trackId) as? LyricsState.Loaded)?.lyrics?.takeIf { it.synced && it.lines.isNotEmpty() } ?: return
    val position = rememberPlaybackPosition()
    val current = lyrics.currentLine(position)
    val wordLines = remember(lyrics) { lyrics.wordLines() }
    val framePosition = rememberFramePosition(lyrics.sync == LyricsSync.WORD)
    Column(Modifier.fillMaxWidth().padding(top = 16.dp).clickable(onClick = onOpen)) {
        // New lines come in from the bottom and push the old one out the top.
        AnimatedContent(
            targetState = current,
            transitionSpec = {
                (slideInVertically(fast()) { it } + fadeIn(fast())) togetherWith (slideOutVertically(fast()) { -it } + fadeOut(fast()))
            },
            label = "lyric line",
        ) { i ->
            Column {
                val word = wordLines.getOrNull(i)
                val layout = remember(word) { mutableStateOf<TextLayoutResult?>(null) }
                val sung = LocalContentColor.current
                Text(
                    word?.text ?: lyrics.lines.getOrNull(i)?.words?.ifBlank { null } ?: "♪",
                    // Word sync: unsung words dim, [wordFill] paints the sung part.
                    color = if (word != null) sung.copy(alpha = 0.5f) else Color.Unspecified,
                    style = MaterialTheme.typography.titleMedium,
                    fontWeight = FontWeight.Bold,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    textAlign = TextAlign.Center,
                    onTextLayout = { layout.value = it },
                    modifier = Modifier.fillMaxWidth()
                        .then(if (word != null) Modifier.wordFill(word, framePosition, layout, sung) else Modifier),
                )
                Text(
                    lyrics.lines.getOrNull(i + 1)?.words.orEmpty(),
                    style = MaterialTheme.typography.bodyMedium,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    textAlign = TextAlign.Center,
                    modifier = Modifier.fillMaxWidth(),
                )
            }
        }
    }
}

/**
 * Header text: the playlist/album/artist playback was started from; the track's album when
 * there's no context (search, recently played) or its name is unknown.
 */
fun contextTitle(c: com.rutger.fastify.AppContainer, uri: String?, track: com.rutger.fastify.data.Track?): String {
    val album = track?.album.orEmpty()
    uri ?: return album
    if (uri.endsWith(":collection") || uri == "spotify:collection:tracks") return com.rutger.fastify.data.Collection.Liked.title
    c.contextTitles.get(uri)?.let { return it }
    // Started elsewhere (Spotify desktop over Connect): no stored title.
    com.rutger.fastify.data.Collection.artistLikedId(uri)?.let { artistId ->
        val name = c.library.cachedArtist(artistId)?.name ?: track?.artistRefs?.firstOrNull { it.id == artistId }?.name
        return listOfNotNull(com.rutger.fastify.data.Collection.Liked.title, name).joinToString(" • ")
    }
    val id = uri.substringAfterLast(':')
    if (uri.startsWith("spotify:album:") && track?.albumId == id) return album
    if (uri.startsWith("spotify:artist:")) track?.artistRefs?.firstOrNull { it.id == id }?.let { return it.name }
    val home = c.library.cachedHome()
    return home?.allCollections().orEmpty()
        .firstOrNull { it.id == id }?.title ?: album
}

/**
 * The page the header leads to: the playlist/album/Liked Songs playback started from; the track's
 * album when there's no context. Null for artist contexts (see [contextArtistId]).
 */
fun contextCollection(c: com.rutger.fastify.AppContainer, uri: String?, track: com.rutger.fastify.data.Track?): com.rutger.fastify.data.Collection? {
    uri ?: return track?.albumCollection()
    if (uri.endsWith(":collection") || uri == "spotify:collection:tracks") return com.rutger.fastify.data.Collection.Liked
    com.rutger.fastify.data.Collection.artistLikedId(uri)?.let { artistId ->
        val name = c.library.cachedArtist(artistId)?.name ?: track?.artistRefs?.firstOrNull { it.id == artistId }?.name.orEmpty()
        return com.rutger.fastify.data.Collection.artistLiked(artistId, name)
    }
    val id = uri.substringAfterLast(':')
    val kind = when {
        uri.startsWith("spotify:playlist:") -> com.rutger.fastify.data.CollectionKind.PLAYLIST
        uri.startsWith("spotify:album:") -> com.rutger.fastify.data.CollectionKind.ALBUM
        else -> return null
    }
    if (kind == com.rutger.fastify.data.CollectionKind.ALBUM && track?.albumId == id) return track.albumCollection()
    val home = c.library.cachedHome()
    return home?.allCollections().orEmpty().firstOrNull { it.id == id && it.kind == kind }
        ?: com.rutger.fastify.data.Collection(kind, id, contextTitle(c, uri, track), "", null)
}

private fun contextArtistId(uri: String?): String? = uri?.takeIf { it.startsWith("spotify:artist:") }?.substringAfterLast(':')

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun PlayerScreen(onClose: () -> Unit) {
    KeepScreenOn("player")
    val c = LocalContext.current.container
    val player = c.player
    val nav = LocalNavigator.current
    val state by player.state.collectAsStateWithLifecycle()
    val jam = c.jam
    val jamState by jam.state.collectAsStateWithLifecycle()
    val adderProfiles by jam.profiles.collectAsStateWithLifecycle()
    val likedIds by c.library.likedIds.collectAsStateWithLifecycle()
    var showQueue by remember { mutableStateOf(false) }
    var showArtists by remember { mutableStateOf(false) }
    var showDevices by remember { mutableStateOf(false) }
    var menu by remember { mutableStateOf<TrackMenu?>(null) }
    var dragging by remember { mutableStateOf(false) }
    var dragValue by remember { mutableFloatStateOf(0f) }
    val track = state.current
    // Reads the library snapshot from disk when the name isn't recorded: only on context/track change.
    val header = remember(state.contextUri, track) { contextTitle(c, state.contextUri, track) }
    // Drag the whole screen down to close it, like Spotify's now-playing view.
    var dragY by remember { mutableFloatStateOf(0f) }
    var height by remember { mutableIntStateOf(1) }

    Column(
        Modifier
            .fillMaxSize()
            .onSizeChanged { height = it.height.coerceAtLeast(1) }
            .graphicsLayer { translationY = dragY }
            .draggable(
                orientation = Orientation.Vertical,
                state = rememberDraggableState { dragY = (dragY + it).coerceAtLeast(0f) },
                onDragStopped = { velocity ->
                    if (dragY > height * CLOSE_FRACTION || velocity > SWIPE_VELOCITY) {
                        animate(dragY, height.toFloat(), animationSpec = fast()) { v, _ -> dragY = v }
                        onClose()
                    } else {
                        animate(dragY, 0f) { v, _ -> dragY = v }
                    }
                },
            )
            .padding(horizontal = 24.dp),
    ) {
        Row(Modifier.fillMaxWidth().padding(top = 8.dp), verticalAlignment = Alignment.CenterVertically) {
            IconButton(onClick = onClose) { Icon(Icons.Default.KeyboardArrowDown, "Close") }
            Text(
                header,
                style = MaterialTheme.typography.labelLarge,
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                textAlign = TextAlign.Center,
                // Tap: go to where playback started, scrolled to this track.
                modifier = Modifier.weight(1f).clickable(enabled = track != null) {
                    val uri = state.contextUri
                    val artist = contextArtistId(uri)
                    if (artist != null) nav.openArtist(artist)
                    else contextCollection(c, uri, track)?.let { nav.openContext(it, track?.id) }
                }.padding(vertical = 8.dp),
            )
            IconButton(onClick = { track?.let { menu = TrackMenu(it, inPlayer = true) } }) {
                Icon(Icons.Default.MoreVert, "More options")
            }
        }
        Spacer(Modifier.height(24.dp))
        // Square art that shrinks on short screens so the controls and bottom bar always fit.
        Box(Modifier.fillMaxWidth().weight(1f), contentAlignment = Alignment.Center) {
        SwipeToSkip(player, Modifier.aspectRatio(1f, matchHeightConstraintsFirst = true)) {
            Artwork(track?.imageUrl, 1000.dp, modifier = Modifier.fillMaxSize(), corner = 8.dp)
        }
        }
        LyricsPreview(track?.id, onOpen = nav::openLyrics)
        Spacer(Modifier.height(24.dp))
        Row(verticalAlignment = Alignment.CenterVertically) {
            Column(Modifier.weight(1f)) {
                // Title opens the album, artists open the artist, like Spotify.
                Text(track?.title.orEmpty(), style = MaterialTheme.typography.headlineSmall, fontWeight = FontWeight.Bold,
                    maxLines = 1, overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.clickable(enabled = track?.albumId != null) { track?.albumCollection()?.let(nav::openCollection) })
                Text(track?.artists.orEmpty(), style = MaterialTheme.typography.bodyLarge, color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1, overflow = TextOverflow.Ellipsis,
                    modifier = Modifier.clickable(enabled = !track?.artistRefs.isNullOrEmpty()) {
                        val refs = track?.artistRefs.orEmpty()
                        if (refs.size == 1) nav.openArtist(refs[0].id) else showArtists = true
                    })
            }
            if (track != null) {
                val liked = likedIds?.contains(track.id)
                LaunchedEffect(track.id) { c.scope.launch { c.library.loadLiked("player") } }
                // Spotify's add button: not liked = like + straight to the add-to-playlist page
                // (dismissing keeps the like); liked = just the page, its Liked row un-likes.
                // Unknown (null) = just the page too, its Liked row shows the state once loaded.
                IconButton(onClick = {
                    AppLog.d("Library", "player add button: track=${track.id} liked=$liked known ids=${likedIds?.size ?: "not loaded"}")
                    if (liked == false) {
                        c.scope.launch {
                            try {
                                c.library.setLiked(track, true, "player")
                            } catch (e: Exception) {
                                if (e is CancellationException) throw e
                                withContext(Dispatchers.Main) { c.app.toast("Like failed: ${e.javaClass.simpleName}: ${e.message}") }
                            }
                        }
                    }
                    menu = TrackMenu(track, inPlayer = true, addToPlaylist = true)
                }) {
                    Icon(if (liked == true) Icons.Default.CheckCircle else Icons.Default.AddCircleOutline,
                        when (liked) {
                            true -> "In Liked Songs, add to playlist"
                            false -> "Add to Liked Songs"
                            null -> "Add to playlist"
                        },
                        tint = if (liked == true) Green else MaterialTheme.colorScheme.onSurface)
                }
            }
        }
        Spacer(Modifier.height(12.dp))

        val duration = state.durationMs.coerceAtLeast(1)
        Slider(
            value = if (dragging) dragValue else (state.positionMs.toFloat() / duration).coerceIn(0f, 1f),
            onValueChange = { dragging = true; dragValue = it },
            onValueChangeFinished = {
                player.seekTo((dragValue * duration).toLong())
                dragging = false
            },
        )
        Row(Modifier.fillMaxWidth()) {
            Text(formatTime(if (dragging) (dragValue * duration).toLong() else state.positionMs),
                style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            Spacer(Modifier.weight(1f))
            Text(formatTime(state.durationMs), style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        val waited = waitingSeconds(state.waitingSinceMs)
        if (waited != null) WaitingLabel(waited)
        state.error?.let {
            androidx.compose.foundation.text.selection.SelectionContainer {
                Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall)
            }
        }
        Spacer(Modifier.height(8.dp))
        Row(
            Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically,
        ) {
            IconButton(onClick = player::toggleShuffle) {
                Icon(Icons.Default.Shuffle, "Shuffle", tint = if (state.shuffle) Green else MaterialTheme.colorScheme.onSurface)
            }
            IconButton(onClick = player::previous, modifier = Modifier.size(56.dp)) {
                Icon(Icons.Default.SkipPrevious, "Previous", modifier = Modifier.size(36.dp))
            }
            FilledIconButton(onClick = player::togglePlay, modifier = Modifier.size(72.dp)) {
                PlayPauseIcon(state, waited != null, 40.dp, 64.dp)
            }
            IconButton(onClick = player::next, modifier = Modifier.size(56.dp)) {
                Icon(Icons.Default.SkipNext, "Next", modifier = Modifier.size(36.dp))
            }
            IconButton(onClick = player::cycleRepeat) {
                Icon(
                    if (state.repeatMode == Player.REPEAT_MODE_ONE) Icons.Default.RepeatOne else Icons.Default.Repeat,
                    "Repeat",
                    tint = if (state.repeatMode != Player.REPEAT_MODE_OFF) Green else MaterialTheme.colorScheme.onSurface,
                )
            }
        }
        Spacer(Modifier.height(8.dp))
        // Bottom bar: Jam + devices left, lyrics + queue right, nothing centered.
        Row(Modifier.fillMaxWidth().padding(bottom = 16.dp), verticalAlignment = Alignment.CenterVertically) {
            val inJam = jamState.jam != null
            IconButton(onClick = jam::openSheet) { Icon(Icons.Default.Group, "Jam", tint = if (inJam) Green else LocalContentColor.current) }
            // Box takes the free space; the clickable row inside only its content, ellipsized when long.
            Box(Modifier.weight(1f), contentAlignment = Alignment.CenterStart) {
                Row(Modifier.clickable { showDevices = true }.padding(8.dp), verticalAlignment = Alignment.CenterVertically) {
                    val switching = state.switchingTo
                    val remote = state.remoteDevice
                    if (switching != null) {
                        CircularProgressIndicator(Modifier.size(20.dp), color = Green, strokeWidth = 2.dp)
                        Spacer(Modifier.width(6.dp))
                        Text("Switching to $switching…", color = Green, style = MaterialTheme.typography.labelMedium, maxLines = 1, overflow = TextOverflow.Ellipsis)
                    } else {
                        Icon(Icons.Default.Devices, "Devices", tint = if (remote != null) Green else MaterialTheme.colorScheme.onSurface)
                        if (remote != null) {
                            Spacer(Modifier.width(6.dp))
                            Text(remote, color = Green, style = MaterialTheme.typography.labelMedium, maxLines = 1, overflow = TextOverflow.Ellipsis)
                        }
                    }
                }
            }
            IconButton(onClick = { if (track != null) nav.openLyrics() }) { Icon(Icons.Default.Lyrics, "Lyrics") }
            IconButton(onClick = { showQueue = true }) { Icon(Icons.AutoMirrored.Filled.QueueMusic, "Queue") }
        }
    }

    if (showQueue) {
        FastifySheet(onDismiss = { showQueue = false }) {
            val listState = rememberLazyListState()
            // Show the queue in play order (shuffled when shuffle is on), like Spotify.
            // One snapshot: the item lambdas run later, when `state` may already be a shorter queue
            // (swipe-remove crashed with IndexOutOfBounds when they read `state` directly).
            val queue = state.queue
            val order = state.order.takeIf { it.size == queue.size } ?: queue.indices.toList()
            // Played tracks only on request: the sheet opens at the current track.
            var showHistory by remember { mutableStateOf(false) }
            val played = order.indexOf(state.index).coerceAtLeast(0)
            val visible = if (showHistory) order else order.drop(played)
            // Expanding keeps the current track in view with the latest played tracks just above it.
            LaunchedEffect(showHistory) { if (showHistory) listState.scrollToItem((played - 2).coerceAtLeast(0)) }
            SheetTitle("Queue")
            LazyColumn(state = listState, modifier = Modifier.fillMaxWidth().fillMaxHeight(0.85f)) {
                if (played > 0) item(key = "history") {
                    TextButton(onClick = { showHistory = !showHistory }, modifier = Modifier.padding(start = 8.dp)) {
                        Text(if (showHistory) "Hide history" else "Show history ($played)")
                    }
                }
                items(visible, key = { i -> "$i-${queue[i].id}" }) { i ->
                    val t = queue[i]
                    // Sections after the current track: hand-queued, then the playlist, then recommendations.
                    val pos = order.indexOf(i)
                    val cur = order.indexOf(state.index)
                    val prev = order.getOrNull(pos - 1)
                    fun kind(x: Int) = when { x in state.queued -> 0; state.autoplayFrom in 0..x -> 2; else -> 1 }
                    val header = if (pos <= cur) null else if (prev == state.index || prev == null || kind(prev) != kind(i)) {
                        listOf("Next in queue", "Next up", "Recommended")[kind(i)]
                    } else null
                    if (header != null) {
                        Text(
                            header,
                            style = MaterialTheme.typography.titleSmall,
                            modifier = Modifier.padding(start = 16.dp, top = 16.dp, bottom = 4.dp),
                        )
                    }
                    // Jam: who queued it (members from the session, else their public profile).
                    val rawAdder = state.addedBy[i]?.takeIf { i in state.queued }
                    val jamInfo = jamState.jam
                    val adder = if (rawAdder != null && jamInfo != null) jam.adder(rawAdder, jamInfo, adderProfiles) else null
                    if (rawAdder != null && jamInfo != null && adder == null) LaunchedEffect(rawAdder) { jam.lookupProfile(rawAdder) }
                    TrackRow(t, playing = i == state.index, onClick = { player.playQueueIndex(i) },
                        // Played tracks stay as history: only upcoming ones can be removed.
                        onMore = { menu = TrackMenu(t, queueIndex = i.takeIf { pos > cur }) }, queued = i in state.queued,
                        addedBy = adder,
                        onSwipeQueue = { player.addToQueue(t) },
                        onSwipeRemove = if (pos > cur) { { player.removeFromQueue(i) } } else null,
                        openPlayerIfPlaying = false)
                }
            }
        }
    }

    if (showArtists && track != null) {
        FastifySheet(onDismiss = { showArtists = false }) {
            SheetTitle("Artists")
            track.artistRefs.forEach { a ->
                MenuItem(Icons.Default.Person, a.name) {
                    showArtists = false
                    nav.openArtist(a.id)
                }
            }
        }
    }

    if (showDevices) DevicesSheet(onDismiss = { showDevices = false })

    menu?.let { TrackMenuSheet(it, onDismiss = { menu = null }) }
}

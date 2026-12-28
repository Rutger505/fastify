package com.rutger.fastify.ui.screens

import android.content.Context
import android.widget.Toast
import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.SizeTransform
import androidx.compose.animation.slideInHorizontally
import androidx.compose.animation.slideOutHorizontally
import androidx.compose.animation.togetherWith
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.filled.Add
import androidx.compose.material.icons.filled.Edit
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.RangeSlider
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.TextButton
import androidx.compose.ui.draw.alpha
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.QueueMusic
import androidx.compose.material.icons.filled.AddCircleOutline
import androidx.compose.material.icons.filled.Album
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.ContentCut
import androidx.compose.material.icons.filled.Lyrics
import androidx.compose.material.icons.filled.Person
import androidx.compose.material.icons.filled.RemoveCircleOutline
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.SheetState
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.input.nestedscroll.NestedScrollConnection
import androidx.compose.ui.input.nestedscroll.NestedScrollSource
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.unit.Velocity
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.rutger.fastify.AppContainer
import com.rutger.fastify.container
import com.rutger.fastify.data.Collection
import com.rutger.fastify.data.CollectionKind
import com.rutger.fastify.data.Track
import com.rutger.fastify.data.Trim
import com.rutger.fastify.data.TrimStore
import com.rutger.fastify.data.toTrack
import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.ui.LocalNavigator
import com.rutger.fastify.ui.fast
import com.rutger.fastify.ui.theme.Green
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlin.math.roundToLong

/** What a track's "⋮" menu is about: the track and where it is shown. */
data class TrackMenu(
    val track: Track,
    /** List the row belongs to: hides "Go to album" on that album's own page, names "Edit playlist" "Remove from playlist" in an own playlist. */
    val context: Collection? = null,
    /** Opened from the now-playing screen: adds "Show lyrics". */
    val inPlayer: Boolean = false,
    /** Row in the play queue: adds "Remove from queue". */
    val queueIndex: Int? = null,
    /** Open straight on "Edit playlist" (player add button). */
    val editPlaylist: Boolean = false,
)

/** Sheet pages; Main first: moving to a higher ordinal slides forward. */
private const val LIKED_KEY = "liked"

private enum class MenuPage { Main, EditPlaylist, Artists, Trim }

fun Context.toast(msg: String) = Toast.makeText(this, msg, Toast.LENGTH_SHORT).show()

/** Runs a library write in the app scope (survives the sheet closing) and reports the result. */
internal fun AppContainer.write(context: Context, what: String, done: String, block: suspend () -> Unit) =
    writeReporting(context, what) { block(); done }

/** Like [write], but [block] returns the message to show. */
private fun AppContainer.writeReporting(context: Context, what: String, block: suspend () -> String) {
    scope.launch {
        val msg = try {
            block()
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            AppLog.w("Edit", "$what failed", e)
            "$what failed: ${e.javaClass.simpleName}: ${e.message}"
        }
        withContext(Dispatchers.Main) { context.toast(msg) }
    }
}

/** Likes [track] in the app scope. No toast when it works: the UI follows `likedIds`. */
internal fun AppContainer.like(context: Context, track: Track, source: String) {
    scope.launch {
        try {
            library.setLiked(track, true, source)
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            withContext(Dispatchers.Main) { context.toast("Like failed: ${e.javaClass.simpleName}: ${e.message}") }
        }
    }
}

/**
 * Ticks of the "Edit playlist" page, kept in memory while the sheet is open: only what differs from
 * the known state is written on close, so off and on again leaves the track where it was in the list.
 */
private class PlaylistEdits {
    /** Playlists known to have the track. */
    var containing by mutableStateOf<Set<String>>(emptySet())
    /** [LIKED_KEY] or playlist id -> wanted state, only where it differs from the known state. */
    private val wanted = mutableStateMapOf<String, Boolean>()
    /** A row was tapped: the list isn't re-sorted anymore, rows would jump under the finger. */
    var touched = false
        private set

    fun shown(key: String, known: Boolean): Boolean = wanted[key] ?: known

    fun toggle(key: String, known: Boolean) {
        val on = !shown(key, known)
        touched = true
        if (on == known) wanted.remove(key) else wanted[key] = on
        AppLog.d("Edit", "edit playlist: $key -> $on, ${wanted.size} changes waiting for close")
    }

    /** Writes the changes in the app scope; a failure is a toast. */
    fun apply(c: AppContainer, context: Context, track: Track, playlists: List<Collection>) {
        val liked = c.library.likedIds.value?.contains(track.id)
        val like = wanted[LIKED_KEY]?.takeIf { it != liked }
        val changes = playlists.mapNotNull { p -> wanted[p.id]?.takeIf { it != p.id in containing }?.let { p to it } }
        if (!touched) return
        AppLog.i("Edit", "edit playlist closed: track=${track.id} like=${like ?: "unchanged"} playlists=${changes.map { (p, on) -> (if (on) "+" else "-") + p.id }}")
        if (like != null) c.scope.launch { report(context, if (like) "Like" else "Unlike") { c.library.setLiked(track, like, "edit playlist") } }
        if (changes.isNotEmpty()) c.scope.launch {
            for ((p, on) in changes) {
                if (on) report(context, "Add to ${p.title}") { c.library.addToPlaylist(p, track) }
                else report(context, "Remove from ${p.title}") { c.library.removeAllFromPlaylist(p, track) }
            }
        }
    }

    private suspend fun report(context: Context, what: String, block: suspend () -> Unit) {
        try {
            block()
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            AppLog.w("Edit", "$what failed", e)
            withContext(Dispatchers.Main) { context.toast("$what failed: ${e.javaClass.simpleName}: ${e.message}") }
        }
    }
}

/**
 * Spotify-style action sheet: slides up from the bottom, drag it down (or tap outside) to close.
 *
 * Two material3 1.4 quirks made a list inside the sheet (queue) fight the sheet when scrolling down:
 * - While the sheet animates (the ~0.5 s open spring, settles), its draggable starts immediately and
 *   steals the gesture from the list; releasing then springs the sheet past its top (stretch up).
 *   So sheet gestures are off while it animates.
 * - A fling hitting the end of the list hands its leftover upward velocity to the sheet, which
 *   overshoots upward the same way. Upward leftovers are swallowed here; the sheet only goes down.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun FastifySheet(onDismiss: () -> Unit, state: SheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true), content: @Composable () -> Unit) {
    ModalBottomSheet(onDismissRequest = onDismiss, sheetState = state, sheetGesturesEnabled = !state.isAnimationRunning) {
        Column(Modifier.nestedScroll(NoUpwardLeftovers).navigationBarsPadding().padding(bottom = 8.dp)) { content() }
    }
}

private object NoUpwardLeftovers : NestedScrollConnection {
    override fun onPostScroll(consumed: Offset, available: Offset, source: NestedScrollSource) =
        Offset(0f, available.y.coerceAtMost(0f))

    override suspend fun onPostFling(consumed: Velocity, available: Velocity) =
        Velocity(0f, available.y.coerceAtMost(0f))
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun TrackMenuSheet(menu: TrackMenu, onDismiss: () -> Unit) {
    val context = LocalContext.current
    val c = context.container
    val nav = LocalNavigator.current
    val sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true)
    val scope = rememberCoroutineScope()
    var page by remember { mutableStateOf(if (menu.editPlaylist) MenuPage.EditPlaylist else MenuPage.Main) }
    var creating by remember { mutableStateOf(false) }
    val likedIds by c.library.likedIds.collectAsStateWithLifecycle()
    val likedError by c.library.likedError.collectAsStateWithLifecycle()
    LaunchedEffect(Unit) { c.scope.launch { c.library.loadLiked("track menu") } }
    val username by c.username.collectAsStateWithLifecycle()
    val trims by c.trims.trims.collectAsStateWithLifecycle()

    // Rows from old snapshots lack artist/album ids: look them up once.
    var track by remember(menu.track) { mutableStateOf(menu.track) }
    LaunchedEffect(menu.track.id) {
        if (track.artistRefs.isEmpty() || track.albumId == null) {
            runCatching { withContext(Dispatchers.IO) { c.core.tracks(listOf(track.id)).firstOrNull()?.toTrack() } }
                .getOrNull()?.let { track = it }
        }
    }

    val inOwnPlaylist = remember(menu.context, username) {
        menu.context?.kind == CollectionKind.PLAYLIST && c.library.editablePlaylists(username).any { it.id == menu.context.id }
    }

    val playlists = remember(username) { c.library.editablePlaylists(username) }
    val edits = remember(menu.track.id) { PlaylistEdits() }
    val editable by rememberUpdatedState(playlists)
    // Every way the sheet goes away (swipe, back, outside, a menu action, navigation) ends here.
    DisposableEffect(edits) { onDispose { edits.apply(c, context.applicationContext, track, editable) } }

    val trackLiked = likedIds?.contains(track.id)
    LaunchedEffect(track.id, trackLiked) {
        AppLog.d("Library", "track menu: track=${track.id} liked=$trackLiked context=${menu.context?.cacheKey} own playlist=$inOwnPlaylist known ids=${likedIds?.size ?: "not loaded"}")
    }

    fun close(then: () -> Unit = {}) {
        scope.launch { sheetState.hide() }.invokeOnCompletion {
            onDismiss()
            then()
        }
    }

    FastifySheet(onDismiss = onDismiss, state = sheetState) {
        Row(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp), verticalAlignment = Alignment.CenterVertically) {
            Artwork(track.imageUrl, 52.dp)
            Spacer(Modifier.width(12.dp))
            Column(Modifier.weight(1f)) {
                Text(track.title, style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold, maxLines = 1, overflow = TextOverflow.Ellipsis)
                Text(track.artists, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis)
            }
        }
        HorizontalDivider(Modifier.padding(vertical = 4.dp))

        AnimatedContent(
            targetState = page,
            transitionSpec = {
                val forward = targetState.ordinal > initialState.ordinal
                (slideInHorizontally(fast()) { if (forward) it else -it } togetherWith
                    slideOutHorizontally(fast()) { if (forward) -it else it })
                    .using(SizeTransform(clip = true) { _, _ -> fast() })
            },
            label = "menuPage",
        ) { shown ->
            Column(Modifier.fillMaxWidth()) {
                when (shown) {
                    MenuPage.Main -> {
                        // Saved = opens "Edit playlist" (its Liked row un-likes), like the player's add button.
                        when (trackLiked) {
                            false -> MenuItem(Icons.Default.AddCircleOutline, "Add to Liked Songs") {
                                c.write(context, "Like", "Added to Liked Songs") { c.library.setLiked(track, true, "track menu") }
                                close()
                            }
                            true -> MenuItem(Icons.Default.CheckCircle, "Saved to Liked Songs", tint = Green) { page = MenuPage.EditPlaylist }
                            null -> MenuItem(Icons.Default.AddCircleOutline, "Liked Songs", detail = if (likedError == null) "Loading…" else "Loading failed") { page = MenuPage.EditPlaylist }
                        }
                        if (inOwnPlaylist) MenuItem(Icons.Default.RemoveCircleOutline, "Remove from playlist") { page = MenuPage.EditPlaylist }
                        else MenuItem(Icons.Default.Edit, "Edit playlist") { page = MenuPage.EditPlaylist }
                        if (menu.queueIndex != null) {
                            MenuItem(Icons.Default.RemoveCircleOutline, "Remove from queue") {
                                c.player.removeFromQueue(menu.queueIndex)
                                close()
                            }
                        } else {
                            MenuItem(Icons.AutoMirrored.Filled.QueueMusic, "Add to queue") {
                                c.player.addToQueue(track)
                                context.toast("Added to queue")
                                close()
                            }
                        }
                        if (menu.inPlayer) {
                            MenuItem(Icons.Default.Lyrics, "Show lyrics") { close { nav.openLyrics() } }
                        }
                        val album = track.albumCollection()
                        val ctx = menu.context
                        if (album != null && !(ctx?.kind == CollectionKind.ALBUM && ctx.id == album.id)) {
                            MenuItem(Icons.Default.Album, "Go to album") { close { nav.openCollection(album) } }
                        }
                        when (track.artistRefs.size) {
                            0 -> {}
                            1 -> MenuItem(Icons.Default.Person, "Go to artist") { close { nav.openArtist(track.artistRefs[0].id) } }
                            else -> MenuItem(Icons.Default.Person, "Go to artists") { page = MenuPage.Artists }
                        }
                        // trims is read so the item follows the store; saved() normalizes the key.
                        val trim = remember(trims, track.id) { c.trims.saved(track.id) }
                        MenuItem(Icons.Default.ContentCut, if (trim == null) "Trim…" else "Edit trim",
                            detail = trim?.let { "Trimmed ${formatTime(it.startMs)}–${formatTime(it.endMs ?: track.durationMs)}" }) {
                            page = MenuPage.Trim
                        }
                    }

                    MenuPage.Trim -> {
                        val trim = remember(trims, track.id) { c.trims.saved(track.id) }
                        TrimPage(track, trim, c.trims, onDone = { page = MenuPage.Main })
                    }

                    MenuPage.Artists -> {
                        SheetTitle("Artists")
                        track.artistRefs.forEach { a ->
                            MenuItem(Icons.Default.Person, a.name) { close { nav.openArtist(a.id) } }
                        }
                    }

                    MenuPage.EditPlaylist -> {
                        SheetTitle("Edit playlist")
                        // Which playlists already have the track: cached snapshots first, then Spotify's truth.
                        // Tapping one that has it removes it (every copy), so a track is never added twice.
                        var checkError by remember { mutableStateOf<String?>(null) }
                        // Playlists that have the track come first.
                        var ordered by remember(track.id, playlists) { mutableStateOf(playlists) }
                        fun known(ids: Set<String>, source: String) {
                            edits.containing = ids
                            val sort = !edits.touched
                            if (sort) ordered = playlists.sortedByDescending { it.id in ids }
                            AppLog.d("Edit", "track ${track.id} is in ${ids.size} of ${playlists.size} playlists ($source), sorted=$sort")
                        }
                        LaunchedEffect(track.id, playlists) {
                            known(withContext(Dispatchers.IO) { c.library.cachedPlaylistsContaining(playlists, track) }, "cached")
                            try {
                                known(c.library.playlistsContaining(playlists, track), "Spotify")
                            } catch (e: Exception) {
                                if (e is CancellationException) throw e
                                AppLog.w("Edit", "playlist membership check failed", e)
                                checkError = "Membership check failed: ${e.javaClass.simpleName}: ${e.message}"
                            }
                        }
                        checkError?.let { Text(it, modifier = Modifier.padding(horizontal = 16.dp), color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall) }
                        likedError?.let { Text("Loading Liked Songs failed: $it", modifier = Modifier.padding(horizontal = 16.dp), color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall) }
                        LazyColumn(Modifier.fillMaxWidth().height(420.dp)) {
                            item(key = "new") {
                                CreateRow("New playlist") { creating = true }
                            }
                            item(key = "liked") {
                                // Liked Songs as a toggle, so the player's add button can be undone here.
                                val liked = trackLiked?.let { edits.shown(LIKED_KEY, it) }
                                CollectionRow(Collection.Liked, trailing = {
                                    when (liked) {
                                        true -> Icon(Icons.Default.CheckCircle, "Liked, tap to remove", tint = Green)
                                        false -> Icon(Icons.Default.AddCircleOutline, "Not liked, tap to add", tint = MaterialTheme.colorScheme.onSurfaceVariant)
                                        null -> Text(if (likedError == null) "Loading…" else "Loading failed", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                                    }
                                }) {
                                    if (trackLiked != null) edits.toggle(LIKED_KEY, trackLiked)
                                }
                            }
                            items(ordered, key = { it.id }) { p ->
                                val known = p.id in edits.containing
                                val inIt = edits.shown(p.id, known)
                                CollectionRow(p, mosaic = true, trailing = {
                                    if (inIt) Icon(Icons.Default.CheckCircle, "In playlist, tap to remove", tint = Green)
                                    else Icon(Icons.Default.AddCircleOutline, "Not in playlist, tap to add", tint = MaterialTheme.colorScheme.onSurfaceVariant)
                                }) {
                                    edits.toggle(p.id, known)
                                }
                            }
                            if (playlists.isEmpty()) {
                                item { Text("No playlists of your own yet", modifier = Modifier.padding(16.dp), color = MaterialTheme.colorScheme.onSurfaceVariant) }
                            }
                        }
                        if (creating) {
                            NameDialog("New playlist", "", "Create", onDismiss = { creating = false }) { name ->
                                val p = c.library.createPlaylist(name, username, "add sheet")
                                // Created: the sheet goes, the add reports on its own (toast with the real error).
                                c.writeReporting(context, "Add") {
                                    c.library.addToPlaylist(p, track)
                                    "Created ${p.title}, added ${track.title}"
                                }
                                withContext(Dispatchers.Main) { close() }
                            }
                        }
                    }
                }
            }
        }
    }
}

/**
 * Trim editor: picks the part of [track] that plays locally. Min length [TrimStore.MIN_LENGTH_MS]
 * is enforced while dragging; an end at the track's end is stored as "no end". Releasing the
 * slider or a ±1s tap previews the trim on the track if it's in the player
 * ([TrimStore.preview]); leaving without Save drops it.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun TrimPage(track: Track, current: Trim?, store: TrimStore, onDone: () -> Unit) {
    val duration = track.durationMs
    val min = TrimStore.MIN_LENGTH_MS
    LaunchedEffect(track.id) {
        AppLog.d("Trim", "trim page opened track=${track.id} duration=${duration}ms current=${current ?: "none"}")
    }
    SheetTitle("Trim")
    if (duration < min) {
        Text(
            if (duration <= 0) "Can't trim: track duration unknown (durationMs=$duration)"
            else "Can't trim: track is shorter than ${min / 1000} s (${duration}ms)",
            modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp),
            color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodyMedium,
        )
        return
    }
    var start by remember(track.id) { mutableLongStateOf((current?.startMs ?: 0L).coerceIn(0L, duration - min)) }
    var end by remember(track.id) { mutableLongStateOf((current?.endMs ?: duration).coerceIn(start + min, duration)) }
    var error by remember { mutableStateOf<String?>(null) }
    DisposableEffect(track.id) { onDispose { store.endPreview(track.id) } }

    fun endOrNull() = if (end >= duration) null else end
    fun preview() { store.preview(track.id, start, endOrNull()) }

    // Slider snaps to whole seconds (the labels show m:ss); the track's very end stays reachable.
    fun snap(v: Float): Long = if (v >= duration - 500) duration else (v / 1000f).roundToLong() * 1000
    fun moveStart(to: Long) { start = to.coerceIn(0L, end - min); error = null }
    fun moveEnd(to: Long) { end = to.coerceIn(start + min, duration); error = null }

    Column(Modifier.fillMaxWidth().padding(horizontal = 16.dp)) {
        RangeSlider(
            value = start.toFloat()..end.toFloat(),
            onValueChange = { r ->
                // Only the dragged thumb moves; it stops min length away from the other one.
                if (r.start != start.toFloat()) moveStart(snap(r.start))
                if (r.endInclusive != end.toFloat()) moveEnd(snap(r.endInclusive))
            },
            onValueChangeFinished = { preview() },
            valueRange = 0f..duration.toFloat(),
        )
        TrimTimeRow("Start", start, minusEnabled = start > 0, plusEnabled = start < end - min,
            onMinus = { moveStart(start - 1000); preview() }, onPlus = { moveStart(start + 1000); preview() })
        TrimTimeRow("End", end, minusEnabled = end > start + min, plusEnabled = end < duration,
            onMinus = { moveEnd(end - 1000); preview() }, onPlus = { moveEnd(end + 1000); preview() })
        Text("Length ${formatTime(end - start)} of ${formatTime(duration)}", style = MaterialTheme.typography.bodyMedium,
            modifier = Modifier.padding(vertical = 4.dp))
        Text("Applies to local playback. Playing or queued, it's heard right away; kept only after Save.",
            style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        error?.let {
            Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall,
                modifier = Modifier.padding(top = 4.dp))
        }
        Row(Modifier.fillMaxWidth().padding(top = 8.dp), verticalAlignment = Alignment.CenterVertically) {
            TextButton(onClick = { store.clear(track.id); onDone() }, enabled = current != null) { Text("Reset") }
            Spacer(Modifier.weight(1f))
            Button(onClick = {
                val endMs = endOrNull()
                if (store.set(track.id, start, endMs)) onDone()
                else error = "Trim rejected: start ${start}ms, end ${endMs?.let { "${it}ms" } ?: "track end"}: " +
                    "start must be >= 0 and the trim at least ${min / 1000} s long"
            }) { Text("Save") }
        }
    }
}

/** "Start 0:32  -1s +1s": compact fine-tune for one trim edge. */
@Composable
private fun TrimTimeRow(label: String, ms: Long, minusEnabled: Boolean, plusEnabled: Boolean, onMinus: () -> Unit, onPlus: () -> Unit) {
    val pad = PaddingValues(horizontal = 8.dp)
    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
        Text("$label ${formatTime(ms)}", style = MaterialTheme.typography.bodyMedium, modifier = Modifier.weight(1f))
        TextButton(onClick = onMinus, enabled = minusEnabled, contentPadding = pad) { Text("−1s") }
        TextButton(onClick = onPlus, enabled = plusEnabled, contentPadding = pad) { Text("+1s") }
    }
}

/** "+ <label>" row aligned with [CollectionRow] (create playlist). */
@Composable
fun CreateRow(label: String, onClick: () -> Unit) {
    Row(
        Modifier.fillMaxWidth().clickable(onClick = onClick).padding(horizontal = 16.dp, vertical = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Box(Modifier.size(56.dp).clip(RoundedCornerShape(4.dp)).background(MaterialTheme.colorScheme.surfaceVariant), contentAlignment = Alignment.Center) {
            Icon(Icons.Default.Add, null, tint = MaterialTheme.colorScheme.onSurface)
        }
        Text(label, style = MaterialTheme.typography.bodyLarge)
    }
}

/**
 * Name prompt for create/rename. [action] runs in the app scope (a closing screen doesn't cancel
 * the write); the dialog stays open while it runs and shows its real error, closes on success.
 */
@Composable
fun NameDialog(title: String, initial: String, confirmLabel: String, onDismiss: () -> Unit, action: suspend (String) -> Unit) {
    val c = LocalContext.current.container
    var name by remember { mutableStateOf(TextFieldValue(initial, TextRange(0, initial.length))) }
    var busy by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    val focus = remember { FocusRequester() }
    LaunchedEffect(Unit) { focus.requestFocus() }
    val trimmed = name.text.trim()
    val canSubmit = !busy && trimmed.isNotEmpty() && trimmed != initial
    fun submit() {
        if (!canSubmit) return
        busy = true
        error = null
        c.scope.launch {
            val failure = try {
                action(trimmed)
                null
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                "${e.javaClass.simpleName}: ${e.message}"
            }
            withContext(Dispatchers.Main) {
                busy = false
                if (failure == null) onDismiss() else error = "$title failed: $failure"
            }
        }
    }
    AlertDialog(
        onDismissRequest = { if (!busy) onDismiss() },
        title = { Text(title) },
        text = {
            Column {
                OutlinedTextField(
                    value = name,
                    onValueChange = { name = it; error = null },
                    singleLine = true,
                    enabled = !busy,
                    keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.Sentences, imeAction = ImeAction.Done),
                    keyboardActions = KeyboardActions(onDone = { submit() }),
                    modifier = Modifier.fillMaxWidth().focusRequester(focus),
                )
                error?.let { Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall, modifier = Modifier.padding(top = 8.dp)) }
            }
        },
        confirmButton = {
            TextButton(onClick = ::submit, enabled = canSubmit) {
                if (busy) CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp) else Text(confirmLabel)
            }
        },
        dismissButton = { TextButton(onClick = onDismiss, enabled = !busy) { Text("Cancel") } },
    )
}

/**
 * Yes/no prompt for a destructive write. Like [NameDialog]: [action] runs in the app scope, the
 * dialog stays open while it runs and shows its real error, closes on success.
 */
@Composable
fun ConfirmDialog(title: String, text: String, confirmLabel: String, onDismiss: () -> Unit, action: suspend () -> Unit) {
    val c = LocalContext.current.container
    var busy by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    fun submit() {
        if (busy) return
        busy = true
        error = null
        c.scope.launch {
            val failure = try {
                action()
                null
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                "${e.javaClass.simpleName}: ${e.message}"
            }
            withContext(Dispatchers.Main) {
                busy = false
                if (failure == null) onDismiss() else error = "$confirmLabel failed: $failure"
            }
        }
    }
    AlertDialog(
        onDismissRequest = { if (!busy) onDismiss() },
        title = { Text(title) },
        text = {
            Column {
                Text(text)
                error?.let { Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall, modifier = Modifier.padding(top = 8.dp)) }
            }
        },
        confirmButton = {
            TextButton(onClick = ::submit, enabled = !busy) {
                if (busy) CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp) else Text(confirmLabel)
            }
        },
        dismissButton = { TextButton(onClick = onDismiss, enabled = !busy) { Text("Cancel") } },
    )
}

@Composable
fun SheetTitle(text: String) {
    Text(text, style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.Bold,
        modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp))
}

@Composable
fun MenuItem(icon: ImageVector, label: String, tint: androidx.compose.ui.graphics.Color? = null, detail: String? = null, enabled: Boolean = true, onClick: () -> Unit) {
    Row(
        Modifier.fillMaxWidth().clickable(enabled = enabled, onClick = onClick).alpha(if (enabled) 1f else 0.5f).padding(horizontal = 20.dp, vertical = 14.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(icon, null, tint = tint ?: MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.size(24.dp))
        Spacer(Modifier.width(20.dp))
        Column {
            Text(label, style = MaterialTheme.typography.bodyLarge)
            detail?.let { Text(it, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant) }
        }
    }
}

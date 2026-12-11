package com.rutger.fastify.ui.screens

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.filled.Clear
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material.icons.filled.Edit
import androidx.compose.material.icons.filled.Group
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.RemoveCircleOutline
import androidx.compose.material.icons.filled.Search
import androidx.compose.material.icons.filled.Shuffle
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import com.rutger.fastify.container
import com.rutger.fastify.data.Collection
import com.rutger.fastify.data.CollectionKind
import com.rutger.fastify.data.Track
import com.rutger.fastify.ui.LocalNavigator
import com.rutger.fastify.ui.theme.Green
import com.rutger.fastify.ui.rememberAutoDismiss

/** A row as shown: the track plus which copy of it this is in the full list (for removal). */
private data class ShownRow(val track: Track, val occurrence: Int)

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun CollectionScreen(collection: Collection, focusTrackId: String? = null, onFocused: () -> Unit = {}) {
    val context = LocalContext.current
    val c = context.container
    val nav = LocalNavigator.current
    val vm = viewModel(key = collection.cacheKey) { CollectionViewModel(c.library, collection) }
    val state by vm.state.collectAsStateWithLifecycle()
    val playerState by c.player.state.collectAsStateWithLifecycle()
    val shuffleOn by c.shuffle.on.collectAsStateWithLifecycle()
    val tracks = state.data.orEmpty()
    var query by rememberSaveable { mutableStateOf("") }
    var menu by remember { mutableStateOf<TrackMenu?>(null) }
    val username by c.username.collectAsStateWithLifecycle()
    // Rename needs ownership: from the collection or the home snapshot (rootlist owner).
    val owned = collection.kind == CollectionKind.PLAYLIST && username != null &&
        remember(collection.id, username) { c.library.playlistOwner(collection) == username }
    // Renamed here: the title shows the new name (the nav entry keeps the old Collection).
    var title by rememberSaveable(collection.id) { mutableStateOf(collection.title) }
    // Player header: an artist's liked songs say whose ("Liked Songs • Daft Punk").
    val playTitle = if (collection.kind == CollectionKind.ARTIST_LIKED) "$title • ${collection.subtitle}" else title
    // Someone else's playlist in the library: "Remove from library" (unfollow).
    val followed = collection.kind == CollectionKind.PLAYLIST && !owned &&
        remember(collection.id) { c.library.inLibrary(collection) }
    // Owner display name; resolved here when the collection only knows the username (stale snapshot, failed lookup).
    val ownerName by produceState(collection.ownerName?.takeIf { it != collection.owner }, collection.cacheKey) {
        if (collection.kind == CollectionKind.PLAYLIST) c.library.ownerName(collection)?.let { value = it }
    }
    var showOptions by remember { mutableStateOf(false) }
    var renaming by remember { mutableStateOf(false) }
    var collaborators by remember { mutableStateOf(false) }
    var confirmDelete by remember { mutableStateOf(false) }
    // Set (on Main) once the playlist left the library: this screen closes.
    var removed by remember { mutableStateOf(false) }
    LaunchedEffect(removed) { if (removed) nav.back() }

    val rows = remember(tracks) {
        val seen = HashMap<String, Int>()
        tracks.map { t -> ShownRow(t, seen.merge(t.id, 1) { a, b -> a + b }!! - 1) }
    }
    val shown = remember(rows, query) {
        val q = query.trim()
        if (q.isEmpty()) rows else rows.filter {
            it.track.title.contains(q, ignoreCase = true) ||
                it.track.artists.contains(q, ignoreCase = true) ||
                it.track.album.contains(q, ignoreCase = true)
        }
    }
    val shownTracks = remember(shown) { shown.map { it.track } }
    val header = if (collection.kind == CollectionKind.ALBUM) remember(state.data) { c.library.albumHeader(collection.id) } else null
    val playlistArtwork = if (collection.kind == CollectionKind.PLAYLIST) rememberPlaylistArtwork(collection) else null
    val coverImages = playlistArtwork ?: tracks.take(4).map { it.imageUrl }

    val listState = rememberLazyListState()
    // Items above the track rows: cover, search, controls, plus the conditional ones below.
    // Refresh failure over cached data: transient. Nothing loaded: stays.
    val shownError = rememberAutoDismiss(state.error, enabled = state.data != null)
    val leadingItems = 3 + (if (shownError != null) 1 else 0) + (if (state.data == null && state.refreshing) 1 else 0) +
        (if (query.isNotBlank() && shown.isEmpty() && state.data != null) 1 else 0)
    // Opened from the player header: center the playing track once its row exists (cached or fresh list).
    LaunchedEffect(focusTrackId, shown) {
        val id = focusTrackId ?: return@LaunchedEffect
        val index = shown.indexOfFirst { it.track.id == id }
        if (index < 0) {
            if (state.data != null && !state.refreshing) onFocused() // not in this list: give up
            return@LaunchedEffect
        }
        listState.centerItem(leadingItems + index)
        onFocused()
    }

    PullToRefreshBox(isRefreshing = state.refreshing && state.data != null, onRefresh = vm::refresh, modifier = Modifier.fillMaxSize()) {
        LazyColumn(Modifier.fillMaxSize(), state = listState, contentPadding = PaddingValues(bottom = 16.dp)) {
            item {
                Row(Modifier.fillMaxWidth().padding(end = 16.dp), verticalAlignment = Alignment.CenterVertically) {
                    IconButton(onClick = { nav.back() }, modifier = Modifier.padding(4.dp)) {
                        Icon(Icons.AutoMirrored.Filled.ArrowBack, "Back")
                    }
                    // Spotify's "Find in playlist".
                    OutlinedTextField(
                        value = query,
                        onValueChange = { query = it },
                        placeholder = { Text(if (collection.kind == CollectionKind.ALBUM) "Find in album" else "Find in playlist") },
                        leadingIcon = { Icon(Icons.Default.Search, null) },
                        trailingIcon = {
                            if (query.isNotEmpty()) IconButton(onClick = { query = "" }) { Icon(Icons.Default.Clear, "Clear") }
                        },
                        singleLine = true,
                        shape = RoundedCornerShape(8.dp),
                        textStyle = MaterialTheme.typography.bodyMedium,
                        modifier = Modifier.weight(1f).height(52.dp),
                    )
                }
            }
            item {
                Column(Modifier.fillMaxWidth().padding(top = 8.dp), horizontalAlignment = Alignment.CenterHorizontally) {
                    if (collection.kind == CollectionKind.PLAYLIST) {
                        PlaylistArtwork(coverImages, 200.dp, collection.imageUrl)
                    } else {
                        Artwork(collection.imageUrl, 200.dp, liked = collection.kind == CollectionKind.LIKED || collection.kind == CollectionKind.ARTIST_LIKED)
                    }
                    Spacer(Modifier.height(16.dp))
                    Text(title, style = MaterialTheme.typography.headlineSmall, fontWeight = FontWeight.Bold,
                        textAlign = TextAlign.Center, modifier = Modifier.padding(horizontal = 16.dp))
                    if (header != null && header.artists.isNotEmpty()) {
                        // Album artists link to their pages.
                        Row(Modifier.padding(top = 4.dp)) {
                            header.artists.forEachIndexed { i, a ->
                                Text(
                                    a.name + if (i < header.artists.lastIndex) ", " else "",
                                    style = MaterialTheme.typography.titleSmall,
                                    fontWeight = FontWeight.SemiBold,
                                    modifier = Modifier.clickable { nav.openArtist(a.id) },
                                )
                            }
                        }
                    }
                    val subtitle = if (header != null) {
                        listOfNotNull(header.type.replaceFirstChar { it.uppercase() }.takeIf { it.isNotEmpty() }, header.year?.toString())
                    } else if (collection.kind == CollectionKind.PLAYLIST) {
                        // Subtitle already holds the song count; show the owner like Spotify (older snapshots: username).
                        listOfNotNull((ownerName ?: collection.owner)?.let { "By $it" })
                    } else {
                        listOf(collection.subtitle)
                    }
                    Text(
                        (subtitle + listOf(if (state.data != null) "${tracks.size} songs" else ""))
                            .filter { it.isNotEmpty() }.joinToString(" • "),
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        style = MaterialTheme.typography.bodyMedium,
                    )
                }
            }
            item {
                Row(
                    Modifier.fillMaxWidth().padding(horizontal = 8.dp, vertical = 12.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    if (owned || followed) {
                        IconButton(onClick = { showOptions = true }) { Icon(Icons.Default.MoreVert, "Playlist options") }
                    }
                    Spacer(Modifier.weight(1f))
                    // This context's shuffle mode (per playlist); Play starts in it.
                    IconButton(onClick = { c.player.toggleShuffle(collection.contextUri(c.username.value)) }) {
                        Icon(Icons.Default.Shuffle, "Shuffle", tint = if (c.player.shuffleOf(collection.contextUri(c.username.value), playerState, shuffleOn)) Green else MaterialTheme.colorScheme.onSurface)
                    }
                    Spacer(Modifier.width(4.dp))
                    FilledIconButton(
                        onClick = { if (shownTracks.isNotEmpty()) { c.player.play(shownTracks, contextUri = collection.contextUri(c.username.value), contextTitle = playTitle); c.contextHistory.record(collection) } },
                        modifier = Modifier.size(56.dp),
                    ) { Icon(Icons.Default.PlayArrow, "Play", modifier = Modifier.size(32.dp)) }
                }
            }
            shownError?.let { err ->
                item {
                    ErrorCard(
                        if (state.data == null) "Couldn't load tracks" else "Refresh failed, showing cached tracks",
                        err,
                        onRetry = vm::refresh,
                    )
                }
            }
            if (state.data == null && state.refreshing) {
                item { Box(Modifier.fillMaxWidth().padding(32.dp), Alignment.Center) { CircularProgressIndicator() } }
            }
            if (query.isNotBlank() && shown.isEmpty() && state.data != null) {
                item {
                    Text("No songs match \"${query.trim()}\"", modifier = Modifier.fillMaxWidth().padding(24.dp),
                        textAlign = TextAlign.Center, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
            items(shown, key = { "${it.track.id}-${it.occurrence}" }) { row ->
                val t = row.track
                TrackRow(
                    t,
                    playing = playerState.current?.id == t.id,
                    onClick = { c.player.play(shownTracks, shown.indexOf(row), contextUri = collection.contextUri(c.username.value), contextTitle = playTitle); c.contextHistory.record(collection) },
                    onMore = { menu = TrackMenu(t, context = collection, occurrence = row.occurrence) },
                    onSwipeQueue = { c.player.addToQueue(t) },
                )
            }
        }
    }

    menu?.let { TrackMenuSheet(it, onDismiss = { menu = null }) }
    if (showOptions) {
        FastifySheet(onDismiss = { showOptions = false }) {
            SheetTitle(title)
            if (owned) {
                MenuItem(Icons.Default.Edit, "Rename") {
                    showOptions = false
                    renaming = true
                }
                MenuItem(Icons.Default.Group, "Collaborators") {
                    showOptions = false
                    collaborators = true
                }
                MenuItem(Icons.Default.Delete, "Delete") {
                    showOptions = false
                    confirmDelete = true
                }
            } else {
                MenuItem(Icons.Default.RemoveCircleOutline, "Remove from library") {
                    showOptions = false
                    c.write(context, "Remove from library", "Removed from library") {
                        c.library.removeFromLibrary(collection, "UI")
                        withContext(Dispatchers.Main) { removed = true }
                    }
                }
            }
        }
    }
    if (collaborators) {
        CollaboratorsSheet(collection.id, onDismiss = { collaborators = false })
    }
    if (confirmDelete) {
        ConfirmDialog("Delete playlist?", "\"$title\" is removed from your library.", "Delete", onDismiss = { confirmDelete = false }) {
            c.library.removeFromLibrary(collection, "UI")
            withContext(Dispatchers.Main) { removed = true }
        }
    }
    if (renaming) {
        NameDialog("Rename playlist", title, "Rename", onDismiss = { renaming = false }) { name ->
            c.library.renamePlaylist(collection, name)
            withContext(Dispatchers.Main) { title = name }
        }
    }
}

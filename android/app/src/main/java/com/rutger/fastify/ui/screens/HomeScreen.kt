package com.rutger.fastify.ui.screens

import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyHorizontalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.ui.draw.clip
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.Logout
import androidx.compose.material.icons.filled.BugReport
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import com.rutger.fastify.container
import com.rutger.fastify.data.Collection
import com.rutger.fastify.data.Track
import com.rutger.fastify.ui.LocalNavigator
import java.time.LocalTime

private const val SHELF_RELEASES = 12

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun HomeScreen() {
    val c = LocalContext.current.container
    val nav = LocalNavigator.current
    val vm = viewModel { HomeViewModel(c.library) }
    val releasesVm = viewModel { NewReleasesViewModel(c.library) }
    val state by vm.state.collectAsStateWithLifecycle()
    val releases by releasesVm.state.collectAsStateWithLifecycle()
    val playerState by c.player.state.collectAsStateWithLifecycle()
    val home = state.data
    var creating by remember { mutableStateOf(false) }

    PullToRefreshBox(
        isRefreshing = state.refreshing && home != null,
        onRefresh = { vm.refresh(); releasesVm.refresh(); c.scope.launch { c.updater.check() } },
        modifier = Modifier.fillMaxSize(),
    ) {
        LazyColumn(Modifier.fillMaxSize(), contentPadding = PaddingValues(bottom = 16.dp)) {
            item {
                Row(Modifier.padding(start = 16.dp, top = 16.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                    Text(greeting(), style = MaterialTheme.typography.headlineMedium, fontWeight = FontWeight.Bold, modifier = Modifier.weight(1f))
                    IconButton(onClick = nav::openDiagnostics) { Icon(Icons.Default.BugReport, "Diagnostics") }
                    IconButton(onClick = nav::openSettings) { Icon(Icons.Default.Settings, "Settings") }
                    IconButton(onClick = {
                        c.player.stopAndClear()
                        c.queueStore.clear()
                        c.library.clear()
                        c.history.clear()
                        c.streams.clear()
                        c.unplayable.clear()
                        c.forgetUser()
                        c.auth.logout()
                    }) { Icon(Icons.AutoMirrored.Filled.Logout, "Log out") }
                }
            }
            item { UpdateCard(c.updater) }
            state.error?.let { err ->
                item {
                    ErrorCard(
                        if (home == null) "Couldn't load your library" else "Refresh failed, showing cached library",
                        err,
                        onRetry = vm::refresh,
                        onDiagnostics = nav::openDiagnostics,
                    )
                }
            }
            if (home == null) {
                if (state.refreshing) {
                    item { Box(Modifier.fillMaxSize().padding(32.dp), Alignment.Center) { CircularProgressIndicator() } }
                }
                return@LazyColumn
            }

            // Outer keys are per section: the same album/playlist may sit in two shelves, and each
            // shelf keys its own LazyRow, so ids never collide here.
            if (home.recent.isNotEmpty()) {
                item(key = "h:recent-header") { SectionHeader("Recently played") }
                item(key = "h:recent") {
                    RecentGrid(home.recent, playingId = playerState.current?.id) { t ->
                        if (playerState.current?.id == t.id) nav.openPlayer()
                        else c.player.play(home.recent, home.recent.indexOf(t))
                    }
                }
            }

            releases.data?.takeIf { it.isNotEmpty() }?.let { list ->
                item(key = "h:releases") {
                    AlbumShelf("New releases for you", list.take(SHELF_RELEASES), nav::openCollection, onTitleClick = nav::openNewReleases)
                }
            }
            if (home.topSongs.isNotEmpty()) {
                item(key = "h:top") { AlbumShelf("Your top songs", home.topSongs, nav::openCollection) }
            }
            if (home.albums.isNotEmpty()) {
                item(key = "h:albums") { AlbumShelf("Albums", home.albums, nav::openCollection) }
            }

            item(key = "h:playlists") { SectionHeader("Your playlists") }
            item(key = "create") { CreateRow("Create playlist") { creating = true } }
            item(key = "liked") { CollectionRow(Collection.Liked) { nav.openCollection(Collection.Liked) } }
            // Saved Wrapped playlists show under "Your top songs" only.
            val topSongIds = home.topSongs.map { it.id }.toSet()
            items(home.playlists.filter { it.id !in topSongIds }, key = { "p" + it.id }) { playlist ->
                CollectionRow(playlist, mosaic = true) { nav.openCollection(playlist) }
            }
        }
    }

    if (creating) {
        NameDialog("Create playlist", "", "Create", onDismiss = { creating = false }) { name ->
            val p = c.library.createPlaylist(name, c.username.value, "home")
            withContext(Dispatchers.Main) { nav.openCollection(p) }
        }
    }
}

private val RECENT_TILE_ART = 48.dp
private val RECENT_TILE_WIDTH = 176.dp
private val RECENT_GAP = 8.dp

/**
 * Recently played as compact tiles (48 dp cover + title) in a horizontally scrolling grid: two rows
 * from 4 tracks on, one row below that, so the section stays ~104 dp tall.
 */
@Composable
private fun RecentGrid(tracks: List<Track>, playingId: String?, onClick: (Track) -> Unit) {
    val rows = if (tracks.size >= 4) 2 else 1
    LazyHorizontalGrid(
        rows = GridCells.Fixed(rows),
        modifier = Modifier.fillMaxWidth().height(RECENT_TILE_ART * rows + RECENT_GAP * (rows - 1)),
        contentPadding = PaddingValues(horizontal = 16.dp),
        horizontalArrangement = Arrangement.spacedBy(RECENT_GAP),
        verticalArrangement = Arrangement.spacedBy(RECENT_GAP),
    ) {
        items(tracks, key = { it.id }) { t -> RecentTile(t, highlighted = t.id == playingId) { onClick(t) } }
    }
}

@Composable
private fun RecentTile(t: Track, highlighted: Boolean, onClick: () -> Unit) {
    val shape = RoundedCornerShape(4.dp)
    Row(
        Modifier.width(RECENT_TILE_WIDTH).height(RECENT_TILE_ART).clip(shape)
            .background(MaterialTheme.colorScheme.surfaceVariant).clickable(onClick = onClick),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Artwork(t.imageUrl, RECENT_TILE_ART, corner = 0.dp)
        Text(
            t.title,
            maxLines = 2,
            overflow = TextOverflow.Ellipsis,
            style = MaterialTheme.typography.labelMedium,
            fontWeight = FontWeight.SemiBold,
            color = if (highlighted) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurface,
            modifier = Modifier.padding(horizontal = 8.dp),
        )
    }
}

private fun greeting(): String = when (LocalTime.now().hour) {
    in 5..11 -> "Good morning"
    in 12..17 -> "Good afternoon"
    else -> "Good evening"
}

package com.rutger.fastify.ui.screens

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Settings
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import com.rutger.fastify.container
import com.rutger.fastify.data.mergePlayed
import com.rutger.fastify.ui.LocalNavigator
import com.rutger.fastify.ui.rememberAutoDismiss
import kotlinx.coroutines.launch

private const val JUMP_BACK_IN = 6
private const val SHELF_RELEASES = 12
private const val RECENT_TRACKS = 4

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun HomeScreen() {
    val context = LocalContext.current
    val c = context.container
    val nav = LocalNavigator.current
    val vm = viewModel { HomeViewModel(c.library) }
    val releasesVm = viewModel { NewReleasesViewModel(c.library) }
    val state by vm.state.collectAsStateWithLifecycle()
    val releases by releasesVm.state.collectAsStateWithLifecycle()
    val playerState by c.player.state.collectAsStateWithLifecycle()
    val recentTracks by c.history.live.collectAsStateWithLifecycle()
    val localPlayed by c.contextHistory.items.collectAsStateWithLifecycle()
    val home = state.data
    // Refresh failure over cached data: transient. Nothing loaded: stays.
    val shownError = rememberAutoDismiss(state.error, enabled = home != null)
    var menu by remember { mutableStateOf<TrackMenu?>(null) }
    val jumpBackIn = remember(home?.played, localPlayed) {
        mergePlayed(home?.played.orEmpty(), localPlayed).take(JUMP_BACK_IN).map { it.collection }
    }

    PullToRefreshBox(
        isRefreshing = state.refreshing && home != null,
        onRefresh = { vm.refresh(); releasesVm.refresh(); c.scope.launch { c.updater.check() } },
        modifier = Modifier.fillMaxSize(),
    ) {
        LazyColumn(Modifier.fillMaxSize(), contentPadding = PaddingValues(bottom = 16.dp)) {
            item(key = "h:top") {
                // One row: Settings left, "Show all" of the recently played playlists/albums right (no heading).
                Row(
                    Modifier.fillMaxWidth().padding(top = 4.dp, start = 4.dp, end = 4.dp),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    IconButton(onClick = nav::openSettings) { Icon(Icons.Default.Settings, "Settings") }
                    if (home != null) {
                        TextButton(onClick = nav::openLibrary) {
                            Text("Show all", style = MaterialTheme.typography.labelLarge, color = MaterialTheme.colorScheme.onSurfaceVariant)
                        }
                    }
                }
            }
            item(key = "h:update") { UpdateCard(c.updater) }
            item(key = "h:whatsnew") { WhatsNewCard(c.releaseNotes) }
            shownError?.let { err ->
                item(key = "h:error") {
                    ErrorCard(
                        if (home == null) "Couldn't load your library" else "Refresh failed, showing cached library",
                        err,
                        onRetry = vm::refresh,
                        onDiagnostics = nav::openDiagnostics,
                    )
                }
            }
            if (home == null && state.refreshing) {
                item(key = "h:loading") { Box(Modifier.fillMaxWidth().padding(32.dp), Alignment.Center) { CircularProgressIndicator() } }
            }

            // Outer keys are per section: the same album/playlist may sit in two sections.
            if (home != null) {
                home.playedError?.let { err ->
                    item(key = "h:jump-error") { ErrorCard("Couldn't load recently played playlists/albums", err, onRetry = vm::refresh) }
                }
                if (jumpBackIn.isEmpty() && home.playedError == null) {
                    item(key = "h:jump-empty") { EmptyLine("Nothing played yet") }
                }
                jumpBackIn.forEachIndexed { i, col ->
                    item(key = "h:jump:${col.cacheKey}") {
                        LibraryRow(col, trailing = if (i == 0) { { PlayCircle { playCollection(c, context, nav, playerState, col, "home") } } } else null) {
                            nav.openCollection(col)
                        }
                    }
                }
            }

            val releaseList = releases.data
            if (releaseList != null && releaseList.isNotEmpty() || releases.error != null) {
                item(key = "h:releases-header") { SectionHeader("New releases for you", onClick = nav::openNewReleases) }
            }
            releases.error?.let { err ->
                item(key = "h:releases-error") {
                    ErrorCard(if (releaseList == null) "Couldn't load new releases" else "Refresh failed, showing cached releases", err, onRetry = releasesVm::refresh)
                }
            }
            if (!releaseList.isNullOrEmpty()) {
                item(key = "h:releases") {
                    LazyRow(contentPadding = PaddingValues(horizontal = 16.dp)) {
                        items(releaseList.take(SHELF_RELEASES), key = { it.id }) { a -> ReleaseCard(a) { nav.openCollection(a) } }
                    }
                }
            }

            if (recentTracks.isNotEmpty()) {
                item(key = "h:recent-header") { SectionHeader("Recently played", onClick = nav::openHistory) }
                recentTracks.take(RECENT_TRACKS).forEachIndexed { i, t ->
                    item(key = "h:recent:${t.id}") {
                        TrackRow(
                            t,
                            playing = playerState.current?.id == t.id,
                            onClick = { c.player.play(recentTracks, i) },
                            onMore = { menu = TrackMenu(t) },
                            subtitle = "Song · ${t.artists}",
                        )
                    }
                }
            }

            if (home != null && home.madeForYou.isNotEmpty()) {
                item(key = "h:mfy-header") { SectionHeader("Made for you", onClick = nav::openMadeForYou) }
                item(key = "h:mfy") {
                    LazyRow(contentPadding = PaddingValues(horizontal = 16.dp)) {
                        items(home.madeForYou, key = { it.id }) { p -> MadeForYouCard(p) { nav.openCollection(p) } }
                    }
                }
            }
        }
    }

    menu?.let { TrackMenuSheet(it, onDismiss = { menu = null }) }
}

@Composable
internal fun EmptyLine(text: String) {
    Text(text, modifier = Modifier.padding(horizontal = 16.dp, vertical = 8.dp), color = MaterialTheme.colorScheme.onSurfaceVariant)
}

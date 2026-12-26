package com.rutger.fastify.ui.screens

import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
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
import com.rutger.fastify.ui.LocalNavigator

@Composable
private fun PageTitle(title: String) {
    val nav = LocalNavigator.current
    Row(verticalAlignment = Alignment.CenterVertically) {
        IconButton(onClick = { nav.back() }, modifier = Modifier.padding(4.dp)) { Icon(Icons.AutoMirrored.Filled.ArrowBack, "Back") }
        Text(title, style = MaterialTheme.typography.headlineSmall, fontWeight = FontWeight.Bold)
    }
}

/** Every track in Fastify's own play history (history.json, newest first). */
@Composable
fun HistoryScreen() {
    val c = LocalContext.current.container
    val tracks by c.history.live.collectAsStateWithLifecycle()
    val playerState by c.player.state.collectAsStateWithLifecycle()
    var menu by remember { mutableStateOf<TrackMenu?>(null) }

    LazyColumn(Modifier.fillMaxSize(), contentPadding = PaddingValues(bottom = 16.dp)) {
        item(key = "title") { PageTitle("Recently played") }
        if (tracks.isEmpty()) item(key = "empty") { EmptyLine("Nothing played yet") }
        itemsIndexed(tracks, key = { _, t -> t.id }) { i, t ->
            TrackRow(
                t,
                playing = playerState.current?.id == t.id,
                onClick = { c.player.play(tracks, i) },
                onMore = { menu = TrackMenu(t) }, onEditPlaylists = { menu = TrackMenu(t, editPlaylist = true) },
                subtitle = "Song · ${t.artists}",
                onSwipeQueue = { c.player.addToQueue(t) },
            )
        }
    }
    menu?.let { TrackMenuSheet(it, onDismiss = { menu = null }) }
}

/** "Made for you": all of Spotify's personal playlists (from the home snapshot). */
@Composable
fun MadeForYouScreen() {
    val c = LocalContext.current.container
    val nav = LocalNavigator.current
    val vm = viewModel { HomeViewModel(c.library, refreshOnStart = false) }
    val state by vm.state.collectAsStateWithLifecycle()
    val list = state.data?.madeForYou.orEmpty()

    LazyColumn(Modifier.fillMaxSize(), contentPadding = PaddingValues(bottom = 16.dp)) {
        item(key = "title") { PageTitle("Made for you") }
        state.error?.let { err -> item(key = "error") { ErrorCard("Couldn't load your library", err, onRetry = vm::refresh) } }
        if (state.data != null && list.isEmpty()) item(key = "empty") { EmptyLine("None found") }
        items(list, key = { it.id }) { p -> LibraryRow(p) { nav.openCollection(p) } }
    }
}

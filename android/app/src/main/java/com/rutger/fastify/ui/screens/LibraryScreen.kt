package com.rutger.fastify.ui.screens

import android.content.Context
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.Sort
import androidx.compose.material.icons.filled.Add
import androidx.compose.material.icons.filled.Clear
import androidx.compose.material.icons.filled.PushPin
import androidx.compose.material.icons.filled.Search
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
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
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.core.content.edit
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import com.rutger.fastify.container
import com.rutger.fastify.data.Collection
import com.rutger.fastify.data.CollectionKind
import com.rutger.fastify.data.HomeData
import com.rutger.fastify.data.PlayedCollection
import com.rutger.fastify.data.mergePlayed
import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.ui.LocalNavigator
import com.rutger.fastify.ui.theme.Green
import com.rutger.fastify.ui.rememberAutoDismiss
import java.text.Collator
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

enum class LibraryFilter(val label: String) { ALL("All"), PLAYLISTS("Playlists"), ALBUMS("Albums") }

enum class LibrarySort(val label: String) { RECENT("Recent"), AZ("A–Z"), CREATOR("Creator") }

/** Chosen filter + sort of "Playlists & albums", kept across app starts. */
private class LibraryViewPrefs(context: Context) {
    private val prefs = context.getSharedPreferences("library_view", Context.MODE_PRIVATE)
    var filter: LibraryFilter
        get() = prefs.getString("filter", null)?.let { runCatching { LibraryFilter.valueOf(it) }.getOrNull() } ?: LibraryFilter.ALL
        set(v) = prefs.edit { putString("filter", v.name) }
    var sort: LibrarySort
        get() = prefs.getString("sort", null)?.let { runCatching { LibrarySort.valueOf(it) }.getOrNull() } ?: LibrarySort.RECENT
        set(v) = prefs.edit { putString("sort", v.name) }
}

/**
 * Rootlist playlists + saved albums, filtered/sorted. Recent: last played (Spotify's recently
 * played + Fastify's own) first, never played after them in library order.
 */
internal fun libraryItems(home: HomeData, local: List<PlayedCollection>, filter: LibraryFilter, sort: LibrarySort, query: String): List<Collection> {
    val all = when (filter) {
        LibraryFilter.ALL -> home.playlists + home.albums
        LibraryFilter.PLAYLISTS -> home.playlists
        LibraryFilter.ALBUMS -> home.albums
    }
    val q = query.trim()
    val matching = if (q.isEmpty()) all else all.filter { it.title.contains(q, ignoreCase = true) }
    val collator = Collator.getInstance().apply { strength = Collator.PRIMARY }
    return when (sort) {
        LibrarySort.RECENT -> {
            val playedAt = mergePlayed(home.played, local).associate { it.collection.cacheKey to it.playedAt }
            // Stable: unplayed keep library order.
            matching.sortedByDescending { playedAt[it.cacheKey] ?: Long.MIN_VALUE }
        }
        LibrarySort.AZ -> matching.sortedWith(compareBy(collator) { it.title })
        LibrarySort.CREATOR -> matching.sortedWith(compareBy<Collection, String>(collator) { it.creator.orEmpty() }.thenBy(collator) { it.title })
    }
}

private val PinnedLiked = Collection.Liked.copy(subtitle = "Pinned · Your favourites")

/** "Playlists & albums" (Show all on Home): Liked Songs pinned, then playlists + saved albums. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun LibraryScreen() {
    val context = LocalContext.current
    val c = context.container
    val nav = LocalNavigator.current
    val vm = viewModel { HomeViewModel(c.library, refreshOnStart = false) }
    val state by vm.state.collectAsStateWithLifecycle()
    val localPlayed by c.contextHistory.items.collectAsStateWithLifecycle()
    val prefs = remember { LibraryViewPrefs(context) }
    var filter by remember { mutableStateOf(prefs.filter) }
    var sort by remember { mutableStateOf(prefs.sort) }
    var searching by rememberSaveable { mutableStateOf(false) }
    var query by rememberSaveable { mutableStateOf("") }
    var creating by remember { mutableStateOf(false) }
    val home = state.data
    // Refresh failure over cached data: transient. Nothing loaded: stays.
    val shownError = rememberAutoDismiss(state.error, enabled = home != null)
    val shown = remember(home, localPlayed, filter, sort, query, searching) {
        home?.let { libraryItems(it, localPlayed, filter, sort, if (searching) query else "") }.orEmpty()
    }
    val showLiked = filter != LibraryFilter.ALBUMS && (query.isBlank() || !searching ||
        PinnedLiked.title.contains(query.trim(), ignoreCase = true))

    PullToRefreshBox(isRefreshing = state.refreshing && home != null, onRefresh = vm::refresh, modifier = Modifier.fillMaxSize()) {
        LazyColumn(Modifier.fillMaxSize(), contentPadding = PaddingValues(bottom = 16.dp)) {
            item(key = "l:bar") {
                Row(Modifier.fillMaxWidth().padding(4.dp), verticalAlignment = Alignment.CenterVertically) {
                    IconButton(onClick = { nav.back() }) { Icon(Icons.AutoMirrored.Filled.ArrowBack, "Back") }
                    if (searching) {
                        val focus = remember { FocusRequester() }
                        LaunchedEffect(Unit) { focus.requestFocus() }
                        OutlinedTextField(
                            value = query,
                            onValueChange = { query = it },
                            placeholder = { Text("Find in playlists & albums") },
                            leadingIcon = { Icon(Icons.Default.Search, null) },
                            trailingIcon = {
                                IconButton(onClick = { query = ""; searching = false }) { Icon(Icons.Default.Clear, "Close search") }
                            },
                            singleLine = true,
                            shape = RoundedCornerShape(8.dp),
                            textStyle = MaterialTheme.typography.bodyMedium,
                            modifier = Modifier.weight(1f).height(52.dp).focusRequester(focus),
                        )
                    } else {
                        Text("Playlists & albums", style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.Bold,
                            maxLines = 1, overflow = TextOverflow.Ellipsis, modifier = Modifier.weight(1f))
                        IconButton(onClick = { searching = true }) { Icon(Icons.Default.Search, "Search playlists & albums") }
                    }
                    IconButton(onClick = { creating = true }) { Icon(Icons.Default.Add, "Create playlist") }
                }
            }
            item(key = "l:chips") {
                Row(Modifier.padding(horizontal = 16.dp, vertical = 4.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    for (f in LibraryFilter.entries) {
                        Chip(f.label, selected = f == filter) {
                            AppLog.d("Library", "playlists & albums filter: $f")
                            filter = f
                            prefs.filter = f
                        }
                    }
                }
            }
            item(key = "l:sort") {
                Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, top = 8.dp, bottom = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                    Icon(Icons.AutoMirrored.Filled.Sort, "Sort", tint = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.size(18.dp))
                    for (s in LibrarySort.entries) {
                        Text(
                            s.label,
                            style = MaterialTheme.typography.labelLarge,
                            fontWeight = if (s == sort) FontWeight.Bold else FontWeight.Normal,
                            color = if (s == sort) MaterialTheme.colorScheme.onSurface else MaterialTheme.colorScheme.onSurfaceVariant,
                            modifier = Modifier.clip(RoundedCornerShape(4.dp)).clickable {
                                AppLog.d("Library", "playlists & albums sort: $s")
                                sort = s
                                prefs.sort = s
                            }.padding(horizontal = 8.dp, vertical = 6.dp),
                        )
                    }
                    Spacer(Modifier.weight(1f))
                    if (home != null) {
                        Text("${home.playlists.size} playlists · ${home.albums.size} albums", style = MaterialTheme.typography.labelMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                }
            }
            shownError?.let { err ->
                item(key = "l:error") {
                    ErrorCard(if (home == null) "Couldn't load your library" else "Refresh failed, showing cached library", err, onRetry = vm::refresh)
                }
            }
            home?.playedError?.takeIf { sort == LibrarySort.RECENT }?.let { err ->
                item(key = "l:played-error") { ErrorCard("Couldn't load recently played, order may be off", err, onRetry = vm::refresh) }
            }
            if (home == null && state.refreshing) {
                item(key = "l:loading") { Box(Modifier.fillMaxWidth().padding(32.dp), Alignment.Center) { CircularProgressIndicator() } }
            }
            if (showLiked) {
                item(key = "l:liked") {
                    CollectionRow(PinnedLiked, trailing = {
                        Icon(Icons.Default.PushPin, "Pinned", tint = Green, modifier = Modifier.size(18.dp))
                    }) { nav.openCollection(Collection.Liked) }
                }
            }
            if (home != null && searching && query.isNotBlank() && shown.isEmpty() && !showLiked) {
                item(key = "l:nomatch") { EmptyLine("Nothing matches \"${query.trim()}\"") }
            }
            items(shown, key = { "l:" + it.cacheKey }) { col -> LibraryRow(col) { nav.openCollection(col) } }
        }
    }

    if (creating) {
        NameDialog("Create playlist", "", "Create", onDismiss = { creating = false }) { name ->
            val p = c.library.createPlaylist(name, c.username.value, "library")
            withContext(Dispatchers.Main) { nav.openCollection(p) }
        }
    }
}

/** Filter chip: accent filled when selected. No Material chip (no built-in animations). */
@Composable
private fun Chip(label: String, selected: Boolean, onClick: () -> Unit) {
    Text(
        label,
        style = MaterialTheme.typography.labelLarge,
        fontWeight = FontWeight.Medium,
        color = if (selected) Color.Black else MaterialTheme.colorScheme.onSurface,
        modifier = Modifier.clip(RoundedCornerShape(50))
            .background(if (selected) Green else MaterialTheme.colorScheme.surfaceVariant)
            .clickable(onClick = onClick)
            .padding(horizontal = 14.dp, vertical = 7.dp),
    )
}

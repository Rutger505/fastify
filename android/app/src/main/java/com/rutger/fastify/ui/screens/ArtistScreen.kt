package com.rutger.fastify.ui.screens

import com.rutger.fastify.ui.theme.Green
import com.rutger.fastify.ui.fast
import android.text.Html
import android.icu.text.CompactDecimalFormat
import java.text.NumberFormat
import java.util.Locale
import androidx.compose.animation.animateContentSize
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.aspectRatio
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.filled.Check
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material.icons.filled.Shuffle
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.IconButtonDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.pulltorefresh.PullToRefreshBox
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewmodel.compose.viewModel
import coil3.compose.AsyncImage
import com.rutger.fastify.container
import com.rutger.fastify.data.ArtistPageData
import com.rutger.fastify.data.Collection
import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.ui.LocalNavigator

/** Popular tracks shown at first, and how many more each "Show more" adds. */
private const val POPULAR_STEP = 5

private val streamsFormat: NumberFormat = NumberFormat.getIntegerInstance()

/** "1.7B": leaves room for the title in track rows. */
private val playcountFormat = CompactDecimalFormat.getInstance(Locale.US, CompactDecimalFormat.CompactStyle.SHORT)

@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun ArtistScreen(artistId: String) {
    val c = LocalContext.current.container
    val nav = LocalNavigator.current
    val vm = viewModel(key = "artist_$artistId") { ArtistViewModel(c.library, artistId) }
    val state by vm.state.collectAsStateWithLifecycle()
    val playerState by c.player.state.collectAsStateWithLifecycle()
    val shuffleOn by c.shuffle.on.collectAsStateWithLifecycle()
    var menu by remember { mutableStateOf<TrackMenu?>(null) }
    var popularShown by remember { mutableIntStateOf(POPULAR_STEP) }
    val artist = state.data
    val followed by vm.followed.collectAsStateWithLifecycle()
    val followError by vm.followError.collectAsStateWithLifecycle()
    val liked by vm.liked.collectAsStateWithLifecycle()
    LaunchedEffect(artistId, artist != null, artist?.headerImageUrl, artist?.imageUrl) {
        if (artist != null) {
            val source = when {
                artist.headerImageUrl != null -> "headerImage ${artist.headerImageUrl}"
                artist.imageUrl != null -> "avatar ${artist.imageUrl}"
                else -> "none"
            }
            AppLog.d("Artist", "header $artistId: $source, ${artist.gallery.size} gallery photos, refreshing=${state.refreshing}")
        }
    }

    PullToRefreshBox(isRefreshing = state.refreshing && artist != null, onRefresh = vm::refresh, modifier = Modifier.fillMaxSize()) {
        LazyColumn(Modifier.fillMaxSize(), contentPadding = PaddingValues(bottom = 24.dp)) {
            item {
                // Header: wide banner (else the square avatar) with the name over a dark gradient, like Spotify.
                Box(Modifier.fillMaxWidth().aspectRatio(1.25f)) {
                    val imageUrl = artist?.headerImageUrl ?: artist?.imageUrl
                    Box(Modifier.fillMaxSize().background(MaterialTheme.colorScheme.surfaceVariant))
                    if (imageUrl != null) {
                        AsyncImage(
                            imageUrl, null, contentScale = ContentScale.Crop, modifier = Modifier.fillMaxSize(),
                            onError = { AppLog.w("Artist", "header image $imageUrl for $artistId failed: ${it.result.throwable}") },
                        )
                    }
                    Box(Modifier.fillMaxSize().background(Brush.verticalGradient(listOf(Color.Transparent, Color.Black.copy(alpha = 0.75f)))))
                    IconButton(
                        onClick = { nav.back() },
                        modifier = Modifier.padding(4.dp),
                        colors = IconButtonDefaults.iconButtonColors(containerColor = Color.Black.copy(alpha = 0.4f), contentColor = Color.White),
                    ) { Icon(Icons.AutoMirrored.Filled.ArrowBack, "Back") }
                    Text(
                        artist?.name.orEmpty(),
                        style = MaterialTheme.typography.displaySmall,
                        fontWeight = FontWeight.Bold,
                        color = Color.White,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier.align(Alignment.BottomStart).padding(16.dp),
                    )
                }
            }
            state.error?.let { err ->
                item { ErrorCard(if (artist == null) "Couldn't load artist" else "Refresh failed, showing cached artist", err, onRetry = vm::refresh) }
            }
            if (artist == null) {
                if (state.refreshing) item { Box(Modifier.fillMaxWidth().padding(32.dp), Alignment.Center) { CircularProgressIndicator() } }
                return@LazyColumn
            }
            followError?.let { (title, err) -> item { ErrorCard(title, err, onRetry = vm::toggleFollow) } }
            val top = artist.topTracks
            item {
                Row(
                    Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    FollowButton(followed, onClick = vm::toggleFollow)
                    Spacer(Modifier.weight(1f))
                    IconButton(onClick = { c.player.toggleShuffle("spotify:artist:$artistId") }) {
                        Icon(Icons.Default.Shuffle, "Shuffle", tint = if (c.player.shuffleOf("spotify:artist:$artistId", playerState, shuffleOn)) Green else MaterialTheme.colorScheme.onSurface)
                    }
                    FilledIconButton(onClick = { if (top.isNotEmpty()) c.player.play(top, contextUri = "spotify:artist:$artistId", contextTitle = artist.name) }, modifier = Modifier.size(56.dp)) {
                        Icon(Icons.Default.PlayArrow, "Play", modifier = Modifier.size(32.dp))
                    }
                }
            }
            // This artist's tracks in Liked Songs (own + features); hidden when none or not loaded.
            val likedCount = liked?.size ?: 0
            if (likedCount > 0) {
                item(key = "liked") {
                    val songs = if (likedCount == 1) "1 song" else "$likedCount songs"
                    val entry = Collection.artistLiked(artistId, artist.name)
                    CollectionRow(entry.copy(subtitle = "You've liked $songs • By ${artist.name}")) { nav.openCollection(entry) }
                }
            }
            if (top.isNotEmpty()) {
                item { SectionHeader("Popular") }
                val shown = top.take(popularShown)
                itemsIndexed(shown, key = { _, t -> "top" + t.id }) { i, t ->
                    TrackRow(
                        t, playing = playerState.current?.id == t.id, onClick = { c.player.play(top, i, contextUri = "spotify:artist:$artistId", contextTitle = artist.name) },
                        onMore = { menu = TrackMenu(t) }, onEditPlaylists = { menu = TrackMenu(t, editPlaylist = true) }, number = i + 1,
                        trailing = artist.playcounts[t.id]?.let { playcountFormat.format(it) },
                        modifier = Modifier.animateItem(fast(), fast(), fast()),
                        onSwipeQueue = { c.player.addToQueue(t) },
                    )
                }
                if (top.size > POPULAR_STEP) {
                    // Left-aligned: "Show less" first, "Show more" (5 at a time) right next to it.
                    item(key = "popular_more") {
                        Row(Modifier.fillMaxWidth().animateItem(fast(), fast(), fast()).padding(horizontal = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                            if (popularShown > POPULAR_STEP) {
                                TextButton(onClick = { popularShown = POPULAR_STEP }) { Text("Show less") }
                            }
                            if (popularShown < top.size) {
                                TextButton(onClick = { popularShown = (popularShown + POPULAR_STEP).coerceAtMost(top.size) }) { Text("Show more") }
                            }
                        }
                    }
                }
            }
            item { AlbumShelf("Albums", artist.albums, nav::openCollection) }
            item { AlbumShelf("Singles and EPs", artist.singles, nav::openCollection) }
            item { AlbumShelf("Compilations", artist.compilations, nav::openCollection) }
            item { AlbumShelf("Appears on", artist.appearsOn, nav::openCollection) }
            item { ArtistShelf("Fans also like", artist.related) { nav.openArtist(it.id) } }
            if (artist.gallery.isNotEmpty() || artist.biography != null || artist.monthlyListeners != null || artist.followers != null || artist.topCities.isNotEmpty()) {
                item { AboutSection(artist) }
            }
        }
    }

    menu?.let { TrackMenuSheet(it, onDismiss = { menu = null }) }
}

@Composable
private fun GalleryPhoto(artist: ArtistPageData, url: String, modifier: Modifier) = AsyncImage(
    url, null, contentScale = ContentScale.Crop,
    modifier = modifier.background(MaterialTheme.colorScheme.surfaceVariant),
    onError = { AppLog.w("Artist", "gallery photo $url for ${artist.id} failed: ${it.result.throwable}") },
)

/** Like the official app's About: gallery photo(s), listener stats, bio (tap to expand), where people listen. */
@Composable
private fun AboutSection(artist: ArtistPageData) = Column {
    SectionHeader("About")
    val photo = Modifier.aspectRatio(1.25f).clip(RoundedCornerShape(8.dp))
    when (artist.gallery.size) {
        0 -> {}
        1 -> GalleryPhoto(artist, artist.gallery.single(), Modifier.padding(horizontal = 16.dp).fillMaxWidth().then(photo))
        // Several: swipeable row, next photo peeking in.
        else -> LazyRow(contentPadding = PaddingValues(horizontal = 16.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            items(artist.gallery) { url -> GalleryPhoto(artist, url, Modifier.fillParentMaxWidth(0.85f).then(photo)) }
        }
    }
    if (artist.gallery.isNotEmpty()) Spacer(Modifier.size(12.dp))
    val stats = listOfNotNull(
        artist.monthlyListeners?.let { "${streamsFormat.format(it)} monthly listeners" },
        artist.followers?.let { "${streamsFormat.format(it)} followers" },
    )
    if (stats.isNotEmpty()) {
        Text(
            stats.joinToString(" · "),
            style = MaterialTheme.typography.titleSmall,
            modifier = Modifier.padding(horizontal = 16.dp),
        )
        Spacer(Modifier.size(8.dp))
    }
    artist.biography?.let { bio ->
        var expanded by remember { mutableStateOf(false) }
        val text = remember(bio) { Html.fromHtml(bio, Html.FROM_HTML_MODE_COMPACT).toString().trim() }
        Text(
            text,
            style = MaterialTheme.typography.bodyMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            maxLines = if (expanded) Int.MAX_VALUE else 4,
            overflow = TextOverflow.Ellipsis,
            modifier = Modifier.fillMaxWidth().animateContentSize(fast()).clickable { expanded = !expanded }.padding(horizontal = 16.dp),
        )
        Spacer(Modifier.size(8.dp))
    }
    if (artist.topCities.isNotEmpty()) SectionHeader("Where people listen")
    artist.topCities.forEach { c ->
        Row(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            Text(
                if (c.country.isEmpty()) c.city else "${c.city}, ${c.country}",
                style = MaterialTheme.typography.bodyMedium,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                modifier = Modifier.weight(1f),
            )
            Text(
                "${streamsFormat.format(c.listeners)} listeners",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
    Spacer(Modifier.size(8.dp))
}

/** Outlined "Follow", filled "Following" with a check; disabled while the state is unknown. */
@Composable
private fun FollowButton(followed: Boolean?, onClick: () -> Unit) {
    val padding = PaddingValues(horizontal = 16.dp)
    if (followed == true) {
        Button(onClick = onClick, contentPadding = padding) {
            Icon(Icons.Default.Check, null, modifier = Modifier.size(18.dp))
            Spacer(Modifier.width(6.dp))
            Text("Following")
        }
    } else {
        OutlinedButton(onClick = onClick, enabled = followed != null, contentPadding = padding) { Text("Follow") }
    }
}

package com.rutger.fastify.ui.screens

import androidx.compose.animation.core.Animatable
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.gestures.Orientation
import androidx.compose.foundation.gestures.draggable
import androidx.compose.foundation.gestures.rememberDraggableState
import androidx.compose.foundation.gestures.scrollBy
import androidx.compose.material.icons.automirrored.filled.PlaylistAdd
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.compose.ui.platform.LocalContext
import com.rutger.fastify.container
import com.rutger.fastify.diag.AppLog
import kotlinx.coroutines.CancellationException
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.hapticfeedback.HapticFeedbackType
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalHapticFeedback
import androidx.compose.ui.unit.IntOffset
import com.rutger.fastify.ui.fast
import kotlin.math.roundToInt
import kotlinx.coroutines.launch
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.AddCircleOutline
import androidx.compose.material.icons.filled.CheckCircle
import androidx.compose.material.icons.filled.Favorite
import androidx.compose.material.icons.filled.DragHandle
import androidx.compose.material.icons.filled.MoreVert
import androidx.compose.material.icons.filled.MusicNote
import androidx.compose.material.icons.filled.Person
import androidx.compose.material.icons.filled.RemoveCircleOutline
import androidx.compose.material.icons.filled.Search
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.ui.graphics.Brush
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import coil3.compose.AsyncImage
import com.rutger.fastify.data.ArtistItem
import com.rutger.fastify.data.Collection
import com.rutger.fastify.data.CollectionKind
import com.rutger.fastify.data.Track
import com.rutger.fastify.ui.theme.Green

@Composable
fun Artwork(url: String?, size: Dp, modifier: Modifier = Modifier, liked: Boolean = false, corner: Dp = 4.dp) {
    val shape = RoundedCornerShape(corner)
    when {
        liked -> Box(
            modifier.size(size).clip(shape)
                .background(Brush.linearGradient(listOf(Color(0xFF4A2FBD), Color(0xFF8FA3E8)))),
            contentAlignment = Alignment.Center,
        ) { Icon(Icons.Default.Favorite, null, tint = Color.White, modifier = Modifier.size(size / 2.5f)) }

        url == null -> Box(
            modifier.size(size).clip(shape).background(MaterialTheme.colorScheme.surfaceVariant),
            contentAlignment = Alignment.Center,
        ) { Icon(Icons.Default.MusicNote, null, tint = MaterialTheme.colorScheme.onSurfaceVariant) }

        else -> AsyncImage(
            model = url,
            contentDescription = null,
            contentScale = ContentScale.Crop,
            modifier = modifier.size(size).clip(shape).background(MaterialTheme.colorScheme.surfaceVariant),
        )
    }
}

@Composable
fun TrackRow(
    track: Track,
    playing: Boolean,
    onClick: () -> Unit,
    modifier: Modifier = Modifier,
    onMore: (() -> Unit)? = null,
    /** Shows the [LikeButton]; called when its check is tapped (open "Edit playlist"). */
    onEditPlaylists: (() -> Unit)? = null,
    number: Int? = null,
    /** Second line instead of the artists. */
    subtitle: String? = null,
    /** Short text right-aligned next to the more button (e.g. play count on artist pages). */
    trailing: String? = null,
    /** Swipe left-to-right adds the track to the queue. */
    onSwipeQueue: (() -> Unit)? = null,
    /** Swipe right-to-left removes the row (play queue); the row slides out instead of back. */
    onSwipeRemove: (() -> Unit)? = null,
    /** Hand-queued (shown in the queue sheet). */
    queued: Boolean = false,
    /** Tapping the playing track opens the full-screen player instead of restarting it. */
    openPlayerIfPlaying: Boolean = true,
    /** Who queued it in a Jam (queue sheet), shown as a third line. */
    addedBy: com.rutger.fastify.playback.QueueAdder? = null,
    /** Shows a drag handle; takes its gesture ([DragReorder.handle]). */
    dragHandle: Modifier? = null,
) {
    val nav = com.rutger.fastify.ui.LocalNavigator.current
    val onClick: () -> Unit = if (playing && openPlayerIfPlaying) { { nav.openPlayer() } } else onClick
    if (onSwipeQueue == null && onSwipeRemove == null) {
        TrackRowContent(track, playing, onClick, modifier, onMore, onEditPlaylists, number, subtitle, trailing, queued, addedBy, dragHandle)
        return
    }
    val scope = rememberCoroutineScope()
    val haptics = LocalHapticFeedback.current
    val offset = remember { Animatable(0f) }
    var width by remember { mutableIntStateOf(1) }
    val threshold = width * 0.3f
    val min = if (onSwipeRemove != null) -width * 0.6f else 0f
    val max = if (onSwipeQueue != null) width * 0.6f else 0f
    Box(modifier.fillMaxWidth().onSizeChanged { width = it.width.coerceAtLeast(1) }) {
        val armed = kotlin.math.abs(offset.value) >= threshold
        val iconSize by androidx.compose.animation.core.animateDpAsState(if (armed) 36.dp else 24.dp, fast(), label = "swipeIcon")
        if (offset.value > 0f) {
            Box(
                Modifier.matchParentSize().background(Green)
                    .padding(start = 24.dp),
                contentAlignment = Alignment.CenterStart,
            ) { Icon(Icons.AutoMirrored.Filled.PlaylistAdd, "Add to queue", tint = Color.Black,
                modifier = Modifier.size(iconSize)) }
        } else if (offset.value < 0f) {
            Box(
                Modifier.matchParentSize().background(MaterialTheme.colorScheme.error)
                    .padding(end = 24.dp),
                contentAlignment = Alignment.CenterEnd,
            ) { Icon(Icons.Default.RemoveCircleOutline, "Remove from queue", tint = MaterialTheme.colorScheme.onError,
                modifier = Modifier.size(iconSize)) }
        }
        TrackRowContent(
            track, playing, onClick,
            Modifier.offset { IntOffset(offset.value.roundToInt(), 0) }
                .background(MaterialTheme.colorScheme.background)
                .draggable(
                    orientation = Orientation.Horizontal,
                    state = rememberDraggableState { d -> scope.launch { offset.snapTo((offset.value + d).coerceIn(min, max)) } },
                    // Release runs in our own scope, queued after the drag's pending snapTo calls: in
                    // draggable's scope a late snapTo could cancel the spring-back and leave the row stuck.
                    onDragStopped = {
                        scope.launch {
                            val x = offset.value
                            when {
                                x >= threshold && onSwipeQueue != null -> {
                                    haptics.performHapticFeedback(HapticFeedbackType.Confirm)
                                    onSwipeQueue()
                                    offset.animateTo(0f, fast())
                                }
                                x <= -threshold && onSwipeRemove != null -> {
                                    haptics.performHapticFeedback(HapticFeedbackType.Confirm)
                                    offset.animateTo(-width.toFloat(), fast())
                                    onSwipeRemove()
                                    // Normally the row leaves the list now; if it didn't, bring it back.
                                    kotlinx.coroutines.delay(1000)
                                    offset.animateTo(0f, fast())
                                }
                                else -> offset.animateTo(0f, fast())
                            }
                        }
                    },
                ),
            onMore, onEditPlaylists, number, subtitle, trailing, queued, addedBy, dragHandle,
        )
    }
}

@Composable
private fun TrackRowContent(
    track: Track,
    playing: Boolean,
    onClick: () -> Unit,
    modifier: Modifier,
    onMore: (() -> Unit)?,
    onEditPlaylists: (() -> Unit)?,
    number: Int?,
    subtitle: String?,
    trailing: String?,
    queued: Boolean,
    addedBy: com.rutger.fastify.playback.QueueAdder?,
    dragHandle: Modifier?,
) {
    Row(
        modifier.fillMaxWidth().clickable(onClick = onClick)
            .padding(start = 16.dp, end = if (onMore != null) 0.dp else 16.dp, top = 6.dp, bottom = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (number != null) {
            Text("$number", style = MaterialTheme.typography.bodyLarge, color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.width(28.dp))
        }
        Artwork(track.imageUrl, 48.dp)
        Spacer(Modifier.width(12.dp))
        Column(Modifier.weight(1f)) {
            Text(
                track.title,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                color = if (playing) Green else MaterialTheme.colorScheme.onSurface,
                style = MaterialTheme.typography.bodyLarge,
            )
            Row(verticalAlignment = Alignment.CenterVertically) {
                if (queued) {
                    Icon(Icons.AutoMirrored.Filled.PlaylistAdd, "Queued by you", tint = Green, modifier = Modifier.size(16.dp).padding(end = 2.dp))
                }
                Text(
                    subtitle ?: track.artists,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    style = MaterialTheme.typography.bodyMedium,
                )
            }
            if (addedBy != null) {
                Row(verticalAlignment = Alignment.CenterVertically, modifier = Modifier.padding(top = 2.dp)) {
                    if (addedBy.imageUrl != null) {
                        AsyncImage(addedBy.imageUrl, null, Modifier.size(14.dp).clip(CircleShape))
                    } else {
                        Icon(Icons.Default.Person, null, tint = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.size(14.dp))
                    }
                    Spacer(Modifier.width(4.dp))
                    Text(
                        "Added by ${addedBy.name}",
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        style = MaterialTheme.typography.labelSmall,
                    )
                }
            }
        }
        if (trailing != null) {
            Text(
                trailing,
                maxLines = 1,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                style = MaterialTheme.typography.bodyMedium,
                modifier = Modifier.padding(start = 8.dp),
            )
        }
        if (onEditPlaylists != null) LikeButton(track, "track row", onEditPlaylists)
        if (onMore != null) {
            IconButton(onClick = onMore) {
                Icon(Icons.Default.MoreVert, "More options", tint = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
        if (dragHandle != null) {
            Box(dragHandle.size(width = 44.dp, height = 48.dp), contentAlignment = Alignment.CenterStart) {
                Icon(Icons.Default.DragHandle, "Reorder", tint = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
    }
}

/**
 * Outlined + adds [track] to Liked Songs; once liked it is a green check and tapping calls [onEdit].
 * The caller owns the sheet: un-liking there can remove this row from its list. Unknown state = [onEdit] too.
 */
@Composable
fun LikeButton(track: Track, source: String, onEdit: () -> Unit) {
    val context = LocalContext.current
    val c = context.container
    val likedIds by c.library.likedIds.collectAsStateWithLifecycle()
    val liked = likedIds?.contains(track.id)
    IconButton(modifier = Modifier.size(40.dp), onClick = {
        AppLog.d("Library", "$source like button: track=${track.id} liked=$liked")
        if (liked == false) c.like(context, track, source) else onEdit()
    }) {
        Icon(
            if (liked == true) Icons.Default.CheckCircle else Icons.Default.AddCircleOutline,
            when (liked) {
                true -> "In Liked Songs, edit playlists"
                false -> "Add to Liked Songs"
                null -> "Edit playlists"
            },
            tint = if (liked == true) Green else MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

/**
 * 2x2 cover urls for playlist [c]: cached ones on the first frame, otherwise fetched while this
 * composable is on screen (off-screen rows don't queue, so visible playlists go first).
 */
@Composable
fun rememberPlaylistArtwork(c: Collection): List<String?>? {
    val library = LocalContext.current.container.library
    val live by library.playlistArtwork.collectAsStateWithLifecycle()
    val cached = remember(c.id) { library.cachedPlaylistArtwork(c) }
    val images = live[c.id] ?: cached
    LaunchedEffect(c.id) {
        if (images != null) return@LaunchedEffect
        try {
            library.loadPlaylistArtwork(c)
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            AppLog.w("Library", "playlist cover ${c.id} failed: ${e.message}", repeated = true)
        }
    }
    return images
}

@Composable
fun PlaylistArtwork(images: List<String?>, size: Dp, fallback: String?) {
    if (images.isEmpty()) {
        Artwork(fallback, size)
        return
    }
    if (images.size == 1) {
        Artwork(images.first() ?: fallback, size)
        return
    }
    val shape = RoundedCornerShape(4.dp)
    Box(Modifier.size(size).clip(shape).background(MaterialTheme.colorScheme.surfaceVariant)) {
        images.take(4).forEachIndexed { index, url ->
            if (url != null) {
                val alignment = when (index) {
                    0 -> Alignment.TopStart
                    1 -> Alignment.TopEnd
                    2 -> Alignment.BottomStart
                    else -> Alignment.BottomEnd
                }
                AsyncImage(
                    model = url,
                    contentDescription = null,
                    contentScale = ContentScale.Crop,
                    modifier = Modifier.fillMaxSize(0.5f).align(alignment).clip(RoundedCornerShape(2.dp)),
                )
            }
        }
        if (images.all { it == null }) {
            Icon(Icons.Default.MusicNote, null, tint = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.size(size / 2).align(Alignment.Center))
        }
    }
}

@Composable
fun CollectionRow(
    c: Collection,
    /** Own playlists: 2x2 cover mosaic from their first tracks instead of Spotify's image. */
    mosaic: Boolean = false,
    trailing: (@Composable () -> Unit)? = null,
    onClick: () -> Unit,
) {
    Row(
        Modifier.fillMaxWidth().clickable(onClick = onClick).padding(horizontal = 16.dp, vertical = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        if (mosaic && c.kind == CollectionKind.PLAYLIST) {
            PlaylistArtwork(rememberPlaylistArtwork(c).orEmpty(), 56.dp, c.imageUrl)
        } else {
            Artwork(c.imageUrl, 56.dp, liked = c.kind == CollectionKind.LIKED || c.kind == CollectionKind.ARTIST_LIKED)
        }
        Column(Modifier.weight(1f)) {
            Text(c.title, maxLines = 1, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.bodyLarge)
            if (c.subtitle.isNotEmpty()) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        c.subtitle,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                        style = MaterialTheme.typography.bodyMedium,
                    )
                }
            }
        }
        trailing?.invoke()
    }
}

/** Square cover with title + subtitle, for horizontal shelves (releases, top songs, albums). */
@Composable
fun AlbumCard(title: String, subtitle: String, imageUrl: String?, onClick: () -> Unit) {
    Column(Modifier.width(144.dp).padding(end = 12.dp).clickable(onClick = onClick)) {
        Artwork(imageUrl, 132.dp)
        Spacer(Modifier.height(6.dp))
        Text(title, maxLines = 1, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.bodyMedium,
            fontWeight = FontWeight.Medium)
        Text(subtitle, maxLines = 2, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

@Composable
fun AlbumShelf(title: String, albums: List<Collection>, onOpen: (Collection) -> Unit, onTitleClick: (() -> Unit)? = null) {
    if (albums.isEmpty()) return
    SectionHeader(title, onClick = onTitleClick)
    LazyRow(contentPadding = PaddingValues(horizontal = 16.dp)) {
        items(albums, key = { it.id }) { a -> AlbumCard(a.title, a.subtitle, a.imageUrl, onClick = { onOpen(a) }) }
    }
}

/** Round artist avatar with the name under it; tap opens the artist page. */
@Composable
fun ArtistCard(artist: ArtistItem, onClick: () -> Unit) {
    Column(
        Modifier.width(124.dp).padding(end = 12.dp).clickable(onClick = onClick),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        val avatar = Modifier.size(112.dp).clip(CircleShape).background(MaterialTheme.colorScheme.surfaceVariant)
        if (artist.imageUrl == null) {
            Box(avatar, contentAlignment = Alignment.Center) {
                Icon(Icons.Default.Person, null, tint = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.size(48.dp))
            }
        } else {
            AsyncImage(artist.imageUrl, null, contentScale = ContentScale.Crop, modifier = avatar)
        }
        Spacer(Modifier.height(6.dp))
        Text(artist.name, maxLines = 2, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.bodyMedium,
            fontWeight = FontWeight.Medium, textAlign = TextAlign.Center)
    }
}

@Composable
fun ArtistShelf(title: String, artists: List<ArtistItem>, onOpen: (ArtistItem) -> Unit) {
    if (artists.isEmpty()) return
    SectionHeader(title)
    LazyRow(contentPadding = PaddingValues(horizontal = 16.dp)) {
        items(artists, key = { it.id }) { a -> ArtistCard(a, onClick = { onOpen(a) }) }
    }
}

/** Compact filter field in a top bar. The height is a minimum: a fixed one clips the text at larger font sizes. */
@Composable
fun FindField(query: String, onQueryChange: (String) -> Unit, hint: String, modifier: Modifier = Modifier, trailing: @Composable () -> Unit) {
    val style = MaterialTheme.typography.bodyMedium
    OutlinedTextField(
        value = query,
        onValueChange = onQueryChange,
        placeholder = { Text(hint, style = style, maxLines = 1, overflow = TextOverflow.Ellipsis) },
        leadingIcon = { Icon(Icons.Default.Search, null) },
        trailingIcon = trailing,
        singleLine = true,
        shape = RoundedCornerShape(8.dp),
        textStyle = style,
        modifier = modifier.heightIn(min = 52.dp),
    )
}

@Composable
fun SectionHeader(text: String, onClick: (() -> Unit)? = null) {
    Row(
        Modifier.fillMaxWidth()
            .then(if (onClick != null) Modifier.clickable(onClick = onClick) else Modifier)
            .padding(start = 16.dp, end = 16.dp, top = 20.dp, bottom = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(text, style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.Bold, modifier = Modifier.weight(1f))
        if (onClick != null) {
            Text("Show all", style = MaterialTheme.typography.labelLarge, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

fun formatTime(ms: Long): String {
    val s = (ms / 1000).coerceAtLeast(0)
    return "%d:%02d".format(s / 60, s % 60)
}

/** Scrolls item [index] to the middle of the viewport (or as close as the list ends allow). */
suspend fun androidx.compose.foundation.lazy.LazyListState.centerItem(index: Int) {
    scrollToItem(index)
    val info = layoutInfo
    val item = info.visibleItemsInfo.firstOrNull { it.index == index } ?: return
    val viewportCenter = (info.viewportStartOffset + info.viewportEndOffset) / 2
    scrollBy((item.offset + item.size / 2 - viewportCenter).toFloat())
}

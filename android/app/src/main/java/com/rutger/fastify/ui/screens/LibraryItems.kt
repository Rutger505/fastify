package com.rutger.fastify.ui.screens

import android.content.Context
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.PlayArrow
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import com.rutger.fastify.AppContainer
import com.rutger.fastify.data.Collection
import com.rutger.fastify.data.CollectionKind
import com.rutger.fastify.data.Track
import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.playback.PlayerUiState
import com.rutger.fastify.ui.Navigator
import com.rutger.fastify.ui.theme.Green
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.last
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** Playlist/album row on Home and in "Playlists & albums": own playlists get the 2x2 mosaic, Spotify's keep their cover. */
@Composable
fun LibraryRow(c: Collection, trailing: (@Composable () -> Unit)? = null, onClick: () -> Unit) {
    CollectionRow(c, mosaic = c.kind == CollectionKind.PLAYLIST && c.owner != "spotify", trailing = trailing, onClick = onClick)
}

/** Round accent play button (top recently played row on Home). */
@Composable
fun PlayCircle(onClick: () -> Unit) {
    Box(
        Modifier.size(40.dp).clip(CircleShape).background(Green).clickable(onClick = onClick),
        contentAlignment = Alignment.Center,
    ) { Icon(Icons.Default.PlayArrow, "Play", tint = Color.Black) }
}

/**
 * Plays [col] from its start (its own shuffle mode), from the cached track list or fetched first.
 * Already the loaded context: opens the player instead. Failures show as a toast with the error.
 */
fun playCollection(c: AppContainer, context: Context, nav: Navigator, s: PlayerUiState, col: Collection, source: String) {
    val uri = col.contextUri(c.username.value)
    if (uri != null && s.contextUri == uri && s.current != null) {
        nav.openPlayer()
        return
    }
    c.scope.launch(Dispatchers.Main) {
        val tracks: List<Track> = try {
            withContext(Dispatchers.IO) {
                c.library.cachedTracks(col) ?: c.library.tracks(col).last().let { l ->
                    l.data ?: error(l.error ?: "no track list")
                }
            }
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            AppLog.w("Library", "play ${col.cacheKey} from $source: loading tracks failed: ${e.message}")
            context.toast("Couldn't load ${col.title}: ${e.message}")
            return@launch
        }
        if (tracks.isEmpty()) {
            AppLog.i("Library", "play ${col.cacheKey} from $source: no tracks, nothing to play")
            context.toast("${col.title} has no tracks")
            return@launch
        }
        AppLog.d("Library", "play ${col.cacheKey} from $source: ${tracks.size} tracks")
        c.player.play(tracks, contextUri = uri, contextTitle = col.title)
        c.contextHistory.record(col)
    }
}

/** New release card: cover with a NEW badge, title, "<artist> · Single". */
@Composable
fun ReleaseCard(a: Collection, onClick: () -> Unit) {
    Column(Modifier.width(144.dp).padding(end = 12.dp).clickable(onClick = onClick)) {
        Box {
            Artwork(a.imageUrl, 132.dp)
            Text(
                "NEW",
                color = Color.Black,
                style = MaterialTheme.typography.labelSmall,
                fontWeight = FontWeight.Bold,
                modifier = Modifier.align(Alignment.TopEnd).padding(6.dp)
                    .clip(RoundedCornerShape(50)).background(Green).padding(horizontal = 6.dp, vertical = 1.dp),
            )
        }
        Spacer(Modifier.height(6.dp))
        Text(a.title, maxLines = 1, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.bodyMedium, fontWeight = FontWeight.Medium)
        Text(a.subtitle, maxLines = 1, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

/** "Door Spotify samengesteld" card: Spotify's cover + title (up to 2 lines). */
@Composable
fun MadeForYouCard(p: Collection, onClick: () -> Unit) {
    Column(Modifier.width(144.dp).padding(end = 12.dp).clickable(onClick = onClick)) {
        Artwork(p.imageUrl, 132.dp)
        Spacer(Modifier.height(6.dp))
        Text(p.title, maxLines = 2, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.bodyMedium, fontWeight = FontWeight.Medium)
    }
}

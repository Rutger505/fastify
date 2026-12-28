package com.rutger.fastify.ui.screens

import androidx.compose.animation.animateContentSize
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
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
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material.icons.rounded.NewReleases
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.rutger.fastify.BuildConfig
import com.rutger.fastify.container
import com.rutger.fastify.ui.fast
import com.rutger.fastify.update.ReleaseNotes
import com.rutger.fastify.update.VersionNotes

/** Bullet list of release notes; with [collapsedMax], longer lists start collapsed behind "Show all". */
@Composable
fun NoteBullets(notes: List<String>, modifier: Modifier = Modifier, collapsedMax: Int? = null) {
    var expanded by rememberSaveable { mutableStateOf(false) }
    val collapsible = collapsedMax != null && notes.size > collapsedMax
    val shown = if (collapsible && !expanded) notes.take(collapsedMax) else notes
    Column(modifier.animateContentSize(fast()), verticalArrangement = Arrangement.spacedBy(2.dp)) {
        for (note in shown) {
            Row {
                Text("•", Modifier.padding(end = 8.dp), style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
                Text(note, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
        if (collapsible) {
            TextButton(onClick = { expanded = !expanded }, Modifier.height(32.dp), contentPadding = PaddingValues(horizontal = 8.dp)) {
                Text(if (expanded) "Show less" else "Show all ${notes.size}")
            }
        }
    }
}

/** Home, after an update: notes of every release since the last one seen, until dismissed. Tap opens the full changelog. */
@Composable
fun WhatsNewCard(releaseNotes: ReleaseNotes, onOpen: () -> Unit) {
    val state by releaseNotes.state.collectAsStateWithLifecycle()
    val unseen = state.unseen
    if (unseen.isEmpty()) return
    Surface(
        onClick = onOpen,
        modifier = Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 4.dp),
        shape = RoundedCornerShape(12.dp),
        color = MaterialTheme.colorScheme.surfaceContainerHigh,
        contentColor = MaterialTheme.colorScheme.onSurface,
    ) {
        Column(Modifier.padding(start = 14.dp, end = 4.dp, bottom = 10.dp)) {
            Row(Modifier.height(48.dp), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                Icon(Icons.Rounded.NewReleases, null, Modifier.size(20.dp), tint = MaterialTheme.colorScheme.primary)
                Text("What's new in v${ReleaseNotes.CURRENT}", Modifier.weight(1f), style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold)
                IconButton(onClick = releaseNotes::dismiss) { Icon(Icons.Rounded.Close, "Dismiss") }
            }
            val notes = if (unseen.size == 1) unseen.single().notes
            else unseen.flatMap { v -> v.notes.map { "$it (v${v.versionCode})" } }
            NoteBullets(notes, Modifier.padding(end = 10.dp), collapsedMax = 5)
        }
    }
}

/** Settings → About: version + every bundled release's notes, newest first. */
@Composable
fun AboutScreen(onBack: () -> Unit) {
    val c = LocalContext.current.container
    val state by c.releaseNotes.state.collectAsStateWithLifecycle()
    Column(Modifier.fillMaxSize()) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            IconButton(onClick = onBack, modifier = Modifier.padding(4.dp)) { Icon(Icons.AutoMirrored.Filled.ArrowBack, "Back") }
            Text("About", style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.Bold, modifier = Modifier.weight(1f))
        }
        LazyColumn(Modifier.fillMaxSize(), contentPadding = PaddingValues(bottom = 16.dp)) {
            item(key = "version") {
                Text(
                    "Fastify ${BuildConfig.VERSION_NAME}",
                    Modifier.padding(horizontal = 16.dp, vertical = 4.dp),
                    style = MaterialTheme.typography.bodyLarge,
                )
            }
            state.error?.let { err -> item(key = "error") { ErrorCard("Couldn't load release notes", err) } }
            val versions = state.versions
            if (versions != null && versions.isEmpty() && state.error == null) {
                item(key = "empty") {
                    Text("No release notes in this build", Modifier.padding(16.dp), color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
            items(versions.orEmpty(), key = { it.versionCode }) { VersionEntry(it) }
        }
    }
}

@Composable
private fun VersionEntry(v: VersionNotes) {
    val current = v.versionCode == ReleaseNotes.CURRENT
    Row(
        Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, top = 16.dp, bottom = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Text("v${v.versionCode}", style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.Bold)
        if (current) Text("Current", style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.primary)
    }
    if (v.notes.isEmpty()) {
        Text("No notes", Modifier.padding(horizontal = 16.dp), style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
    } else {
        NoteBullets(v.notes, Modifier.padding(horizontal = 16.dp))
    }
}

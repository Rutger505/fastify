package com.rutger.fastify.ui.screens

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Groups
import androidx.compose.material3.Card
import androidx.compose.material3.CardDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.rutger.fastify.container
import com.rutger.fastify.core.JamJoinRequest
import com.rutger.fastify.core.NearbyJam
import com.rutger.fastify.ui.fast
import com.rutger.fastify.ui.theme.Green

/**
 * App-wide banners at the top: "Join X's Jam?" for a newly found nearby Jam (guest) and
 * "X wants to join your Jam" (host approval). Hidden while the Jam sheet is open.
 */
@Composable
fun BoxScope.JamBanners() {
    val c = LocalContext.current.container
    val nudge by c.nearbyJams.nudge.collectAsStateWithLifecycle()
    val request by c.jamHost.banner.collectAsStateWithLifecycle()
    val sheet by c.jam.sheet.collectAsStateWithLifecycle()
    val jam by c.jam.state.collectAsStateWithLifecycle()
    val shownNudge = nudge.takeIf { !sheet && jam.jam == null && jam.waitingFor == null }
    val shownRequest = request.takeIf { !sheet }
    val modifier = Modifier.align(Alignment.TopCenter).statusBarsPadding().padding(horizontal = 12.dp, vertical = 8.dp)
    // Keep the last content while sliding out.
    val lastNudge = remember { arrayOfNulls<NearbyJam>(1) }.also { if (shownNudge != null) it[0] = shownNudge }
    val lastRequest = remember { arrayOfNulls<JamJoinRequest>(1) }.also { if (shownRequest != null) it[0] = shownRequest }
    AnimatedVisibility(
        visible = shownRequest != null,
        modifier = modifier,
        enter = slideInVertically(fast()) { -it } + fadeIn(fast()),
        exit = slideOutVertically(fast()) { -it } + fadeOut(fast()),
    ) {
        val r = lastRequest[0] ?: return@AnimatedVisibility
        Banner("${r.username} wants to join your Jam", null) {
            TextButton(onClick = c.jamHost::dismissBanner) { Text("Later") }
            TextButton(onClick = { c.jamHost.reject(r.username) }) { Text("Reject", color = MaterialTheme.colorScheme.error) }
            TextButton(onClick = { c.jamHost.accept(r.username) }) { Text("Accept") }
        }
    }
    AnimatedVisibility(
        visible = shownRequest == null && shownNudge != null,
        modifier = modifier,
        enter = slideInVertically(fast()) { -it } + fadeIn(fast()),
        exit = slideOutVertically(fast()) { -it } + fadeOut(fast()),
    ) {
        val j = lastNudge[0] ?: return@AnimatedVisibility
        Banner("Join ${j.hostName}'s Jam?", nearbyDetail(j)) {
            TextButton(onClick = { c.nearbyJams.dismissNudge(j.joinToken) }) { Text("Not now") }
            // Opens the join confirm (play on their speaker / listen here, host approval).
            TextButton(onClick = { c.nearbyJams.clearNudge(); c.jam.openNearby(j) }) { Text("Join") }
        }
    }
}

@Composable
private fun Banner(title: String, detail: String?, actions: @Composable () -> Unit) {
    Card(
        Modifier.fillMaxWidth(),
        colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerHigh),
        elevation = CardDefaults.cardElevation(defaultElevation = 6.dp),
    ) {
        Row(Modifier.fillMaxWidth().padding(start = 16.dp, top = 12.dp, end = 16.dp), verticalAlignment = Alignment.CenterVertically) {
            Icon(Icons.Default.Groups, null, tint = Green)
            Column(Modifier.weight(1f).padding(start = 12.dp)) {
                Text(title, fontWeight = FontWeight.SemiBold, maxLines = 1, overflow = TextOverflow.Ellipsis)
                detail?.takeIf { it.isNotBlank() }?.let {
                    Text(it, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant, maxLines = 2, overflow = TextOverflow.Ellipsis)
                }
            }
        }
        Row(Modifier.fillMaxWidth().padding(horizontal = 8.dp), horizontalArrangement = Arrangement.End) { actions() }
    }
}

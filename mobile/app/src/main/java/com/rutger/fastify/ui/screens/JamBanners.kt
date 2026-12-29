package com.rutger.fastify.ui.screens

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.core.animate
import androidx.compose.animation.fadeIn
import androidx.compose.animation.fadeOut
import androidx.compose.animation.slideInVertically
import androidx.compose.animation.slideOutVertically
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.detectDragGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxScope
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.Groups
import androidx.compose.material3.Button
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.BiasAlignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.lerp
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.util.VelocityTracker
import androidx.compose.ui.input.pointer.util.addPointerInputChange
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.rutger.fastify.container
import com.rutger.fastify.core.JamJoinRequest
import com.rutger.fastify.core.NearbyJam
import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.ui.fast
import com.rutger.fastify.ui.theme.Green
import kotlin.math.abs
import kotlin.math.sign
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch

/**
 * App-wide banners just above the mini player (over the cover in the player): "Join X's Jam?" for a newly found nearby Jam (guest)
 * and "X wants to join your Jam" (host approval). Swipe away or X = not now. Hidden while the Jam
 * sheet is open.
 */
@Composable
fun BoxScope.JamBanners(fullScreen: Boolean) {
    val c = LocalContext.current.container
    val nudge by c.nearbyJams.nudge.collectAsStateWithLifecycle()
    val request by c.jamHost.banner.collectAsStateWithLifecycle()
    val sheet by c.jam.sheet.collectAsStateWithLifecycle()
    val jam by c.jam.state.collectAsStateWithLifecycle()
    val shownNudge = nudge.takeIf { !sheet && jam.jam == null && jam.waitingFor == null }
    val shownRequest = request.takeIf { !sheet }
    val modifier = Modifier.align(if (fullScreen) OVER_COVER else Alignment.BottomCenter).padding(BANNER_MARGIN)
    // Keep the last content while sliding out.
    val lastNudge = remember { arrayOfNulls<NearbyJam>(1) }.also { if (shownNudge != null) it[0] = shownNudge }
    val lastRequest = remember { arrayOfNulls<JamJoinRequest>(1) }.also { if (shownRequest != null) it[0] = shownRequest }
    AnimatedVisibility(
        visible = shownRequest != null,
        modifier = modifier,
        enter = slideInVertically(fast()) { it } + fadeIn(fast()),
        exit = slideOutVertically(fast()) { it } + fadeOut(fast()),
    ) {
        val r = lastRequest[0] ?: return@AnimatedVisibility
        key(r.username) {
            Banner(r.username, "Wants to join your Jam", onDismiss = c.jamHost::dismissBanner) {
                Row(Modifier.fillMaxWidth().padding(end = 12.dp, bottom = 12.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    OutlinedButton(onClick = { c.jamHost.reject(r.username) }, Modifier.weight(1f)) { Text("Reject") }
                    Button(onClick = { c.jamHost.accept(r.username) }, Modifier.weight(1f)) { Text("Accept") }
                }
            }
        }
    }
    AnimatedVisibility(
        visible = shownRequest == null && shownNudge != null,
        modifier = modifier,
        enter = slideInVertically(fast()) { it } + fadeIn(fast()),
        exit = slideOutVertically(fast()) { it } + fadeOut(fast()),
    ) {
        val j = lastNudge[0] ?: return@AnimatedVisibility
        key(j.joinToken) {
            Banner(
                "Join ${j.hostName}'s Jam?", nearbyDetail(j), onDismiss = { c.nearbyJams.dismissNudge(j.joinToken) },
                action = {
                    // Opens the join confirm (play on their speaker / listen here, host approval).
                    Button(onClick = { c.nearbyJams.clearNudge(); c.jam.openNearby(j) }, contentPadding = PaddingValues(horizontal = 18.dp)) { Text("Join") }
                },
            )
        }
    }
}

private val BANNER_MARGIN = 8.dp
/** In the player the bottom holds the playback buttons: cover the artwork instead. */
private val OVER_COVER = BiasAlignment(0f, -0.3f)
/** Lighter than the cards and mini player it floats over. */
private val BANNER_COLOR = Color(0xFF383838)
private const val DISMISS_FRACTION = 0.3f
private const val DISMISS_VELOCITY = 1500f

/** [action] sits next to the text, [below] under it. */
@Composable
private fun Banner(
    title: String,
    detail: String,
    onDismiss: () -> Unit,
    action: @Composable () -> Unit = {},
    below: @Composable () -> Unit = {},
) {
    Surface(
        Modifier.fillMaxWidth().swipeAway(onDismiss),
        shape = RoundedCornerShape(16.dp),
        color = BANNER_COLOR,
        contentColor = MaterialTheme.colorScheme.onSurface,
        shadowElevation = 8.dp,
    ) {
        Column(Modifier.padding(start = 12.dp)) {
            Row(Modifier.fillMaxWidth().padding(vertical = 12.dp), verticalAlignment = Alignment.CenterVertically) {
                Box(Modifier.size(40.dp).background(Green.copy(alpha = 0.15f), CircleShape), contentAlignment = Alignment.Center) {
                    Icon(Icons.Default.Groups, null, tint = Green)
                }
                Column(Modifier.weight(1f).padding(horizontal = 12.dp)) {
                    Text(title, style = MaterialTheme.typography.bodyLarge, fontWeight = FontWeight.SemiBold, maxLines = 2, overflow = TextOverflow.Ellipsis)
                    if (detail.isNotBlank()) {
                        Text(detail, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant, maxLines = 2, overflow = TextOverflow.Ellipsis)
                    }
                }
                action()
                IconButton(onClick = onDismiss) { Icon(Icons.Default.Close, "Not now", tint = MaterialTheme.colorScheme.onSurfaceVariant) }
            }
            below()
        }
    }
}

/** Follows the finger; let go far or fast enough to the left, right or bottom = [onDismiss], else it moves back. */
@Composable
private fun Modifier.swipeAway(onDismiss: () -> Unit): Modifier {
    val dismiss by rememberUpdatedState(onDismiss)
    val scope = rememberCoroutineScope()
    var offset by remember { mutableStateOf(Offset.Zero) }
    // Outside the layer that moves, so drag positions stay relative to the resting place.
    return pointerInput(Unit) {
        val velocity = VelocityTracker()
        var settle: Job? = null
        fun settleTo(target: Offset, then: () -> Unit = {}) {
            val from = offset
            settle = scope.launch {
                animate(0f, 1f, animationSpec = fast()) { v, _ -> offset = lerp(from, target, v) }
                then()
            }
        }
        detectDragGestures(
            onDragStart = { settle?.cancel(); velocity.resetTracking() },
            onDragCancel = { settleTo(Offset.Zero) },
            onDragEnd = {
                val v = velocity.calculateVelocity()
                val sideways = abs(offset.x) > size.width * DISMISS_FRACTION || abs(v.x) > DISMISS_VELOCITY && v.x * offset.x > 0
                val down = offset.y > size.height / 2 || v.y > DISMISS_VELOCITY && offset.y > 0
                if (!sideways && !down) {
                    settleTo(Offset.Zero)
                } else {
                    val target = if (sideways) Offset(size.width * 1.2f * sign(offset.x), offset.y) else Offset(offset.x, size.height * 2f)
                    AppLog.i("Jam", "banner swiped ${if (sideways) "sideways" else "down"}")
                    settleTo(target) { dismiss() }
                }
            },
        ) { change, amount ->
            change.consume()
            velocity.addPointerInputChange(change)
            offset = Offset(offset.x + amount.x, (offset.y + amount.y).coerceAtLeast(0f))
        }
    }.graphicsLayer { translationX = offset.x; translationY = offset.y }
}

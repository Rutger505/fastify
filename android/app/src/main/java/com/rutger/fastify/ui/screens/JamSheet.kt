package com.rutger.fastify.ui.screens

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.Color
import androidx.compose.foundation.Image
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Close
import androidx.compose.material.icons.filled.ContentCopy
import androidx.compose.material.icons.filled.ContentPaste
import androidx.compose.material.icons.filled.Group
import androidx.compose.material.icons.filled.Groups
import androidx.compose.material.icons.filled.Person
import androidx.compose.material.icons.filled.QrCodeScanner
import androidx.compose.material.icons.filled.Share
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import coil3.compose.AsyncImage
import com.google.zxing.BarcodeFormat
import com.google.zxing.EncodeHintType
import com.google.zxing.MultiFormatWriter
import com.google.zxing.qrcode.decoder.ErrorCorrectionLevel
import com.rutger.fastify.container
import com.rutger.fastify.core.JamBroadcastStatus
import com.rutger.fastify.core.JamInfo
import com.rutger.fastify.core.JamMember
import com.rutger.fastify.core.NearbyJam
import com.rutger.fastify.playback.JamController
import com.rutger.fastify.ui.theme.Green

/** Jam sheet, shown app-wide while [JamController.sheet] is set. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun JamSheet() {
    val c = LocalContext.current.container
    val jam = c.jam
    val state by jam.state.collectAsStateWithLifecycle()
    val inJam = state.jam != null
    // Looking for a Jam: resolve nearby ones now and poll faster while the sheet is open.
    DisposableEffect(inJam) {
        if (!inJam) c.nearbyJams.setBoost("Jam sheet", true)
        onDispose { c.nearbyJams.setBoost("Jam sheet", false) }
    }
    FastifySheet(onDismiss = jam::closeSheet) {
        Row(Modifier.fillMaxWidth().padding(horizontal = 20.dp, vertical = 8.dp), verticalAlignment = Alignment.CenterVertically) {
            Icon(Icons.Default.Group, null, tint = Green)
            Text("Jam", style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.Bold, modifier = Modifier.weight(1f).padding(start = 12.dp))
            if (state.busy) CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp)
            IconButton(onClick = jam::closeSheet) { Icon(Icons.Default.Close, "Close") }
        }
        Column(Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(horizontal = 20.dp)) {
            val current = state.jam
            val invite = state.invite
            when {
                current != null -> JamDetails(current, state.busy, jam)
                state.waitingFor != null -> WaitingForHost(state.waitingFor!!, jam)
                state.nearby != null -> NearbyInvite(state.nearby!!, state.busy, jam)
                invite != null -> InvitePreview(invite, state, jam)
                !state.loaded -> Box(Modifier.fillMaxWidth(), contentAlignment = Alignment.Center) { CircularProgressIndicator(Modifier.padding(24.dp)) }
                else -> NoJam(state.busy, jam)
            }
            state.error?.let {
                SelectionContainer {
                    Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall, modifier = Modifier.padding(vertical = 12.dp))
                }
            }
            Spacer(Modifier.height(16.dp))
        }
    }
}

@Composable
private fun NoJam(busy: Boolean, jam: JamController) {
    val context = LocalContext.current
    var link by remember { mutableStateOf("") }
    var typing by remember { mutableStateOf(false) }
    Button(onClick = { jam.start("UI: Jam sheet") }, enabled = !busy, modifier = Modifier.fillMaxWidth()) { Text("Start a Jam") }
    HorizontalDivider(Modifier.padding(vertical = 16.dp))
    Text("Join a Jam", style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold, modifier = Modifier.padding(bottom = 8.dp))
    NearbyList(busy, jam)
    var scanning by remember { mutableStateOf(false) }
    if (scanning) {
        QrScanner(
            onResult = { scanning = false; jam.openInvite(it) },
            onError = { scanning = false; jam.showError(it) },
        )
        TextButton(onClick = { scanning = false }, modifier = Modifier.fillMaxWidth()) { Text("Cancel scan") }
    } else {
        OutlinedButton(onClick = { scanning = true; typing = false }, enabled = !busy, modifier = Modifier.fillMaxWidth()) {
            Icon(Icons.Default.QrCodeScanner, null); Text(" Scan QR code")
        }
    }
    if (!typing) {
        TextButton(onClick = { typing = true; scanning = false }, enabled = !busy, modifier = Modifier.fillMaxWidth()) { Text("Enter link") }
        return
    }
    OutlinedTextField(
        value = link, onValueChange = { link = it },
        label = { Text("Invite link") }, singleLine = true,
        trailingIcon = {
            IconButton(onClick = { clipboardText(context)?.let { link = it } }) { Icon(Icons.Default.ContentPaste, "Paste") }
        },
        modifier = Modifier.fillMaxWidth().padding(vertical = 8.dp),
    )
    OutlinedButton(onClick = { jam.openInvite(link) }, enabled = !busy && link.isNotBlank(), modifier = Modifier.fillMaxWidth()) { Text("Open invite") }
}

/** Jams found nearby (Wi-Fi, speakers, Bluetooth) to join with one tap. */
@Composable
private fun NearbyList(busy: Boolean, jam: JamController) {
    val c = LocalContext.current.container
    val nearby by c.nearbyJams.state.collectAsStateWithLifecycle()
    val enabled by c.jamSettings.nearby.collectAsStateWithLifecycle()
    if (!enabled) return
    nearby.jams.forEach { j ->
        Row(Modifier.fillMaxWidth().padding(vertical = 6.dp), verticalAlignment = Alignment.CenterVertically) {
            Icon(Icons.Default.Groups, null, tint = Green)
            Column(Modifier.weight(1f).padding(start = 12.dp)) {
                Text("${j.hostName}'s Jam", fontWeight = FontWeight.Medium, maxLines = 1, overflow = TextOverflow.Ellipsis)
                Text(nearbyDetail(j), style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 1, overflow = TextOverflow.Ellipsis)
            }
            TextButton(onClick = { c.nearbyJams.clearNudge(); jam.openNearby(j) }, enabled = !busy) { Text("Join") }
        }
    }
    if (nearby.needsPermission) NearbyPermissionHint()
    nearby.error?.let { Text("Nearby Jams: $it", color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall) }
    if (nearby.jams.isNotEmpty() || nearby.needsPermission) Spacer(Modifier.height(8.dp))
}

/** "On <device> · n people". */
fun nearbyDetail(j: NearbyJam): String = buildString {
    if (j.deviceName.isNotBlank()) append("On ${j.deviceName}")
    if (j.memberNames.isNotEmpty()) {
        if (isNotEmpty()) append(" · ")
        append(j.memberNames.joinToString(", "))
    }
    if (j.needsHostApproval) append(" · host approves")
}

/** Join confirm for a Jam found nearby: listen here only when the Jam offers it. */
@Composable
private fun NearbyInvite(nearby: NearbyJam, busy: Boolean, jam: JamController) {
    // No join options listed: offer both, the core falls back to controlling on a 403.
    val listen = nearby.joinOptions.isEmpty() || nearby.joinOptions.any { it.listenModeAvailable }
    Text("Join ${nearby.hostName.ifBlank { "this" }}'s Jam", style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold)
    if (nearby.deviceName.isNotBlank()) {
        Text("Playing on ${nearby.deviceName}", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
    nearby.memberNames.forEach { name ->
        Row(Modifier.fillMaxWidth().padding(vertical = 6.dp), verticalAlignment = Alignment.CenterVertically) {
            Box(Modifier.size(36.dp), contentAlignment = Alignment.Center) { Icon(Icons.Default.Person, null, tint = MaterialTheme.colorScheme.onSurfaceVariant) }
            Text(name + if (name == nearby.hostName) " (host)" else "", modifier = Modifier.padding(start = 12.dp), maxLines = 1, overflow = TextOverflow.Ellipsis)
        }
    }
    if (nearby.needsHostApproval) {
        Text("The host has to accept you first.", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
            modifier = Modifier.padding(vertical = 4.dp))
    }
    Spacer(Modifier.height(12.dp))
    Button(onClick = { jam.joinNearby(nearby, listenHere = false) }, enabled = !busy, modifier = Modifier.fillMaxWidth()) {
        Text("Play on ${nearby.deviceName.ifBlank { "the host's speaker" }}")
    }
    if (listen) {
        Button(onClick = { jam.joinNearby(nearby, listenHere = true) }, enabled = !busy, modifier = Modifier.fillMaxWidth()) {
            Text("Listen on this phone")
        }
    }
    TextButton(onClick = jam::closeSheet, modifier = Modifier.fillMaxWidth()) { Text("Cancel") }
}

@Composable
private fun WaitingForHost(host: String, jam: JamController) {
    Row(Modifier.fillMaxWidth().padding(vertical = 16.dp), verticalAlignment = Alignment.CenterVertically) {
        CircularProgressIndicator(Modifier.size(24.dp), strokeWidth = 2.dp)
        Column(Modifier.weight(1f).padding(start = 16.dp)) {
            Text("Waiting for $host to accept", style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold)
            Text("You'll join as soon as the host accepts.", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
    TextButton(onClick = jam::stopWaiting, modifier = Modifier.fillMaxWidth()) { Text("Stop waiting") }
}

/** Host: auto-invite switch + pending join requests. */
@Composable
private fun HostNearby(busy: Boolean) {
    val c = LocalContext.current.container
    val host by c.jamHost.state.collectAsStateWithLifecycle()
    val autoInvite by c.jamSettings.autoInvite.collectAsStateWithLifecycle()
    val nearby by c.nearbyJams.state.collectAsStateWithLifecycle()
    LaunchedEffect(Unit) { c.jamHost.refresh() }
    val request = rememberNearbyPermissionRequest()
    val broadcast = host.broadcast
    val status = broadcast?.status
    // What we asked for until Spotify's push confirms it, then Spotify's state; the saved choice before any.
    val on = host.pending ?: if (status == null || status == JamBroadcastStatus.UNKNOWN) autoInvite else status == JamBroadcastStatus.ON
    val elsewhere = broadcast?.takeIf { !it.isThisDevice && it.deviceId.isNotBlank() }?.let { it.deviceName.ifBlank { it.deviceId } }
    Row(Modifier.fillMaxWidth().padding(vertical = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text("Auto-invite people nearby", fontWeight = FontWeight.Medium)
            Text("People on your Wi-Fi or nearby with Bluetooth will be invited.", style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant)
            if (elsewhere != null) {
                Text("Setting of $elsewhere, where the Jam plays.", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            if (status == JamBroadcastStatus.UNAVAILABLE) {
                Text("Spotify says auto-invite isn't available for ${elsewhere ?: "this device"}.", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.error)
            }
        }
        // Spotify hasn't confirmed the switch yet; taps meanwhile just change what's asked for.
        if (host.pending != null) CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
        Switch(checked = on, enabled = !busy, onCheckedChange = { value ->
            c.jamHost.setAutoInvite(value, "UI: Jam sheet")
            if (value) request()
        })
    }
    if (on && nearby.needsPermission) NearbyPermissionHint()
    if (on) BluetoothOffHint()
    if (host.requests.isNotEmpty()) {
        HorizontalDivider(Modifier.padding(vertical = 8.dp))
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
            Text("Asking to join", style = MaterialTheme.typography.titleSmall, fontWeight = FontWeight.SemiBold, modifier = Modifier.weight(1f))
            if (host.requests.size > 1) TextButton(onClick = c.jamHost::rejectAll, enabled = !host.busy) { Text("Reject all") }
        }
        host.requests.forEach { r ->
            Row(Modifier.fillMaxWidth().padding(vertical = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                Box(Modifier.size(36.dp), contentAlignment = Alignment.Center) { Icon(Icons.Default.Person, null, tint = MaterialTheme.colorScheme.onSurfaceVariant) }
                Text(r.username, modifier = Modifier.weight(1f).padding(start = 12.dp), maxLines = 1, overflow = TextOverflow.Ellipsis)
                TextButton(onClick = { c.jamHost.reject(r.username) }, enabled = !host.busy) { Text("Reject", color = MaterialTheme.colorScheme.error) }
                TextButton(onClick = { c.jamHost.accept(r.username) }, enabled = !host.busy) { Text("Accept") }
            }
        }
    }
    host.error?.let {
        SelectionContainer { Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall, modifier = Modifier.padding(vertical = 4.dp)) }
    }
}

@Composable
private fun InvitePreview(invite: String, state: com.rutger.fastify.playback.JamUiState, jam: JamController) {
    val preview = state.preview
    Text(when {
        preview == null -> "Opening invite…"
        preview.hostName.isNotBlank() -> "Join ${preview.hostName}'s Jam"
        else -> "Join this Jam"
    }, style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold)
    preview?.members?.forEach { MemberRow(it) }
    Spacer(Modifier.height(12.dp))
    // Both choices equally prominent: neither is the "default" way to join.
    Button(onClick = { jam.join(invite, listenHere = false) }, enabled = !state.busy && preview != null, modifier = Modifier.fillMaxWidth()) {
        Text("Play on the host's speaker")
    }
    Button(onClick = { jam.join(invite, listenHere = true) }, enabled = !state.busy && preview != null, modifier = Modifier.fillMaxWidth()) {
        Text("Listen on this phone")
    }
    TextButton(onClick = jam::closeSheet, modifier = Modifier.fillMaxWidth()) { Text("Cancel") }
}

@Composable
private fun JamDetails(jam: JamInfo, busy: Boolean, controller: JamController) {
    val context = LocalContext.current
    var confirmEnd by remember { mutableStateOf(false) }
    Text(when {
        jam.isHost -> "You're hosting"
        else -> "In ${jam.hostName.ifBlank { "the host" }}'s Jam"
    }, style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold)
    Text(buildString {
        append("${jam.members.size}${if (jam.maxMemberCount > 0u) " / ${jam.maxMemberCount}" else ""} people")
        if (!jam.isHost) append(if (jam.listeningHere) " · playing on this phone" else " · playing on ${jam.hostDeviceName.ifBlank { "the host's device" }}")
        if (jam.queueOnlyMode) append(" · guests can only add songs")
    }, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
    if (jam.inviteUrl.isNotBlank()) {
        val bitmap = remember(jam.inviteUrl) { qrBitmap(jam.inviteUrl) }
        if (bitmap != null) {
            Box(Modifier.fillMaxWidth(), contentAlignment = Alignment.Center) {
                Image(bitmap.asImageBitmap(), "Jam invite QR code", Modifier.padding(16.dp).size(200.dp))
            }
        }
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.Center) {
            OutlinedButton(onClick = {
                val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
                clipboard.setPrimaryClip(ClipData.newPlainText("Jam invite", jam.inviteUrl))
            }) { Icon(Icons.Default.ContentCopy, null); Text(" Copy link") }
            Spacer(Modifier.size(12.dp))
            OutlinedButton(onClick = {
                context.startActivity(Intent.createChooser(Intent(Intent.ACTION_SEND).apply {
                    type = "text/plain"; putExtra(Intent.EXTRA_TEXT, jam.inviteUrl)
                }, "Invite to Jam"))
            }) { Icon(Icons.Default.Share, null); Text(" Invite") }
        }
    }
    HorizontalDivider(Modifier.padding(vertical = 12.dp))
    jam.members.forEach { member ->
        MemberRow(member, onRemove = if (jam.isHost && !member.isCurrentUser && !busy) { { controller.kick(member.id, "UI: Jam sheet") } } else null)
    }
    if (jam.isHost) {
        HorizontalDivider(Modifier.padding(vertical = 8.dp))
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
            Column(Modifier.weight(1f)) {
                Text("Only add songs", fontWeight = FontWeight.Medium)
                Text("Guests can add to the queue but not play, skip or reorder", style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
            Switch(checked = jam.queueOnlyMode, onCheckedChange = controller::setQueueOnly, enabled = !busy)
        }
        HostNearby(busy)
    }
    OutlinedButton(onClick = { if (jam.isHost) confirmEnd = true else controller.leave("UI: Jam sheet") }, enabled = !busy,
        modifier = Modifier.fillMaxWidth().padding(vertical = 12.dp)) {
        Text(if (jam.isHost) "End Jam" else "Leave Jam")
    }
    if (confirmEnd) AlertDialog(
        onDismissRequest = { confirmEnd = false },
        title = { Text("End Jam?") },
        text = { Text("Ends it for everyone.") },
        confirmButton = { TextButton(onClick = { confirmEnd = false; controller.leave("UI: Jam sheet, end confirmed") }) { Text("End") } },
        dismissButton = { TextButton(onClick = { confirmEnd = false }) { Text("Cancel") } },
    )
}

@Composable
private fun MemberRow(member: JamMember, onRemove: (() -> Unit)? = null) {
    Row(Modifier.fillMaxWidth().padding(vertical = 6.dp), verticalAlignment = Alignment.CenterVertically) {
        if (member.imageUrl.isNotBlank()) {
            AsyncImage(member.imageUrl, null, Modifier.size(36.dp).clip(CircleShape))
        } else {
            Box(Modifier.size(36.dp), contentAlignment = Alignment.Center) {
                Icon(Icons.Default.Person, null, tint = if (member.isCurrentUser) Green else MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
        Column(Modifier.weight(1f).padding(start = 12.dp)) {
            Text(member.name + when {
                member.isHost && member.isCurrentUser -> " (you, host)"
                member.isHost -> " (host)"
                member.isCurrentUser -> " (you)"
                else -> ""
            }, maxLines = 1, overflow = TextOverflow.Ellipsis)
            if (!member.isListening) {
                Text("Not listening", style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
        if (onRemove != null) TextButton(onClick = onRemove) { Text("Remove", color = MaterialTheme.colorScheme.error) }
    }
}

private fun clipboardText(context: Context): String? {
    val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
    return clipboard.primaryClip?.takeIf { it.itemCount > 0 }?.getItemAt(0)?.coerceToText(context)?.toString()
}

private fun qrBitmap(value: String): Bitmap? = runCatching {
    val matrix = MultiFormatWriter().encode(value, BarcodeFormat.QR_CODE, 512, 512,
        mapOf(EncodeHintType.ERROR_CORRECTION to ErrorCorrectionLevel.M, EncodeHintType.MARGIN to 2))
    val pixels = IntArray(matrix.width * matrix.height) { i -> if (matrix[i % matrix.width, i / matrix.width]) Color.BLACK else Color.WHITE }
    Bitmap.createBitmap(pixels, matrix.width, matrix.height, Bitmap.Config.ARGB_8888)
}.getOrNull()

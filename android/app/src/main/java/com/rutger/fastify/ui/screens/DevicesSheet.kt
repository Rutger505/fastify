package com.rutger.fastify.ui.screens

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.VolumeUp
import androidx.compose.material.icons.filled.Cast
import androidx.compose.material.icons.filled.Computer
import androidx.compose.material.icons.filled.DevicesOther
import androidx.compose.material.icons.filled.Groups
import androidx.compose.material.icons.filled.Smartphone
import androidx.compose.material.icons.filled.Speaker
import androidx.compose.material.icons.filled.Tv
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Slider
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.rutger.fastify.container
import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.playback.CastConnector
import com.rutger.fastify.playback.NearbyJamScanner
import com.rutger.fastify.ui.theme.Green

/** Spotify Connect picker: this phone or another device on the account. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun DevicesSheet(onDismiss: () -> Unit) {
    val c = LocalContext.current.container
    val remote by c.remote.state.collectAsStateWithLifecycle()
    val target by c.remote.target.collectAsStateWithLifecycle()
    val switching by c.remote.switching.collectAsStateWithLifecycle()
    val volumes by c.remote.volumes.collectAsStateWithLifecycle()
    // While switching, the destination is the selected one (with a spinner), not the old device.
    val selectedId = switching?.let { it.to ?: PHONE } ?: target ?: PHONE
    val nearby by c.nearbyJams.state.collectAsStateWithLifecycle()
    val nearbySetting by c.jamSettings.nearby.collectAsStateWithLifecycle()
    val cast by c.cast.state.collectAsStateWithLifecycle()
    val castConnect by c.castConnector.state.collectAsStateWithLifecycle()
    DisposableEffect(Unit) {
        c.nearbyJams.setBoost("device picker", true)
        c.cast.setOpen("device picker", true)
        onDispose {
            c.nearbyJams.setBoost("device picker", false)
            c.cast.setOpen("device picker", false)
            c.castConnector.clearError()
        }
    }
    // The Chromecast is in Connect now and the normal transfer runs: done here.
    LaunchedEffect(Unit) { c.castConnector.handedOff.collect { onDismiss() } }
    FastifySheet(onDismiss = onDismiss) {
        SheetTitle("Connect to a device")
        DeviceRow(Icons.Default.Smartphone, "This phone", null, selected = selectedId == PHONE,
            busy = switching.let { it != null && it.to == null }) {
            c.player.transferHere()
            onDismiss()
        }
        val s = remote
        when {
            s == null -> Hint("Looking for devices…")
            s.error != null -> Hint("Connect: ${s.error}", error = true)
            s.devices.isEmpty() -> Hint("No other devices. Open Spotify on your PC.")
        }
        s?.devices?.forEach { d ->
            val active = d.id == s.activeDeviceId
            val status = when {
                active && s.isPlaying -> "Playing"
                active -> "Paused"
                else -> null
            }
            // A device hosting a Jam joins it instead of taking over playback (like Spotify).
            val jam = nearby.jams.firstOrNull { j -> j.matchedTokens.any { it.discoveryMethod == NearbyJamScanner.METHOD_CONNECT && it.token == d.id } }
            DeviceRow(kindIcon(d.kind), d.name, jam?.let { "Join ${it.hostName}'s Jam" } ?: status,
                selected = selectedId == d.id, busy = switching?.to == d.id, jam = jam != null) {
                if (jam != null) {
                    AppLog.i("NearbyJam", "device picker: ${d.name} hosts ${jam.hostName}'s Jam, opening join")
                    c.nearbyJams.clearNudge()
                    c.jam.openNearby(jam)
                } else {
                    c.player.transferTo(d.id)
                }
                onDismiss()
            }
            if (target == d.id && d.volumeSteps > 0u) {
                VolumeRow(volumes[d.id] ?: d.volume.toInt()) { c.remote.setVolume(d.id, it) }
            }
        }
        // Jams found nearby that aren't on one of our devices (others' speakers, Wi-Fi, Bluetooth).
        val ours = s?.devices.orEmpty().map { it.id }.toSet()
        val others = nearby.jams.filter { j -> j.matchedTokens.none { it.discoveryMethod == NearbyJamScanner.METHOD_CONNECT && it.token in ours } }
        if (others.isNotEmpty()) SheetTitle("Nearby Jams")
        others.forEach { j ->
            DeviceRow(Icons.Default.Groups, j.deviceName.ifBlank { "${j.hostName}'s device" }, "Join ${j.hostName}'s Jam", selected = false, busy = false, jam = true) {
                AppLog.i("NearbyJam", "device picker: nearby Jam ${j.hostName}'s on ${j.deviceName}, opening join")
                c.nearbyJams.clearNudge()
                c.jam.openNearby(j)
                onDismiss()
            }
        }
        // Chromecasts not in Connect yet (Spotify's receiver not running on them).
        val clusterDevices = s?.devices.orEmpty()
        val casts = cast.devices.filter { d ->
            clusterDevices.none { it.name.equals(d.name, ignoreCase = true) || it.id == d.connectId }
        }
        if (casts.isNotEmpty()) SheetTitle("Cast devices")
        casts.forEach { d ->
            val key = CastConnector.switchKey(d.id)
            DeviceRow(Icons.Default.Cast, d.name, if (d.isGroup) "Cast group" else d.model.ifEmpty { "Chromecast" },
                selected = selectedId == key, busy = castConnect.connecting == d.id || switching?.to == key) {
                c.castConnector.connect(d)
            }
        }
        castConnect.confirm?.let { TakeOverRow(it.device.name, it.user, c.castConnector::takeOver, c.castConnector::cancelTakeOver) }
        castConnect.error?.let { Hint(it, error = true) }
        cast.error?.let { Hint("Cast: $it", error = true) }
        if (nearbySetting && nearby.needsPermission) NearbyPermissionHint()
        else if (cast.needsPermission) NearbyPermissionHint("Allow Nearby devices to find Cast devices on your Wi-Fi")
        if (nearbySetting) BluetoothOffHint()
        nearby.error?.let { Hint("Nearby Jams: $it", error = true) }
        Spacer(Modifier.padding(bottom = 16.dp))
    }
}

/** Asks the whole Nearby devices group at once: local network (Android 17+) + Bluetooth (social radar). */
@Composable
fun rememberNearbyPermissionRequest(): () -> Unit {
    val c = LocalContext.current.container
    val request = rememberLauncherForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) { results ->
        c.nearbyJams.onPermissionResult(results)
        c.jamHost.onPermissionResult(NearbyJamScanner.localNetworkGranted(c.app))
        c.socialRadar.onPermissionResult()
        c.cast.onPermissionResult()
    }
    return {
        val missing = NearbyJamScanner.missingNearbyPermissions(c.app)
        if (missing.isNotEmpty()) request.launch(missing)
    }
}

/** A Nearby devices permission is missing (Wi-Fi discovery and/or Bluetooth social radar). */
@Composable
fun NearbyPermissionHint(text: String = "Allow Nearby devices to find Jams on your Wi-Fi and with Bluetooth") {
    val request = rememberNearbyPermissionRequest()
    Row(Modifier.fillMaxWidth().padding(horizontal = 24.dp, vertical = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        Text(text, style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.weight(1f))
        TextButton(onClick = request) { Text("Allow") }
    }
}

/** Bluetooth off: the social radar is skipped, Wi-Fi/Connect discovery still works. */
@Composable
fun BluetoothOffHint() {
    val c = LocalContext.current.container
    val off by c.socialRadar.bluetoothOff.collectAsStateWithLifecycle()
    if (!off) return
    Text("Bluetooth is off: only Jams on your Wi-Fi are found", style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant, modifier = Modifier.fillMaxWidth().padding(horizontal = 24.dp, vertical = 4.dp))
}

@Composable
private fun DeviceRow(icon: ImageVector, name: String, status: String?, selected: Boolean, busy: Boolean, jam: Boolean = false, onClick: () -> Unit) {
    val tint = if (selected) Green else MaterialTheme.colorScheme.onSurface
    Row(
        Modifier.fillMaxWidth().clickable(onClick = onClick).padding(horizontal = 24.dp, vertical = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(icon, null, tint = tint)
        Spacer(Modifier.width(16.dp))
        Column(Modifier.weight(1f)) {
            Text(name, color = tint, fontWeight = if (selected) FontWeight.SemiBold else null)
            (if (busy) "Switching…" else status)?.let {
                Text(it, style = MaterialTheme.typography.bodySmall, color = if (jam && !busy) Green else MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
        if (jam) Icon(Icons.Default.Groups, "Jam", tint = Green)
        if (busy) CircularProgressIndicator(Modifier.size(18.dp), color = Green, strokeWidth = 2.dp)
    }
}

@Composable
private fun VolumeRow(volume: Int, onChange: (Int) -> Unit) {
    var dragging by remember { mutableStateOf(false) }
    var value by remember { mutableFloatStateOf(0f) }
    Row(Modifier.fillMaxWidth().padding(start = 64.dp, end = 24.dp), verticalAlignment = Alignment.CenterVertically) {
        Icon(Icons.AutoMirrored.Filled.VolumeUp, "Volume", tint = MaterialTheme.colorScheme.onSurfaceVariant)
        Spacer(Modifier.width(8.dp))
        Slider(
            value = if (dragging) value else volume / 65535f,
            // Live while dragging: ConnectRemote coalesces the PUTs (latest wins) and holds the value.
            onValueChange = { dragging = true; value = it; onChange((it * 65535).toInt()) },
            onValueChangeFinished = { dragging = false },
        )
    }
}

@Composable
private fun Hint(text: String, error: Boolean = false) {
    Text(
        text,
        style = MaterialTheme.typography.bodySmall,
        color = if (error) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurfaceVariant,
        modifier = Modifier.padding(horizontal = 24.dp, vertical = 8.dp),
    )
}

/** A Chromecast signed in to another account: take it over (their playback stops) or leave it. */
@Composable
private fun TakeOverRow(device: String, user: String, onTakeOver: () -> Unit, onCancel: () -> Unit) {
    Column(Modifier.fillMaxWidth().padding(horizontal = 24.dp, vertical = 8.dp)) {
        Text("$device: in use by $user. Take over?", style = MaterialTheme.typography.bodyMedium)
        Row {
            TextButton(onClick = onTakeOver) { Text("Take over") }
            TextButton(onClick = onCancel) { Text("Cancel") }
        }
    }
}

/** [selectedId] for this phone (device ids are hex, never this). */
private const val PHONE = "phone"

private fun kindIcon(kind: String): ImageVector = when (kind) {
    "computer" -> Icons.Default.Computer
    "smartphone", "tablet" -> Icons.Default.Smartphone
    "speaker", "avr", "stb", "audio_dongle" -> Icons.Default.Speaker
    "tv", "cast_video" -> Icons.Default.Tv
    else -> Icons.Default.DevicesOther
}

package com.rutger.fastify.ui.screens

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.automirrored.filled.KeyboardArrowRight
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.lifecycle.ViewModel
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewModelScope
import androidx.lifecycle.viewmodel.compose.viewModel
import coil3.SingletonImageLoader
import com.rutger.fastify.BuildConfig
import com.rutger.fastify.AppContainer
import com.rutger.fastify.container
import com.rutger.fastify.core.AudioCacheStats
import com.rutger.fastify.core.NormalisationLevel
import com.rutger.fastify.data.AudioCacheSettings
import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.data.ErrorAutoDismiss
import java.util.Locale
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

data class SettingsState(
    val limit: Long,
    val audio: AudioCacheStats? = null,
    /** Coil disk cache (covers). */
    val coverBytes: Long? = null,
    val coverMax: Long? = null,
    /** An action is running (limit change prunes, clears delete). */
    val busy: Boolean = false,
    val error: Pair<String, String>? = null,
)

class SettingsViewModel(private val c: AppContainer) : ViewModel() {
    private val _state = MutableStateFlow(SettingsState(limit = c.audioCache.limitBytes))
    val state: StateFlow<SettingsState> = _state
    private val errorDismiss = ErrorAutoDismiss(viewModelScope, _state, "Settings", { it.error }) { it.copy(error = null) }

    private val covers get() = SingletonImageLoader.get(c.app).diskCache

    init {
        act("Couldn't read storage") { refresh() }
    }

    fun setLimit(bytes: Long) {
        if (bytes == _state.value.limit) return
        val old = _state.value.limit
        AppLog.d("Settings", "audio cache limit picked: ${bytes.gb()} (was ${old.gb()})")
        c.audioCache.limitBytes = bytes
        _state.update { it.copy(limit = bytes) }
        // The core logs the change with what it pruned.
        act("Couldn't apply the cache limit") {
            val stats = c.core.setAudioCacheLimit(bytes.toULong())
            _state.update { it.copy(audio = stats) }
        }
    }

    fun clearAudio() = act("Couldn't clear the audio cache") {
        // The core logs the count; keys stay, so tracks only refetch their audio file.
        val stats = c.core.clearAudioCache()
        _state.update { it.copy(audio = stats) }
    }

    fun clearCovers() = act("Couldn't clear covers") {
        val cache = covers ?: error("Coil has no disk cache")
        val before = cache.size
        cache.clear()
        SingletonImageLoader.get(c.app).memoryCache?.clear()
        AppLog.i("Storage", "covers cache cleared: ${before / 1_048_576} MB removed")
        refresh()
    }

    private fun refresh() {
        val audio = c.core.audioCacheStats()
        val disk = covers
        _state.update { it.copy(audio = audio, coverBytes = disk?.size, coverMax = disk?.maxSize) }
    }

    private fun act(what: String, block: suspend () -> Unit) {
        viewModelScope.launch {
            _state.update { it.copy(busy = true, error = null) }
            try {
                withContext(Dispatchers.IO) { block() }
            } catch (e: Exception) {
                AppLog.w("Settings", "$what: ${e.message}", e)
                _state.update { it.copy(error = what to "${e.javaClass.simpleName}: ${e.message}") }
                errorDismiss.arm()
            } finally {
                _state.update { it.copy(busy = false) }
            }
        }
    }
}

@Composable
fun SettingsScreen(onBack: () -> Unit, onDiagnostics: () -> Unit, onAbout: () -> Unit) {
    val c = LocalContext.current.container
    val vm = viewModel { SettingsViewModel(c) }
    val state by vm.state.collectAsStateWithLifecycle()

    Column(Modifier.fillMaxSize()) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            IconButton(onClick = onBack, modifier = Modifier.padding(4.dp)) { Icon(Icons.AutoMirrored.Filled.ArrowBack, "Back") }
            Text("Settings", style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.Bold, modifier = Modifier.weight(1f))
            if (state.busy) CircularProgressIndicator(Modifier.padding(16.dp))
        }
        Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState())) {
            state.error?.let { (title, msg) -> ErrorCard(title, msg, onDiagnostics = onDiagnostics) }

            SectionHeader("Storage")
            val audio = state.audio
            StorageRow(
                title = "Audio cache",
                detail = audio?.let { "${it.bytes.toLong().gb()} · ${it.files} tracks · limit ${it.limitBytes.toLong().gb()}" } ?: "…",
                enabled = !state.busy && (audio?.files ?: 0uL) > 0uL,
                onClear = vm::clearAudio,
            )
            StorageRow(
                title = "Covers",
                detail = state.coverBytes?.let { b -> "${b.gb()}" + (state.coverMax?.let { " of ${it.gb()}" } ?: "") } ?: "…",
                enabled = !state.busy && (state.coverBytes ?: 0L) > 0L,
                onClear = vm::clearCovers,
            )

            NormalisationSection(c)
            NearbyJamsSection(c)

            SectionHeader("Audio cache limit")
            Text(
                "Played tracks stay cached; beyond the limit the least recently played go first. Android may also clear it when storage runs low.",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                modifier = Modifier.padding(horizontal = 16.dp),
            )
            Column(Modifier.selectableGroup().padding(vertical = 4.dp)) {
                for (bytes in AudioCacheSettings.CHOICES) {
                    Row(
                        Modifier.fillMaxWidth()
                            .selectable(state.limit == bytes, enabled = !state.busy, role = Role.RadioButton) { vm.setLimit(bytes) }
                            .padding(horizontal = 16.dp, vertical = 4.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        RadioButton(selected = state.limit == bytes, onClick = null, enabled = !state.busy)
                        Text(
                            bytes.gb(decimals = 0) + if (bytes == AudioCacheSettings.DEFAULT_LIMIT) " (default)" else "",
                            modifier = Modifier.padding(start = 12.dp),
                        )
                    }
                }
            }

            SectionHeader("Debug")
            Row(
                Modifier.fillMaxWidth().clickable(onClick = onDiagnostics).padding(horizontal = 16.dp, vertical = 12.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(Modifier.weight(1f)) {
                    Text("Diagnostics", style = MaterialTheme.typography.bodyLarge)
                    Text("Checks, version, share logs", style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
                Icon(Icons.AutoMirrored.Filled.KeyboardArrowRight, null, tint = MaterialTheme.colorScheme.onSurfaceVariant)
            }

            SectionHeader("About")
            Row(
                Modifier.fillMaxWidth().clickable(onClick = onAbout).padding(horizontal = 16.dp, vertical = 12.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(Modifier.weight(1f)) {
                    Text("Release notes", style = MaterialTheme.typography.bodyLarge)
                    Text("${BuildConfig.VERSION_NAME} · what changed in each version", style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
                Icon(Icons.AutoMirrored.Filled.KeyboardArrowRight, null, tint = MaterialTheme.colorScheme.onSurfaceVariant)
            }

            AccountSection(c)
        }
    }
}

/** Guest discovery of nearby Jams (device picker, Jam sheet, "Join X's Jam?" banner). */
@Composable
private fun NearbyJamsSection(c: AppContainer) {
    val on by c.jamSettings.nearby.collectAsStateWithLifecycle()
    val nearby by c.nearbyJams.state.collectAsStateWithLifecycle()
    SectionHeader("Jam")
    Row(
        Modifier.fillMaxWidth()
            .selectable(on, role = Role.Switch) { c.jamSettings.setNearby(!on) }
            .padding(horizontal = 16.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f)) {
            Text("Nearby Jams", style = MaterialTheme.typography.bodyLarge)
            Text(
                "Find Jams on your Wi-Fi and on speakers nearby, and offer to join them.",
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Switch(checked = on, onCheckedChange = null, modifier = Modifier.padding(start = 12.dp))
    }
    if (on && nearby.needsPermission) NearbyPermissionHint()
}

/** Volume normalisation: on/off + level. Applies from the next audio buffer, no restart. */
@Composable
private fun NormalisationSection(c: AppContainer) {
    val settings = c.normalisation.settings
    val value by settings.value.collectAsStateWithLifecycle()
    SectionHeader("Playback")
    Row(
        Modifier.fillMaxWidth()
            .selectable(value.enabled, role = Role.Switch) { settings.set(enabled = !value.enabled) }
            .padding(horizontal = 16.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f)) {
            Text("Normalize volume", style = MaterialTheme.typography.bodyLarge)
            Text(
                "Same loudness for every track (album gain when playing an album). Loud may be limited by a track's peak.",
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Switch(checked = value.enabled, onCheckedChange = null, modifier = Modifier.padding(start = 12.dp))
    }
    Column(Modifier.selectableGroup().padding(vertical = 4.dp)) {
        for (level in NormalisationLevel.entries) {
            Row(
                Modifier.fillMaxWidth()
                    .selectable(value.level == level, enabled = value.enabled, role = Role.RadioButton) { settings.set(level = level) }
                    .padding(horizontal = 16.dp, vertical = 4.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                RadioButton(selected = value.level == level, onClick = null, enabled = value.enabled)
                Text(level.label(), modifier = Modifier.padding(start = 12.dp))
            }
        }
    }
}

private fun NormalisationLevel.label() = when (this) {
    NormalisationLevel.QUIET -> "Quiet (−5 dB)"
    NormalisationLevel.NORMAL -> "Normal (default)"
    NormalisationLevel.LOUD -> "Loud (+3 dB)"
}

/** Account + log out (stops playback, drops caches and history); needs a second tap within 3 s. */
@Composable
private fun AccountSection(c: AppContainer) {
    val username by c.username.collectAsStateWithLifecycle()
    var armed by remember { mutableStateOf(false) }
    LaunchedEffect(armed) {
        if (armed) {
            delay(3_000)
            armed = false
        }
    }
    SectionHeader("Account")
    Row(
        Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, top = 8.dp, bottom = 24.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text(
            username?.let { "Logged in as $it" } ?: "Logged in",
            style = MaterialTheme.typography.bodyLarge,
            modifier = Modifier.weight(1f),
        )
        OutlinedButton(onClick = { if (armed) c.logout() else armed = true }) {
            Text(if (armed) "Tap again" else "Log out")
        }
    }
}

/** One cache kind: size line + a clear button that needs a second tap within 3 s. */
@Composable
private fun StorageRow(title: String, detail: String, enabled: Boolean, onClear: () -> Unit) {
    var armed by remember { mutableStateOf(false) }
    LaunchedEffect(armed) {
        if (armed) {
            delay(3_000)
            armed = false
        }
    }
    Row(
        Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Column(Modifier.weight(1f)) {
            Text(title, style = MaterialTheme.typography.bodyLarge)
            Text(detail, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        OutlinedButton(
            onClick = {
                if (armed) {
                    armed = false
                    onClear()
                } else {
                    armed = true
                }
            },
            enabled = enabled,
        ) { Text(if (armed) "Tap again" else "Clear") }
    }
}

private fun Long.gb(decimals: Int = 2): String =
    String.format(Locale.ROOT, "%.${decimals}f GB", this / (1024.0 * 1024 * 1024))

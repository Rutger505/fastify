package com.rutger.fastify.ui.screens

import android.content.Intent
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
import androidx.compose.material.icons.filled.Group
import androidx.compose.material.icons.filled.Person
import androidx.compose.material.icons.filled.Share
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.ViewModel
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.viewModelScope
import androidx.lifecycle.viewmodel.compose.viewModel
import coil3.compose.AsyncImage
import com.rutger.fastify.container
import com.rutger.fastify.core.CollabMember
import com.rutger.fastify.core.PlaylistCollab
import com.rutger.fastify.data.LibraryRepository
import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.data.ERROR_DISMISS_MS
import com.rutger.fastify.data.ErrorAutoDismiss
import com.rutger.fastify.ui.theme.Green
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

/**
 * [error]: last failure, raw ("Load failed: Network: network: ..."); the data stays as it was.
 * Write failures and reload failures with data on screen go away after [ERROR_DISMISS_MS]; a failed first load stays.
 */
data class CollabState(
    val data: PlaylistCollab? = null,
    val loading: Boolean = true,
    val busy: Boolean = false,
    val error: String? = null,
)

class CollaboratorsViewModel(private val repo: LibraryRepository, private val playlistId: String) : ViewModel() {
    private val _state = MutableStateFlow(CollabState())
    val state: StateFlow<CollabState> = _state
    private val errorDismiss = ErrorAutoDismiss(viewModelScope, _state, "Library", { it.error }) { it.copy(error = null) }
    private val _shareLinks = MutableSharedFlow<String>(extraBufferCapacity = 1)

    /** Invite links ready for the share sheet. */
    val shareLinks: SharedFlow<String> = _shareLinks

    /** Called on every sheet open (the ViewModel outlives the sheet) and on Retry. */
    fun load() {
        _state.update { it.copy(loading = true, error = null) }
        viewModelScope.launch { reload() }
    }

    fun setCollaborative(on: Boolean) = action("Set collaborative") {
        repo.setPlaylistCollaborative(playlistId, on)
        reload()
    }

    fun invite() = action("Invite") {
        val link = repo.playlistInviteLink(playlistId)
        if (!_shareLinks.tryEmit(link)) AppLog.w("Library", "invite link for playlist $playlistId not shared: share event dropped")
    }

    fun remove(username: String) = action("Remove $username") {
        repo.removePlaylistCollaborator(playlistId, username)
        reload()
    }

    private suspend fun reload() {
        _state.update { it.copy(loading = true) }
        try {
            val data = repo.playlistCollaborators(playlistId)
            _state.update { it.copy(data = data, loading = false) }
        } catch (e: Exception) {
            if (e is CancellationException) throw e
            _state.update { it.copy(loading = false, error = "Load failed: ${e.javaClass.simpleName}: ${e.message}") }
            if (_state.value.data != null) errorDismiss.arm()
        }
    }

    /** One write at a time; the repository logs it, failures land in [CollabState.error]. */
    private fun action(what: String, block: suspend () -> Unit) {
        if (_state.value.busy) {
            AppLog.d("Library", "collaborators: $what ignored, another action is running")
            return
        }
        _state.update { it.copy(busy = true, error = null) }
        viewModelScope.launch {
            try {
                block()
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                _state.update { it.copy(error = "$what failed: ${e.javaClass.simpleName}: ${e.message}") }
                errorDismiss.arm()
            } finally {
                _state.update { it.copy(busy = false) }
            }
        }
    }
}

/** Own playlist's collaborators: collaborative switch, invite link, members with remove. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun CollaboratorsSheet(playlistId: String, onDismiss: () -> Unit) {
    val c = LocalContext.current.container
    val context = LocalContext.current
    val vm = viewModel(key = "collaborators_$playlistId") { CollaboratorsViewModel(c.library, playlistId) }
    val state by vm.state.collectAsStateWithLifecycle()
    var confirmRemove by remember { mutableStateOf<CollabMember?>(null) }
    LaunchedEffect(vm) { vm.load() }
    LaunchedEffect(vm) {
        vm.shareLinks.collect { link ->
            context.startActivity(Intent.createChooser(Intent(Intent.ACTION_SEND).apply {
                type = "text/plain"; putExtra(Intent.EXTRA_TEXT, link)
            }, "Invite collaborators"))
        }
    }
    val data = state.data
    FastifySheet(onDismiss = onDismiss) {
        Row(Modifier.fillMaxWidth().padding(horizontal = 20.dp, vertical = 8.dp), verticalAlignment = Alignment.CenterVertically) {
            Icon(Icons.Default.Group, null, tint = Green)
            Text("Collaborators", style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.Bold,
                modifier = Modifier.weight(1f).padding(start = 12.dp))
            if (state.busy || (state.loading && data != null)) CircularProgressIndicator(Modifier.size(20.dp), strokeWidth = 2.dp)
            IconButton(onClick = onDismiss) { Icon(Icons.Default.Close, "Close") }
        }
        Column(Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(horizontal = 20.dp)) {
            if (data != null) {
                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                    Column(Modifier.weight(1f)) {
                        Text("Collaborative", fontWeight = FontWeight.Medium)
                        Text("Everyone with the link can add songs", style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                    Switch(checked = data.collaborative, onCheckedChange = vm::setCollaborative, enabled = !state.busy && !state.loading)
                }
                OutlinedButton(onClick = vm::invite, enabled = !state.busy, modifier = Modifier.fillMaxWidth().padding(vertical = 12.dp)) {
                    Icon(Icons.Default.Share, null); Text(" Invite")
                }
                HorizontalDivider(Modifier.padding(bottom = 8.dp))
                data.members.forEach { member ->
                    CollabMemberRow(member, onRemove = if (member.isOwner) null else { { confirmRemove = member } }, enabled = !state.busy)
                }
            } else if (state.loading) {
                Box(Modifier.fillMaxWidth(), contentAlignment = Alignment.Center) { CircularProgressIndicator(Modifier.padding(24.dp)) }
            }
            state.error?.let {
                SelectionContainer {
                    Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall, modifier = Modifier.padding(vertical = 12.dp))
                }
                if (data == null && !state.loading) TextButton(onClick = vm::load) { Text("Retry") }
            }
            Spacer(Modifier.height(16.dp))
        }
    }
    confirmRemove?.let { member ->
        AlertDialog(
            onDismissRequest = { confirmRemove = null },
            title = { Text("Remove ${member.displayName.ifEmpty { member.username }}?") },
            text = { Text("They can't edit this playlist anymore.") },
            confirmButton = { TextButton(onClick = { confirmRemove = null; vm.remove(member.username) }) { Text("Remove") } },
            dismissButton = { TextButton(onClick = { confirmRemove = null }) { Text("Cancel") } },
        )
    }
}

@Composable
private fun CollabMemberRow(member: CollabMember, onRemove: (() -> Unit)?, enabled: Boolean) {
    Row(Modifier.fillMaxWidth().padding(vertical = 6.dp), verticalAlignment = Alignment.CenterVertically) {
        val avatar = Modifier.size(36.dp).clip(CircleShape)
        if (member.imageUrl.isNullOrBlank()) {
            Box(avatar, contentAlignment = Alignment.Center) {
                Icon(Icons.Default.Person, null, tint = if (member.isOwner) Green else MaterialTheme.colorScheme.onSurfaceVariant)
            }
        } else {
            AsyncImage(member.imageUrl, null, contentScale = ContentScale.Crop, modifier = avatar)
        }
        Column(Modifier.weight(1f).padding(start = 12.dp)) {
            Text(member.displayName.ifEmpty { member.username } + if (member.isOwner) " (you)" else "",
                maxLines = 1, overflow = TextOverflow.Ellipsis)
            Text(member.permissionLevel.lowercase().replaceFirstChar { it.uppercase() }, style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
        if (onRemove != null) TextButton(onClick = onRemove, enabled = enabled) { Text("Remove", color = MaterialTheme.colorScheme.error) }
    }
}

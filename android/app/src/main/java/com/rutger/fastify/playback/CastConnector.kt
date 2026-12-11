package com.rutger.fastify.playback

import com.rutger.fastify.core.FastifyCore
import com.rutger.fastify.core.RemoteDevice
import com.rutger.fastify.diag.AppLog
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.BufferOverflow
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.mapNotNull
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

data class CastConnectState(
    /** Cast id being connected, null when idle. */
    val connecting: String? = null,
    /** Last failure ("Cast <name>: <message>"), cleared by the next tap. */
    val error: String? = null,
)

/**
 * Device picker tap on a Chromecast: start + log in Spotify's receiver on it
 * ([FastifyCore.castConnect]), wait until it shows up in the Connect cluster, then the normal
 * transfer ([PlayerConnection.transferTo]) takes over.
 */
class CastConnector(
    private val scope: CoroutineScope,
    private val core: () -> FastifyCore,
    private val remote: ConnectRemote,
    private val player: () -> PlayerConnection,
) {
    private val _state = MutableStateFlow(CastConnectState())
    val state: StateFlow<CastConnectState> = _state

    private val _handedOff = MutableSharedFlow<String>(extraBufferCapacity = 1, onBufferOverflow = BufferOverflow.DROP_OLDEST)
    /** Cast name whose Connect device took over the transfer (the picker can close). */
    val handedOff: SharedFlow<String> = _handedOff

    private var job: Job? = null

    fun connect(device: CastDevice) {
        val key = switchKey(device.id)
        if (job?.isActive == true && _state.value.connecting == device.id) return AppLog.i(TAG, "device picker: \"${device.name}\" already connecting, tap ignored")
        AppLog.i(TAG, "device picker: connect \"${device.name}\" (${if (device.isGroup) "group" else device.model.ifEmpty { "no model" }}, ${device.host}:${device.port})")
        job?.let {
            if (it.isActive) AppLog.i(TAG, "previous cast connect cancelled for \"${device.name}\"")
            it.cancel()
        }
        _state.value = CastConnectState(connecting = device.id)
        remote.beginPendingSwitch(key, device.name)
        job = scope.launch {
            val started = System.currentTimeMillis()
            try {
                val id = withContext(Dispatchers.IO) {
                    core().castConnect(device.host, device.port.toUShort(), device.name, device.isGroup)
                }
                AppLog.i(TAG, "\"${device.name}\": Spotify receiver ready in ${System.currentTimeMillis() - started} ms")
                val waitStart = System.currentTimeMillis()
                val found = withTimeoutOrNull(APPEAR_TIMEOUT_MS) {
                    remote.state.mapNotNull { s -> s?.devices?.firstOrNull { it.matches(id, device) } }.first()
                } ?: throw IllegalStateException("not in Connect devices after ${APPEAR_TIMEOUT_MS / 1000} s (device id $id)")
                AppLog.i(TAG, "\"${device.name}\": Connect device appeared after ${System.currentTimeMillis() - waitStart} ms")
                if (remote.switching.value?.to != key) {
                    AppLog.i(TAG, "\"${device.name}\": switch replaced meanwhile, not transferring")
                    _state.value = CastConnectState()
                    return@launch
                }
                remote.endPendingSwitch(key)
                _state.value = CastConnectState()
                AppLog.i(TAG, "\"${device.name}\": transfer to Connect device")
                withContext(Dispatchers.Main) { player().transferTo(found.id) }
                _handedOff.tryEmit(device.name)
            } catch (e: CancellationException) {
                // Only a newer connect() cancels: it replaced the pending switch and state already.
                throw e
            } catch (e: Exception) {
                AppLog.w(TAG, "\"${device.name}\": connect failed after ${System.currentTimeMillis() - started} ms", e)
                remote.endPendingSwitch(key)
                _state.value = CastConnectState(error = "Cast ${device.name}: ${e.message ?: e.javaClass.simpleName}")
            }
        }
    }

    /** Picker closed: drop an old error (a running connect goes on). */
    fun clearError() {
        if (_state.value.error != null) _state.value = _state.value.copy(error = null)
    }

    private fun RemoteDevice.matches(id: String, device: CastDevice) =
        this.id == id || this.id == device.connectId || name.equals(device.name, ignoreCase = true)

    companion object {
        private const val TAG = "Cast"
        private const val APPEAR_TIMEOUT_MS = 15_000L

        /** Placeholder [ConnectRemote.Switch.to] while the Chromecast launches Spotify. */
        fun switchKey(castId: String) = "cast:$castId"
    }
}

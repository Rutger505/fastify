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
    /** Another account uses this device: asks before taking it over ([CastConnector.takeOver]). */
    val confirm: CastInUse? = null,
)

data class CastInUse(val device: CastDevice, val user: String)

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
    private var watch: Job? = null

    fun connect(device: CastDevice) = start(device, takeOver = false)

    /** Confirmed: log in over the other account. */
    fun takeOver() {
        val c = _state.value.confirm ?: return AppLog.i(TAG, "take over: no question open, ignored")
        AppLog.i(TAG, "\"${c.device.name}\": take over from ${c.user} confirmed")
        start(c.device, takeOver = true)
    }

    /** Not confirmed: leave the device to the other account, nothing was sent to it. */
    fun cancelTakeOver() {
        val c = _state.value.confirm ?: return AppLog.i(TAG, "take over cancel: no question open, ignored")
        AppLog.i(TAG, "\"${c.device.name}\": take over from ${c.user} cancelled, left alone")
        _state.value = CastConnectState()
    }

    private fun start(device: CastDevice, takeOver: Boolean) {
        val key = switchKey(device.id)
        if (job?.isActive == true && _state.value.connecting == device.id) return AppLog.i(TAG, "device picker: \"${device.name}\" already connecting, tap ignored")
        AppLog.i(TAG, "device picker: connect \"${device.name}\" (${if (device.isGroup) "group" else device.model.ifEmpty { "no model" }}, ${device.host}:${device.port}${if (takeOver) ", take over" else ""})")
        job?.let {
            if (it.isActive) AppLog.i(TAG, "previous cast connect cancelled for \"${device.name}\"")
            it.cancel()
        }
        _state.value = CastConnectState(connecting = device.id)
        remote.beginPendingSwitch(key, device.name)
        job = scope.launch {
            val started = System.currentTimeMillis()
            try {
                val login = withContext(Dispatchers.IO) {
                    core().castConnect(device.host, device.port.toUShort(), device.name, device.isGroup, takeOver)
                }
                login.inUseBy?.let { user ->
                    AppLog.i(TAG, "\"${device.name}\": in use by $user, asking before taking over (${System.currentTimeMillis() - started} ms)")
                    remote.endPendingSwitch(key)
                    _state.value = CastConnectState(confirm = CastInUse(device, user))
                    return@launch
                }
                val id = login.deviceId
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
                watchAfterHandoff(device, found.id)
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

    /**
     * Diagnostics: logs the cast device's Connect presence and active state for [WATCH_MS] after
     * the handoff; when it leaves, also which apps its receiver runs then (Spotify quit, or only
     * its Connect login?).
     */
    private fun watchAfterHandoff(device: CastDevice, id: String) {
        watch?.cancel()
        val since = System.currentTimeMillis()
        watch = scope.launch {
            var present = true
            var active: Boolean? = null
            withTimeoutOrNull(WATCH_MS) {
                remote.state.collect { s ->
                    // Not registered (dealer reconnecting): the device list means nothing then.
                    if (s == null || !s.ready) return@collect
                    val secs = (System.currentTimeMillis() - since) / 1000
                    val nowPresent = s.devices.any { it.id == id }
                    val nowActive = s.activeDeviceId == id
                    if (nowActive != active) {
                        AppLog.i(TAG, "\"${device.name}\": ${if (nowActive) "active" else "not active"} in Connect ${secs} s after handoff (active ${s.activeDeviceId ?: "none/phone"}, playing ${s.isPlaying})")
                        active = nowActive
                    }
                    if (nowPresent == present) return@collect
                    present = nowPresent
                    if (nowPresent) return@collect AppLog.i(TAG, "\"${device.name}\": back in Connect ${secs} s after handoff")
                    AppLog.i(TAG, "\"${device.name}\": left Connect ${secs} s after handoff (active now ${s.activeDeviceId ?: "none/phone"}, devices ${s.devices.joinToString { it.name }}); checking its receiver")
                    scope.launch(Dispatchers.IO) {
                        // The core logs the status (or why it failed).
                        runCatching { core().castStatus(device.host, device.port.toUShort(), device.name) }
                            .onFailure { AppLog.d(TAG, "\"${device.name}\": receiver status failed: ${it.message}") }
                    }
                }
            }
            AppLog.d(TAG, "\"${device.name}\": handoff watch ended after ${(System.currentTimeMillis() - since) / 1000} s")
        }
    }

    /** Picker closed: drop an old error and an open take-over question (a running connect goes on). */
    fun clearError() {
        _state.value.confirm?.let { AppLog.i(TAG, "\"${it.device.name}\": take-over question dropped (picker closed)") }
        if (_state.value.error != null || _state.value.confirm != null) _state.value = _state.value.copy(error = null, confirm = null)
    }

    private fun RemoteDevice.matches(id: String, device: CastDevice) =
        this.id == id || this.id == device.connectId || name.equals(device.name, ignoreCase = true)

    companion object {
        private const val TAG = "Cast"
        private const val APPEAR_TIMEOUT_MS = 15_000L
        private const val WATCH_MS = 120_000L

        /** Placeholder [ConnectRemote.switching] target while the Chromecast launches Spotify. */
        fun switchKey(castId: String) = "cast:$castId"
    }
}

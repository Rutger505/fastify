package com.rutger.fastify.playback

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.Build
import com.rutger.fastify.core.FastifyCore
import com.rutger.fastify.core.JamBroadcast
import com.rutger.fastify.core.JamBroadcastStatus
import com.rutger.fastify.core.JamJoinRequest
import com.rutger.fastify.core.JamSocialKind
import com.rutger.fastify.data.JamSettings
import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.data.ErrorAutoDismiss
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch

data class JamHostUiState(
    /** Our device's broadcast state (null = not read yet). */
    val broadcast: JamBroadcast? = null,
    /** Pending join requests (Jams that need the host's approval). */
    val requests: List<JamJoinRequest> = emptyList(),
    val busy: Boolean = false,
    val error: String? = null,
)

/**
 * Host side of nearby Jams: "Auto-invite people nearby" (social-connect broadcast, re-applied to
 * every Jam we start when the setting is on), publishing our mDNS token on the Wi-Fi as
 * `_spotify-social-listening._tcp` while broadcasting, and join requests (accept/reject).
 *
 * Pushes come from [FastifyCore.jamSocialWatch]; join request updates also wake a guest waiting
 * for approval ([JamController.approvalUpdate]).
 */
class JamNearbyHost(
    private val context: Context,
    private val scope: CoroutineScope,
    private val core: () -> FastifyCore,
    private val jam: JamController,
    private val settings: JamSettings,
) {
    private val _state = MutableStateFlow(JamHostUiState())
    val state: StateFlow<JamHostUiState> = _state
    private val errorDismiss = ErrorAutoDismiss(scope, _state, TAG, { it.error }) { it.copy(error = null) }

    private val _banner = MutableStateFlow<JamJoinRequest?>(null)
    /** Newest join request to show as an in-app banner; [dismissBanner] hides it. */
    val banner: StateFlow<JamJoinRequest?> = _banner

    private var watcher: Job? = null
    private var hostedSession: String? = null

    private val nsd by lazy { context.getSystemService(NsdManager::class.java) }
    private var registration: NsdManager.RegistrationListener? = null
    private var publishedToken: String? = null

    /** Follow pushes and our hosted Jam for the app's lifetime; call with [JamController.startWatching]. */
    @Synchronized
    fun startWatching() {
        if (watcher?.isActive == true) return
        watcher = scope.launch(Dispatchers.IO) {
            launch {
                jam.state.map { s -> s.jam?.takeIf { it.isHost }?.sessionId }.distinctUntilChanged().collect { onHosting(it) }
            }
            var version = 0uL
            var failures = 0
            while (isActive) {
                runCatching { core().jamSocialWatch(version) }
                    .onSuccess { e ->
                        failures = 0
                        if (e.version == version) return@onSuccess
                        version = e.version
                        when (e.kind) {
                            JamSocialKind.BROADCAST_STATUS -> e.broadcast?.let { setBroadcast(it) } // logs a status change
                            JamSocialKind.JOIN_REQUESTS -> {
                                AppLog.i(TAG, "push join requests ${e.joinRequestStatus.ifEmpty { "-" }}: ${e.joinRequests?.size ?: 0} pending")
                                e.joinRequests?.let { if (hostedSession != null) setRequests(it) }
                                jam.approvalUpdate(e.joinRequestStatus)
                            }
                            JamSocialKind.NONE -> AppLog.d(TAG, "social watch: version $version without a push kind")
                        }
                    }
                    .onFailure { e ->
                        if (e is CancellationException) throw e
                        AppLog.w(TAG, "social watch failed", e, repeated = true)
                        delay(2_000L shl failures.coerceAtMost(4))
                        failures++
                    }
            }
        }
    }

    private suspend fun onHosting(sessionId: String?) {
        val was = hostedSession
        hostedSession = sessionId
        if (sessionId == null) {
            if (was != null) AppLog.i(TAG, "no longer hosting: dropping broadcast state and join requests")
            _state.value = JamHostUiState()
            _banner.value = null
            syncPublish()
            return
        }
        AppLog.i(TAG, "hosting Jam $sessionId, auto-invite setting ${if (settings.autoInvite.value) "on" else "off"}")
        val status = readStatus() ?: return
        val on = status.status == JamBroadcastStatus.ON
        if (settings.autoInvite.value && !on) {
            AppLog.i(TAG, "re-applying auto-invite to the new Jam")
            apply(true)
        }
    }

    /** Re-read broadcast + requests (Jam sheet opened as host). */
    fun refresh() {
        if (hostedSession == null) return
        scope.launch(Dispatchers.IO) { readStatus() }
    }

    /** Permission dialog answered: publish now if broadcasting. */
    fun onPermissionResult(granted: Boolean) {
        if (!granted) return
        if (_state.value.error?.contains("permission") == true) _state.value = _state.value.copy(error = null)
        syncPublish()
    }

    /** "Auto-invite people nearby" switch: remembered for later Jams and applied to the current one. */
    fun setAutoInvite(on: Boolean) {
        settings.setAutoInvite(on)
        if (hostedSession == null) return AppLog.d(TAG, "auto-invite saved, not hosting: applied on the next Jam")
        scope.launch(Dispatchers.IO) { apply(on) }
    }

    private suspend fun apply(on: Boolean) {
        _state.value = _state.value.copy(busy = true, error = null)
        try {
            core().jamSetBroadcast(on)
            _state.value = _state.value.copy(busy = false)
            readStatus()
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            AppLog.w(TAG, "set broadcast ${if (on) "on" else "off"} failed", e)
            _state.value = _state.value.copy(busy = false, error = "Auto-invite: ${describe(e)}")
            errorDismiss.arm()
        }
    }

    private suspend fun readStatus(): JamBroadcast? = try {
        val s = core().jamStatus("")
        if (hostedSession != null) {
            setBroadcast(s.broadcast)
            setRequests(s.joinRequests)
        }
        s.broadcast
    } catch (e: CancellationException) {
        throw e
    } catch (e: Exception) {
        AppLog.w(TAG, "Jam status failed", e)
        _state.value = _state.value.copy(error = "Jam status: ${describe(e)}")
        errorDismiss.arm()
        null
    }

    private fun setBroadcast(b: JamBroadcast) {
        val old = _state.value.broadcast
        if (old?.status != b.status) AppLog.i(TAG, "broadcast ${old?.status ?: "unknown"} -> ${b.status}")
        else AppLog.d(TAG, "broadcast still ${b.status}")
        _state.value = _state.value.copy(broadcast = b)
        syncPublish()
    }

    private fun setRequests(requests: List<JamJoinRequest>) {
        val known = _state.value.requests.map { it.username }.toSet()
        val fresh = requests.filter { it.username !in known }
        for (r in fresh) AppLog.i(TAG, "join request from ${r.username} (${r.playbackControl}, ${r.joinType})")
        _state.value = _state.value.copy(requests = requests)
        if (fresh.isNotEmpty()) _banner.value = fresh.last()
        else if (_banner.value?.let { b -> requests.none { it.username == b.username } } == true) _banner.value = null
    }

    fun dismissBanner() { _banner.value = null }

    fun accept(username: String) = answer("accept join request", username) { core().jamAcceptJoinRequest(username) }
    fun reject(username: String) = answer("reject join request", username) { core().jamRejectJoinRequest(username) }
    fun rejectAll() = answer("reject all join requests", null) { core().jamRejectAllJoinRequests() }

    private fun answer(label: String, username: String?, call: suspend () -> Unit) {
        if (_banner.value?.username == username || username == null) _banner.value = null
        _state.value = _state.value.copy(busy = true, error = null)
        scope.launch(Dispatchers.IO) {
            try {
                call()
                AppLog.i(TAG, "$label${username?.let { " from $it" } ?: ""}: done")
                val left = if (username == null) emptyList() else _state.value.requests.filter { it.username != username }
                _state.value = _state.value.copy(busy = false, requests = left)
                jam.refresh() // an accepted guest shows up as a member
            } catch (e: CancellationException) {
                throw e
            } catch (e: Exception) {
                AppLog.w(TAG, "$label failed", e)
                _state.value = _state.value.copy(busy = false, error = "${label.replaceFirstChar { it.uppercase() }}: ${describe(e)}")
                errorDismiss.arm()
            }
        }
    }

    /**
     * Publish our mDNS token while hosting with broadcast on, like Spotify. The registration lives
     * in the system's mDNS daemon, which drops it when this process dies.
     */
    @Synchronized
    private fun syncPublish() {
        val b = _state.value.broadcast
        val want = b?.mdnsToken?.takeIf { hostedSession != null && b.status == JamBroadcastStatus.ON && it.isNotBlank() }
        if (want == publishedToken) return
        registration?.let { l ->
            runCatching { nsd.unregisterService(l) }.onFailure { AppLog.d(TAG, "unregister mDNS: ${it.message}") }
            AppLog.i(TAG, "stopped publishing the Jam on the Wi-Fi")
        }
        registration = null
        publishedToken = null
        if (want == null) return
        if (!NearbyJamScanner.localNetworkGranted(context)) {
            AppLog.w(TAG, "not publishing the Jam on the Wi-Fi: no local network permission")
            _state.value = _state.value.copy(error = "Wi-Fi invite needs the Nearby devices permission")
            errorDismiss.arm()
            return
        }
        val info = NsdServiceInfo().apply {
            serviceName = "Fastify ${Build.MODEL}"
            serviceType = NearbyJamScanner.SOCIAL_SERVICE
            // Nothing listens there: browsers only read the TXT token. Any valid port does.
            port = MDNS_PORT
            setAttribute("token", want)
        }
        val listener = object : NsdManager.RegistrationListener {
            override fun onServiceRegistered(info: NsdServiceInfo) { AppLog.i(TAG, "publishing the Jam on the Wi-Fi as \"${info.serviceName}\"") }
            override fun onRegistrationFailed(info: NsdServiceInfo, errorCode: Int) {
                AppLog.w(TAG, "publishing the Jam on the Wi-Fi failed: NSD error $errorCode")
                _state.value = _state.value.copy(error = "Wi-Fi invite: NSD error $errorCode")
                errorDismiss.arm()
            }
            override fun onServiceUnregistered(info: NsdServiceInfo) { AppLog.d(TAG, "mDNS service unregistered") }
            override fun onUnregistrationFailed(info: NsdServiceInfo, errorCode: Int) { AppLog.d(TAG, "mDNS unregister failed: NSD error $errorCode") }
        }
        runCatching { nsd.registerService(info, NsdManager.PROTOCOL_DNS_SD, listener) }
            .onSuccess { registration = listener; publishedToken = want }
            .onFailure {
                AppLog.w(TAG, "publishing the Jam on the Wi-Fi not started", it)
                _state.value = _state.value.copy(error = "Wi-Fi invite: ${describe(it)}")
                errorDismiss.arm()
            }
    }

    private fun describe(e: Throwable) = "${e.javaClass.simpleName}: ${e.message}"

    private companion object {
        const val TAG = "JamHost"
        const val MDNS_PORT = 57621
    }
}

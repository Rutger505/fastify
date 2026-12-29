package com.rutger.fastify.playback

import android.content.Context
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.os.Build
import android.os.SystemClock
import com.rutger.fastify.core.FastifyCore
import com.rutger.fastify.core.JamBroadcast
import com.rutger.fastify.core.JamBroadcastStatus
import com.rutger.fastify.core.JamJoinRequest
import com.rutger.fastify.core.JamSocialKind
import com.rutger.fastify.data.JamSettings
import com.rutger.fastify.diag.AppLog
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicLong

data class JamHostUiState(
    /**
     * Broadcast state of the device our Jam plays on, as Spotify last pushed it (read once when
     * there's no push yet). A Jam on a Chromecast reports the Chromecast's (isThisDevice false).
     * Null = not known yet.
     */
    val broadcast: JamBroadcast? = null,
    /** Auto-invite state asked for and not confirmed by Spotify's push yet (null: nothing pending). */
    val pending: Boolean? = null,
    /** Pending join requests (Jams that need the host's approval). */
    val requests: List<JamJoinRequest> = emptyList(),
    /** Join request answer in flight. */
    val busy: Boolean = false,
    val error: String? = null,
)

/**
 * Host side of nearby Jams: "Auto-invite people nearby" (social-connect broadcast, re-applied to
 * every Jam we start when the setting is on), publishing our mDNS token on the Wi-Fi as
 * `_spotify-social-listening._tcp` while broadcasting, and join requests (accept/reject).
 *
 * Broadcast: Spotify's broadcast_status_update push is the source of truth. Taps only queue an
 * intent: one request at a time, latest intent wins, the switch shows it as pending until the
 * push confirms it (or [CONFIRM_MS] passes). jam_status reads lag behind the push (they flipped
 * a confirmed OFF back to ON), so they only fill in when no push is recent. The broadcast follows
 * the device the Jam plays on: when it moves (phone <-> Chromecast), Spotify pushes that device's
 * state; the saved choice is re-applied to it once per Jam and device, never fought over.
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

    private val _banner = MutableStateFlow<JamJoinRequest?>(null)
    /** Newest join request to show as an in-app banner; [dismissBanner] hides it. */
    val banner: StateFlow<JamJoinRequest?> = _banner

    private var watcher: Job? = null
    @Volatile private var hostedSession: String? = null

    /** Auto-invite request: [deviceId] "" = this phone. */
    private data class Intent(val seq: Long, val on: Boolean, val deviceId: String, val deviceName: String, val source: String)

    private val intents = Channel<Intent>(Channel.CONFLATED)
    private val intentSeq = AtomicLong()
    /** Request sent and not settled yet (confirmed, contradicted or timed out). */
    @Volatile private var inFlight: Intent? = null
    /** Every broadcast push, numbered: the worker waits for one newer than its request. */
    private val pushes = MutableStateFlow<Pair<Long, JamBroadcast>?>(null)
    @Volatile private var lastPushAt = 0L
    /** "<session>/<device>" the saved choice was re-applied to: once each, so we never fight Spotify. */
    private val reapplied = ConcurrentHashMap.newKeySet<String>()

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
            launch { for (i in intents) send(i) }
            var version = 0uL
            var failures = 0
            while (isActive) {
                runCatching { core().jamSocialWatch(version) }
                    .onSuccess { e ->
                        failures = 0
                        if (e.version == version) return@onSuccess
                        version = e.version
                        when (e.kind) {
                            JamSocialKind.BROADCAST_STATUS -> e.broadcast?.let { onPush(it) }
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
        reapplied.clear()
        if (sessionId == null) {
            if (was != null) AppLog.i(TAG, "no longer hosting: dropping broadcast state and join requests")
            _state.value = JamHostUiState()
            _banner.value = null
            syncPublish()
            return
        }
        val b = _state.value.broadcast
        AppLog.i(TAG, "hosting Jam $sessionId, auto-invite setting ${if (settings.autoInvite.value) "on" else "off"}" +
            "${if (settings.autoInviteChosen) "" else " (never chosen: Spotify's default stays)"}, broadcast " +
            (b?.let { "${it.status} on ${deviceLabel(it)}" } ?: "not known yet"))
        readStatus()
        syncPublish()
        reapply("new Jam")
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

    /**
     * "Auto-invite people nearby" switch: remembered for later Jams and asked for the device the
     * Jam plays on. Shown as pending at once; rapid taps collapse into the last one.
     */
    fun setAutoInvite(on: Boolean, source: String) {
        settings.setAutoInvite(on)
        if (hostedSession == null) return AppLog.d(TAG, "auto-invite saved, not hosting: applied on the next Jam")
        val target = target()
        AppLog.d(TAG, "auto-invite ${onOff(on)} tapped ($source) for ${target.second.ifEmpty { "this phone" }}")
        _state.update { it.copy(pending = on, error = null) }
        intents.trySend(Intent(intentSeq.incrementAndGet(), on, target.first, target.second, source))
    }

    /** Device the broadcast is reported for: (id, name), ("", "") = this phone. */
    private fun target(): Pair<String, String> {
        val b = _state.value.broadcast
        return if (b == null || b.isThisDevice || b.deviceId.isBlank()) "" to "" else b.deviceId to b.deviceName
    }

    private fun matches(b: JamBroadcast, i: Intent) = if (i.deviceId.isEmpty()) b.isThisDevice else b.deviceId == i.deviceId

    /** One request at a time: send, then wait for Spotify's push about that device. */
    private suspend fun send(i: Intent) {
        val label = "auto-invite ${onOff(i.on)} for ${i.deviceName.ifEmpty { "this phone" }} (${i.source})"
        if (hostedSession == null) {
            AppLog.d(TAG, "$label dropped: no longer hosting")
            return settle(i, null)
        }
        val cur = _state.value.broadcast
        if (cur != null && matches(cur, i) && (cur.status == JamBroadcastStatus.ON) == i.on) {
            AppLog.d(TAG, "$label: Spotify already reports ${cur.status}, nothing to send")
            return settle(i, null)
        }
        val before = pushes.value?.first ?: 0L
        inFlight = i
        try {
            core().jamSetBroadcast(i.on, i.deviceId, i.deviceName)
        } catch (e: CancellationException) {
            inFlight = null
            throw e
        } catch (e: Exception) {
            AppLog.w(TAG, "$label failed", e)
            return settle(i, "Auto-invite: ${describe(e)}")
        }
        val want = if (i.on) JamBroadcastStatus.ON else JamBroadcastStatus.OFF
        val confirmed = withTimeoutOrNull(CONFIRM_MS) {
            pushes.first { p -> p != null && p.first > before && matches(p.second, i) && p.second.status == want }
        }
        if (confirmed != null) {
            AppLog.i(TAG, "$label: confirmed by Spotify")
            return settle(i, null)
        }
        // No matching push: the last one about that device (if any) is the truth, else read ours once.
        val pushed = pushes.value?.takeIf { it.first > before && matches(it.second, i) }?.second
        val actual = pushed ?: if (i.deviceId.isEmpty()) runCatching { core().jamStatus("").broadcast }.getOrNull() else null
        when {
            actual?.status == want -> {
                AppLog.i(TAG, "$label: confirmed by re-read (no push in ${CONFIRM_MS / 1000} s)")
                if (pushed == null) applyBroadcast(actual, "re-read after request")
                settle(i, null)
            }
            actual != null -> {
                AppLog.w(TAG, "$label: Spotify still reports ${actual.status}${if (pushed == null) " (re-read)" else ""}, showing that")
                if (pushed == null) applyBroadcast(actual, "re-read after request")
                settle(i, "Auto-invite: asked ${onOff(i.on)}, Spotify reports ${actual.status} for ${deviceLabel(actual)}")
            }
            else -> {
                AppLog.w(TAG, "$label: no confirmation from Spotify in ${CONFIRM_MS / 1000} s")
                settle(i, "Auto-invite: no confirmation from Spotify for ${i.deviceName.ifEmpty { "this phone" }}")
            }
        }
    }

    /** Request done: drop pending unless a newer tap is queued (it shows its own pending state). */
    private fun settle(i: Intent, error: String?) {
        inFlight = null
        val latest = i.seq >= intentSeq.get()
        _state.update { s -> s.copy(pending = if (latest) null else s.pending, error = error ?: s.error.takeUnless { latest && it?.startsWith("Auto-invite") == true }) }
    }

    private fun onPush(b: JamBroadcast) {
        lastPushAt = SystemClock.elapsedRealtime()
        pushes.update { (it?.first ?: 0L) + 1 to b }
        val old = _state.value.broadcast
        applyBroadcast(b, "push")
        val moved = old != null && old.isThisDevice != b.isThisDevice || old != null && !b.isThisDevice && old.deviceId != b.deviceId
        if (moved && hostedSession != null) reapply("Jam moved to ${deviceLabel(b)}")
    }

    private suspend fun readStatus() {
        val s = try {
            core().jamStatus("")
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            AppLog.w(TAG, "Jam status failed", e)
            _state.update { it.copy(error = "Jam status: ${describe(e)}") }
            return
        }
        if (hostedSession == null) return
        setRequests(s.joinRequests)
        val cur = _state.value.broadcast
        val sincePush = SystemClock.elapsedRealtime() - lastPushAt
        when {
            inFlight != null || _state.value.pending != null ->
                AppLog.d(TAG, "jam_status broadcast ${s.broadcast.status} ignored: auto-invite request pending")
            lastPushAt > 0 && sincePush < READ_STALE_MS ->
                AppLog.d(TAG, "jam_status broadcast ${s.broadcast.status} ignored: push ${sincePush / 1000} s ago is newer")
            cur != null && !cur.isThisDevice && cur.deviceId.isNotBlank() ->
                AppLog.d(TAG, "jam_status broadcast ${s.broadcast.status} (this phone) ignored: the Jam's broadcast is on ${deviceLabel(cur)}")
            else -> applyBroadcast(s.broadcast, "read")
        }
    }

    private fun applyBroadcast(b: JamBroadcast, from: String) {
        val old = _state.value.broadcast
        val hosting = hostedSession != null
        val sameDevice = old != null && old.isThisDevice == b.isThisDevice && (b.isThisDevice || old.deviceId == b.deviceId)
        val line = when {
            old == null -> "broadcast unknown -> ${b.status} on ${deviceLabel(b)} ($from)"
            !sameDevice -> "broadcast now reported for ${deviceLabel(b)}: ${b.status} (was ${old.status} on ${deviceLabel(old)}; $from)"
            old.status != b.status -> "broadcast ${old.status} -> ${b.status} on ${deviceLabel(b)} ($from)"
            else -> null
        }
        val pending = _state.value.pending
        val note = if (pending != null && line != null) ", request for ${onOff(pending)} pending" else ""
        when {
            line == null -> AppLog.d(TAG, "broadcast still ${b.status} on ${deviceLabel(b)} ($from)")
            hosting -> AppLog.i(TAG, line + note)
            else -> AppLog.d(TAG, "$line, not hosting")
        }
        _state.update { it.copy(broadcast = b) }
        syncPublish()
    }

    /**
     * Saved choice onto the device the Jam's broadcast is on, once per Jam and device: Spotify
     * resets it when playback moves (phone <-> Chromecast). Never chosen: Spotify's default stays.
     */
    private fun reapply(why: String) {
        val session = hostedSession ?: return
        val b = _state.value.broadcast ?: return AppLog.d(TAG, "re-apply ($why): broadcast not known yet")
        if (!settings.autoInviteChosen) return AppLog.d(TAG, "re-apply ($why): auto-invite never chosen, ${b.status} stays")
        val want = settings.autoInvite.value
        val on = b.status == JamBroadcastStatus.ON
        if (b.status == JamBroadcastStatus.UNAVAILABLE || b.status == JamBroadcastStatus.UNKNOWN) {
            return AppLog.d(TAG, "re-apply ($why): ${b.status} on ${deviceLabel(b)}, nothing to set")
        }
        if (on == want) return AppLog.d(TAG, "re-apply ($why): ${deviceLabel(b)} already ${b.status}")
        val key = "$session/${if (b.isThisDevice) "me" else b.deviceId}"
        if (!reapplied.add(key)) {
            return AppLog.i(TAG, "auto-invite: ${deviceLabel(b)} reports ${b.status} again after we set it ${onOff(want)} once; leaving it ($why)")
        }
        AppLog.i(TAG, "re-applying auto-invite ${onOff(want)} to ${deviceLabel(b)} ($why; Spotify reports ${b.status})")
        val (id, name) = if (b.isThisDevice || b.deviceId.isBlank()) "" to "" else b.deviceId to b.deviceName
        _state.update { it.copy(pending = want) }
        intents.trySend(Intent(intentSeq.incrementAndGet(), want, id, name, "re-apply: $why"))
    }

    private fun deviceLabel(b: JamBroadcast) = when {
        b.isThisDevice -> "this phone"
        b.deviceId.isBlank() -> "an unnamed device"
        else -> "\"${b.deviceName.ifBlank { b.deviceId }}\""
    }

    private fun onOff(on: Boolean) = if (on) "on" else "off"

    private fun setRequests(requests: List<JamJoinRequest>) {
        val known = _state.value.requests.map { it.username }.toSet()
        val fresh = requests.filter { it.username !in known }
        for (r in fresh) AppLog.i(TAG, "join request from ${r.username} (${r.playbackControl}, ${r.joinType})")
        _state.value = _state.value.copy(requests = requests)
        if (fresh.isNotEmpty()) _banner.value = fresh.last()
        else if (_banner.value?.let { b -> requests.none { it.username == b.username } } == true) _banner.value = null
    }

    fun dismissBanner() {
        _banner.value = null
        AppLog.i(TAG, "join request banner dismissed")
    }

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
            }
            override fun onServiceUnregistered(info: NsdServiceInfo) { AppLog.d(TAG, "mDNS service unregistered") }
            override fun onUnregistrationFailed(info: NsdServiceInfo, errorCode: Int) { AppLog.d(TAG, "mDNS unregister failed: NSD error $errorCode") }
        }
        runCatching { nsd.registerService(info, NsdManager.PROTOCOL_DNS_SD, listener) }
            .onSuccess { registration = listener; publishedToken = want }
            .onFailure {
                AppLog.w(TAG, "publishing the Jam on the Wi-Fi not started", it)
                _state.value = _state.value.copy(error = "Wi-Fi invite: ${describe(it)}")
            }
    }

    private fun describe(e: Throwable) = "${e.javaClass.simpleName}: ${e.message}"

    private companion object {
        const val TAG = "JamHost"
        /** Wait for Spotify's push after a broadcast request. */
        const val CONFIRM_MS = 5_000L
        /** A jam_status read this soon after a push is older than the push (it lags). */
        const val READ_STALE_MS = 15_000L
        const val MDNS_PORT = 57621
    }
}

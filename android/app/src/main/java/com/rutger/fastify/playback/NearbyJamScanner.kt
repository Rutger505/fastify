package com.rutger.fastify.playback

import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.net.ConnectivityManager
import android.net.Network
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.net.wifi.WifiManager
import com.rutger.fastify.core.FastifyCore
import com.rutger.fastify.core.JamToken
import com.rutger.fastify.core.NearbyJam
import com.rutger.fastify.core.RemoteState
import com.rutger.fastify.data.JamSettings
import com.rutger.fastify.diag.AppLog
import java.net.Inet4Address
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executor
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.channels.BufferOverflow
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import okhttp3.OkHttpClient
import okhttp3.Request
import org.json.JSONObject

data class NearbyUiState(
    /** Jams behind what discovery found right now. */
    val jams: List<NearbyJam> = emptyList(),
    /** Discovery running (foreground, setting on, not in a Jam). */
    val active: Boolean = false,
    /** Last resolve error, cleared by the next good one. */
    val error: String? = null,
    /** A Nearby devices permission is missing: local network (Android 17+: own Connect devices only) or Bluetooth (no social radar). */
    val needsPermission: Boolean = false,
)

/**
 * Guest side of nearby Jams, like Spotify's device picker: collects tokens and resolves them to
 * joinable Jams ([FastifyCore.jamResolve]).
 *
 * Tokens: Connect device ids of our cluster that aren't active (CONNECT), speakers on the LAN via
 * zeroconf `_spotify-connect._tcp` getInfo deviceID (CONNECT), Jam hosts publishing
 * `_spotify-social-listening._tcp` TXT token (MDNS), plus whatever [onToken] is fed (Bluetooth
 * social radar, `spotify:nearbyjaminvite:` links).
 *
 * Runs while the app is visible, the setting is on and we're not in a Jam: resolves on token
 * changes (debounced), every [POLL_MS] (faster while the device picker / Jam sheet is open,
 * [setBoost]) and on network changes. NSD and the getInfo calls need ACCESS_LOCAL_NETWORK from
 * Android 17 (target 37; NEARBY_WIFI_DEVICES isn't involved); without it only cluster devices are
 * resolved. The multicast lock is held only while discovering.
 */
class NearbyJamScanner(
    private val context: Context,
    private val scope: CoroutineScope,
    private val core: () -> FastifyCore,
    private val http: () -> OkHttpClient,
    private val settings: JamSettings,
    private val foreground: StateFlow<Boolean>,
    private val loggedIn: StateFlow<Boolean>,
    private val cluster: StateFlow<RemoteState?>,
    private val jam: StateFlow<JamUiState>,
) {
    private val _state = MutableStateFlow(NearbyUiState())
    val state: StateFlow<NearbyUiState> = _state

    private val _nudge = MutableStateFlow<NearbyJam?>(null)
    /** Newly found Jam to offer ("Join X's Jam?"); cleared by [dismissNudge] or when it's gone. */
    val nudge: StateFlow<NearbyJam?> = _nudge

    private val _notices = MutableSharedFlow<String>(extraBufferCapacity = 4, onBufferOverflow = BufferOverflow.DROP_OLDEST)
    /** One-off messages for a toast (invite link that leads nowhere). */
    val notices: SharedFlow<String> = _notices
    /** Invite tokens ([onToken] invite) not answered yet by a resolve. */
    private val pendingInvites = ConcurrentHashMap.newKeySet<String>()

    private val prefs = context.getSharedPreferences("nearby_jam", Context.MODE_PRIVATE)
    /** Join tokens the user said "Not now" to (persisted, capped). */
    private val dismissed = LinkedHashSet(prefs.getStringSet(KEY_DISMISSED, emptySet()).orEmpty())

    /** NSD service key -> CONNECT device id (getInfo) / MDNS token (TXT). */
    private val lanDevices = ConcurrentHashMap<String, String>()
    private val socialTokens = ConcurrentHashMap<String, String>()
    /** Fed from outside ([onToken]): token -> (method, last seen ms, invite). */
    private data class External(val method: String, val seenAt: Long, val invite: Boolean)
    private val external = ConcurrentHashMap<String, External>()

    private val triggers = Channel<Boolean>(Channel.CONFLATED) // true = resolve even if tokens are unchanged
    private val boosts = ConcurrentHashMap.newKeySet<String>()
    private val forced = MutableStateFlow(false)
    private var loop: Job? = null
    private var resolver: Job? = null
    private var lastTokens: Set<JamToken>? = null

    private val nsd by lazy { context.getSystemService(NsdManager::class.java) }
    private val wifi by lazy { context.getSystemService(WifiManager::class.java) }
    private val multicast by lazy { wifi.createMulticastLock("fastify-nearby-jam").apply { setReferenceCounted(false) } }
    private val connectivity by lazy { context.getSystemService(ConnectivityManager::class.java) }
    private val nsdExecutor = Executor { scope.launch(Dispatchers.IO) { it.run() } }
    private val browsers = mutableListOf<NsdManager.DiscoveryListener>()
    private val infoCallbacks = ConcurrentHashMap<String, NsdManager.ServiceInfoCallback>()
    private var networkCallback: ConnectivityManager.NetworkCallback? = null

    /** getInfo goes to speakers on the LAN: short timeouts, a dead one mustn't hold up the scan. */
    private val lanHttp by lazy {
        http().newBuilder().connectTimeout(2, TimeUnit.SECONDS).readTimeout(2, TimeUnit.SECONDS).callTimeout(4, TimeUnit.SECONDS).build()
    }

    /** Start following app state; call once. */
    fun start() {
        if (loop != null) return
        _state.value = _state.value.copy(needsPermission = missingNearbyPermissions(context).isNotEmpty())
        loop = scope.launch {
            combine(settings.nearby, foreground, loggedIn, jam, forced) { on, fg, li, j, force ->
                when {
                    !on -> "setting off"
                    !li -> "logged out"
                    !fg -> "app in background"
                    !j.loaded -> "Jam state not read yet"
                    j.jam != null && !force -> "already in a Jam"
                    else -> null
                }
            }.distinctUntilChanged().collect { reason ->
                if (reason == null) activate() else deactivate(reason)
            }
        }
        // A cluster change (device appears, active device moves) changes the CONNECT tokens.
        scope.launch {
            cluster.collect { if (_state.value.active) triggers.trySend(false) }
        }
    }

    /**
     * Token found outside the scanner, e.g. Bluetooth social radar ([METHOD_SOCIAL_RADAR]) or a
     * `spotify:nearbyjaminvite:<token>` link ([invite] = offer it even without Spotify's nudge flag).
     * Kept [EXTERNAL_TTL_MS] after the last call. Resolved on the next (debounced) scan.
     */
    fun onToken(token: String, discoveryMethod: String, invite: Boolean = false) {
        val t = token.trim()
        if (t.isEmpty()) return AppLog.d(TAG, "token from $discoveryMethod ignored: empty")
        val was = external.put(t, External(discoveryMethod, System.currentTimeMillis(), invite || external[t]?.invite == true))
        if (was == null) AppLog.d(TAG, "token from $discoveryMethod added${if (invite) " (invite)" else ""}")
        if (invite) { pendingInvites.add(t); undismissFor(t) }
        if (!_state.value.active) AppLog.d(TAG, "token from $discoveryMethod kept, scanner inactive")
        triggers.trySend(false)
    }

    /** Device picker / Jam sheet open: resolve now and poll faster while any boost is on. */
    fun setBoost(reason: String, on: Boolean) {
        val changed = if (on) boosts.add(reason) else boosts.remove(reason)
        if (on && changed) triggers.trySend(true)
    }

    /** "Not now" on the nudge: don't offer this Jam again. */
    fun dismissNudge(joinToken: String) {
        synchronized(dismissed) {
            dismissed.add(joinToken)
            while (dismissed.size > MAX_DISMISSED) dismissed.remove(dismissed.first())
            prefs.edit().putStringSet(KEY_DISMISSED, HashSet(dismissed)).apply()
        }
        if (_nudge.value?.joinToken == joinToken) _nudge.value = null
        AppLog.i(TAG, "nudge dismissed")
    }

    /** Joining (or opened from the picker): stop offering it without remembering a dismissal. */
    fun clearNudge() { _nudge.value = null }

    /** Debug builds: scan while in a Jam too (resolve is read-only), for emulator tests on an account in a Jam. */
    fun forceWhileInJam(on: Boolean) {
        AppLog.i(TAG, "debug: scan while in a Jam ${if (on) "on" else "off"}")
        forced.value = on
    }

    /** Nearby devices dialog answered (device picker, Jam sheet, Settings): start LAN discovery if granted now. */
    fun onPermissionResult(results: Map<String, Boolean>) {
        AppLog.i(TAG, "nearby permissions: ${results.entries.joinToString { "${it.key.substringAfterLast('.')} ${if (it.value) "granted" else "denied"}" }}")
        _state.value = _state.value.copy(needsPermission = missingNearbyPermissions(context).isNotEmpty())
        if (results[LOCAL_NETWORK_PERMISSION] == true) onNetworkChange("permission granted")
    }

    @Synchronized
    private fun activate() {
        if (_state.value.active) return
        _state.value = _state.value.copy(active = true)
        AppLog.i(TAG, "discovery start${if (localNetworkGranted(context)) "" else " (no local network permission: own Connect devices only)"}")
        startNsd()
        currentNetwork = null
        val cb = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                val was = currentNetwork
                currentNetwork = network
                // Registering reports the current network right away: not a change.
                if (was != null && was != network) onNetworkChange("network switched")
            }
            override fun onLost(network: Network) { AppLog.d(TAG, "network lost") }
        }
        runCatching { connectivity.registerDefaultNetworkCallback(cb) }
            .onSuccess { networkCallback = cb }
            .onFailure { AppLog.w(TAG, "network callback not registered", it) }
        resolver = scope.launch(Dispatchers.IO) { resolveLoop() }
        triggers.trySend(true)
    }

    @Synchronized
    private fun deactivate(reason: String) {
        if (!_state.value.active) return AppLog.d(TAG, "inactive: $reason")
        AppLog.i(TAG, "discovery stop: $reason")
        resolver?.cancel()
        resolver = null
        networkCallback?.let { runCatching { connectivity.unregisterNetworkCallback(it) } }
        networkCallback = null
        stopNsd()
        lastTokens = null
        val had = _state.value.jams
        if (had.isNotEmpty()) AppLog.d(TAG, "dropping ${had.size} nearby Jams ($reason)")
        _state.value = NearbyUiState(needsPermission = missingNearbyPermissions(context).isNotEmpty())
        _nudge.value = null
    }

    @Volatile private var currentNetwork: Network? = null

    /** New default network (or permission granted): browse again and resolve right away. */
    private fun onNetworkChange(what: String) {
        AppLog.d(TAG, "$what: restarting discovery")
        scope.launch(Dispatchers.IO) {
            synchronized(this@NearbyJamScanner) {
                if (!_state.value.active) return@launch
                stopNsd()
                startNsd()
            }
            triggers.trySend(true)
        }
    }

    // --- NSD ---

    private fun startNsd() {
        val allowed = localNetworkGranted(context)
        _state.value = _state.value.copy(needsPermission = missingNearbyPermissions(context).isNotEmpty())
        if (!allowed) return AppLog.d(TAG, "no local network permission: skipping mDNS discovery")
        runCatching { multicast.acquire() }.onFailure { AppLog.w(TAG, "multicast lock failed", it) }
        browse(CONNECT_SERVICE) { key, info -> onConnectService(key, info) }
        browse(SOCIAL_SERVICE) { key, info -> onSocialService(key, info) }
    }

    private fun stopNsd() {
        for (l in browsers) runCatching { nsd.stopServiceDiscovery(l) }.onFailure { AppLog.d(TAG, "stop discovery: ${it.message}") }
        browsers.clear()
        for (cb in infoCallbacks.values) runCatching { nsd.unregisterServiceInfoCallback(cb) }
        infoCallbacks.clear()
        lanDevices.clear()
        socialTokens.clear()
        runCatching { if (multicast.isHeld) multicast.release() }
    }

    private fun browse(type: String, onInfo: (String, NsdServiceInfo) -> Unit) {
        val listener = object : NsdManager.DiscoveryListener {
            override fun onDiscoveryStarted(serviceType: String) { AppLog.d(TAG, "browsing $type") }
            override fun onDiscoveryStopped(serviceType: String) { AppLog.d(TAG, "stopped browsing $type") }
            override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) {
                AppLog.w(TAG, "browse $type failed to start: NSD error $errorCode", repeated = true)
            }
            override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) {
                AppLog.d(TAG, "browse $type failed to stop: NSD error $errorCode")
            }
            override fun onServiceFound(info: NsdServiceInfo) {
                val key = "$type/${info.serviceName}"
                if (infoCallbacks.containsKey(key)) return
                AppLog.d(TAG, "found $type service \"${info.serviceName}\"")
                val cb = object : NsdManager.ServiceInfoCallback {
                    override fun onServiceInfoCallbackRegistrationFailed(errorCode: Int) {
                        infoCallbacks.remove(key)
                        AppLog.d(TAG, "resolve \"${info.serviceName}\" failed: NSD error $errorCode")
                    }
                    override fun onServiceUpdated(updated: NsdServiceInfo) { onInfo(key, updated) }
                    override fun onServiceLost() { forget(key, "lost") }
                    override fun onServiceInfoCallbackUnregistered() {}
                }
                infoCallbacks[key] = cb
                runCatching { nsd.registerServiceInfoCallback(info, nsdExecutor, cb) }.onFailure {
                    infoCallbacks.remove(key)
                    AppLog.d(TAG, "resolve \"${info.serviceName}\" not started: ${it.message}")
                }
            }
            override fun onServiceLost(info: NsdServiceInfo) {
                val key = "$type/${info.serviceName}"
                infoCallbacks.remove(key)?.let { runCatching { nsd.unregisterServiceInfoCallback(it) } }
                forget(key, "gone")
            }
        }
        runCatching { nsd.discoverServices(type, NsdManager.PROTOCOL_DNS_SD, listener) }
            .onSuccess { browsers += listener }
            .onFailure { AppLog.w(TAG, "browse $type not started", it) }
    }

    private fun forget(key: String, why: String) {
        val removed = (lanDevices.remove(key) != null) or (socialTokens.remove(key) != null)
        AppLog.d(TAG, "service $key $why${if (removed) ", token dropped" else ""}")
        if (removed) triggers.trySend(false)
    }

    private fun onSocialService(key: String, info: NsdServiceInfo) {
        val token = info.attributes["token"]?.toString(Charsets.UTF_8)?.trim().orEmpty()
        if (token.isEmpty()) return AppLog.d(TAG, "social service $key: no token in TXT, ignored")
        if (socialTokens.put(key, token) != token) {
            AppLog.d(TAG, "social service $key: token")
            triggers.trySend(false)
        }
    }

    /** Spotify Connect speaker on the LAN: zeroconf getInfo names its Connect device id. */
    private fun onConnectService(key: String, info: NsdServiceInfo) {
        if (lanDevices.containsKey(key)) return
        val host = info.hostAddresses.firstOrNull { it is Inet4Address } ?: info.hostAddresses.firstOrNull()
            ?: return AppLog.d(TAG, "connect service $key: no address yet")
        val path = info.attributes["CPath"]?.toString(Charsets.UTF_8)?.ifBlank { null } ?: "/"
        val hostText = host.hostAddress?.let { if (':' in it) "[${it.substringBefore('%')}]" else it } ?: return
        val url = "http://$hostText:${info.port}${if (path.startsWith("/")) path else "/$path"}?action=getInfo"
        runCatching {
            lanHttp.newCall(Request.Builder().url(url).get().build()).execute().use { r ->
                if (!r.isSuccessful) error("HTTP ${r.code}: ${runCatching { r.peekBody(200).string() }.getOrDefault("").replace('\n', ' ')}")
                JSONObject(r.body.string()).optString("deviceID")
            }
        }.onSuccess { id ->
            if (id.isBlank()) return AppLog.d(TAG, "connect service $key: getInfo without deviceID")
            AppLog.d(TAG, "connect service $key: device ${info.serviceName}")
            lanDevices[key] = id
            triggers.trySend(false)
        }.onFailure { AppLog.d(TAG, "connect service $key: getInfo failed: ${it.javaClass.simpleName}: ${it.message}") }
    }

    // --- resolve ---

    private fun tokens(): Set<JamToken> {
        val c = cluster.value
        val own = c?.devices.orEmpty().filter { it.id != c?.activeDeviceId }.map { it.id }
        val now = System.currentTimeMillis()
        external.entries.removeIf { now - it.value.seenAt > EXTERNAL_TTL_MS }
        return buildSet {
            (own + lanDevices.values).forEach { add(JamToken(METHOD_CONNECT, it)) }
            socialTokens.values.forEach { add(JamToken(METHOD_MDNS, it)) }
            external.forEach { (t, e) -> add(JamToken(e.method, t)) }
        }
    }

    private suspend fun resolveLoop() {
        var lastResolve = 0L
        while (true) {
            val interval = if (boosts.isEmpty()) POLL_MS else BOOST_POLL_MS
            val wait = (lastResolve + interval - System.currentTimeMillis()).coerceAtLeast(0)
            var force = withTimeoutOrNull(wait) { triggers.receive() } ?: true
            // Debounce: NSD reports services one by one.
            delay(DEBOUNCE_MS)
            triggers.tryReceive().getOrNull()?.let { force = force || it }
            val tokens = tokens()
            if (!force && tokens == lastTokens) {
                AppLog.d(TAG, "tokens unchanged (${tokens.size}), no resolve")
                continue
            }
            lastResolve = System.currentTimeMillis()
            lastTokens = tokens
            resolve(tokens)
        }
    }

    private suspend fun resolve(tokens: Set<JamToken>) {
        if (tokens.isEmpty()) {
            AppLog.d(TAG, "no tokens, nothing to resolve")
            update(emptyList(), null)
            return
        }
        val counts = tokens.groupingBy { it.discoveryMethod }.eachCount()
        AppLog.d(TAG, "resolving ${tokens.size} tokens $counts")
        try {
            val jams = core().jamResolve(tokens.toList())
            for (t in pendingInvites.filter { p -> tokens.any { it.token == p } }) {
                pendingInvites.remove(t)
                if (jams.none { j -> j.matchedTokens.any { it.token == t } }) {
                    AppLog.i(TAG, "nearby Jam invite: no Jam behind it")
                    _notices.tryEmit("No Jam found for this invite (ended?)")
                }
            }
            update(jams, null)
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            AppLog.w(TAG, "resolve failed", e, repeated = true)
            _state.value = _state.value.copy(error = "${e.javaClass.simpleName}: ${e.message}")
        }
    }

    private fun update(jams: List<NearbyJam>, error: String?) {
        if (!_state.value.active) return
        val old = _state.value.jams.associateBy { it.joinToken }
        val new = jams.associateBy { it.joinToken }
        for ((token, j) in new) if (token !in old) {
            val via = j.matchedTokens.map { it.discoveryMethod }.distinct().joinToString(",")
            AppLog.i(TAG, "nearby Jam found: ${j.hostName}'s on \"${j.deviceName}\" (${j.memberNames.size} members, via $via" +
                "${if (j.needsHostApproval) ", host approval" else ""}${if (j.nudge) ", nudge" else ""})")
        }
        for ((token, j) in old) if (token !in new) AppLog.i(TAG, "nearby Jam gone: ${j.hostName}'s on \"${j.deviceName}\"")
        _state.value = _state.value.copy(jams = jams, error = error)
        val current = _nudge.value
        if (current != null && current.joinToken !in new) _nudge.value = null
        if (_nudge.value == null) {
            val offer = jams.firstOrNull { j ->
                j.joinToken !in old && (j.nudge || j.matchedTokens.any { external[it.token]?.invite == true }) &&
                    synchronized(dismissed) { j.joinToken !in dismissed }
            }
            if (offer != null) {
                AppLog.i(TAG, "offering to join ${offer.hostName}'s Jam")
                _nudge.value = offer
            }
        }
    }

    /** An explicit invite link re-offers a Jam that was dismissed before (by its next resolve). */
    private fun undismissFor(token: String) {
        val j = _state.value.jams.firstOrNull { n -> n.matchedTokens.any { it.token == token } } ?: return
        synchronized(dismissed) { dismissed.remove(j.joinToken) }
        if (_nudge.value == null) _nudge.value = j
    }

    companion object {
        private const val TAG = "NearbyJam"
        const val METHOD_CONNECT = "CONNECT"
        const val METHOD_MDNS = "MDNS"
        /** Bluetooth "social radar" tokens (part 3 feeds them through [onToken]). */
        const val METHOD_SOCIAL_RADAR = "SOCIAL_RADAR_NEARBY"
        const val CONNECT_SERVICE = "_spotify-connect._tcp"
        const val SOCIAL_SERVICE = "_spotify-social-listening._tcp"
        private const val POLL_MS = 60_000L
        private const val BOOST_POLL_MS = 15_000L
        private const val DEBOUNCE_MS = 1_500L
        private const val EXTERNAL_TTL_MS = 120_000L
        private const val MAX_DISMISSED = 50
        private const val KEY_DISMISSED = "dismissed"
        /** Manifest.permission.ACCESS_LOCAL_NETWORK (API 37): mDNS + LAN HTTP for apps targeting 37. */
        const val LOCAL_NETWORK_PERMISSION = "android.permission.ACCESS_LOCAL_NETWORK"

        /** The Nearby devices group as one request: local network (API 37+) + Bluetooth (social radar). */
        fun missingNearbyPermissions(context: Context): Array<String> =
            (listOfNotNull(LOCAL_NETWORK_PERMISSION.takeIf { Build.VERSION.SDK_INT >= 37 }) + BleSocialRadar.PERMISSIONS)
                .filter { context.checkSelfPermission(it) != PackageManager.PERMISSION_GRANTED }.toTypedArray()

        fun localNetworkGranted(context: Context): Boolean =
            Build.VERSION.SDK_INT < 37 || context.checkSelfPermission(LOCAL_NETWORK_PERMISSION) == PackageManager.PERMISSION_GRANTED
    }
}

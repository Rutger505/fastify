package com.rutger.fastify.playback

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.nsd.NsdManager
import android.net.nsd.NsdServiceInfo
import android.net.wifi.WifiManager
import com.rutger.fastify.diag.AppLog
import java.net.Inet4Address
import java.security.MessageDigest
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executor
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch

/** A Chromecast (or Cast group) on the LAN, from mDNS `_googlecast._tcp`. */
data class CastDevice(
    /** TXT `id`: Cast device uuid. */
    val id: String,
    /** TXT `fn`: friendly name, also the name its Spotify receiver uses in Connect. */
    val name: String,
    /** TXT `md`: model, "Google Cast Group" for groups. */
    val model: String,
    val host: String,
    val port: Int,
    val isGroup: Boolean,
) {
    /** Connect device id Spotify's receiver uses: md5 hex of the friendly name. */
    val connectId: String by lazy {
        MessageDigest.getInstance("MD5").digest(name.toByteArray()).joinToString("") { "%02x".format(it) }
    }
}

data class CastUiState(
    /** Cast devices found right now, deduped by id, sorted by name. */
    val devices: List<CastDevice> = emptyList(),
    /** Last discovery error, cleared when discovery restarts. */
    val error: String? = null,
    /** No local network permission (Android 17+): mDNS can't run. */
    val needsPermission: Boolean = false,
)

/**
 * Finds Chromecasts like Spotify's device picker does: NSD browse `_googlecast._tcp`, TXT
 * `fn`/`md`/`id`. Runs only while a picker is open ([setOpen]), the app is visible and logged in;
 * the multicast lock is held only while browsing. Default network changes restart the browse.
 */
class CastScanner(
    private val context: Context,
    private val scope: CoroutineScope,
    private val foreground: StateFlow<Boolean>,
    private val loggedIn: StateFlow<Boolean>,
) {
    private val _state = MutableStateFlow(CastUiState())
    val state: StateFlow<CastUiState> = _state

    private val open = MutableStateFlow<Set<String>>(emptySet())
    @Volatile private var active = false

    /** NSD service key -> device (one Cast device can show up under several service names). */
    private val services = ConcurrentHashMap<String, CastDevice>()
    /** Cast ids logged as discovered in this process (INFO once per device). */
    private val announced = ConcurrentHashMap.newKeySet<String>()

    private val nsd by lazy { context.getSystemService(NsdManager::class.java) }
    private val wifi by lazy { context.getSystemService(WifiManager::class.java) }
    private val multicast by lazy { wifi.createMulticastLock("fastify-cast").apply { setReferenceCounted(false) } }
    private val connectivity by lazy { context.getSystemService(ConnectivityManager::class.java) }
    private val nsdExecutor = Executor { scope.launch(Dispatchers.IO) { it.run() } }
    private var browser: NsdManager.DiscoveryListener? = null
    private val infoCallbacks = ConcurrentHashMap<String, NsdManager.ServiceInfoCallback>()
    private var networkCallback: ConnectivityManager.NetworkCallback? = null
    @Volatile private var currentNetwork: Network? = null

    init {
        scope.launch {
            combine(open, foreground, loggedIn) { o, fg, li ->
                when {
                    o.isEmpty() -> "picker closed"
                    !li -> "logged out"
                    !fg -> "app in background"
                    else -> null
                }
            }.distinctUntilChanged().collect { reason ->
                if (reason == null) activate() else deactivate(reason)
            }
        }
    }

    /** Device picker opened/closed: discover only while one is open. */
    fun setOpen(reason: String, on: Boolean) {
        open.update { if (on) it + reason else it - reason }
    }

    /** Nearby devices dialog answered: start discovery if local network was granted now. */
    fun onPermissionResult() {
        val granted = NearbyJamScanner.localNetworkGranted(context)
        _state.update { it.copy(needsPermission = !granted) }
        if (granted) restart("permission granted")
    }

    @Synchronized
    private fun activate() {
        if (active) return
        active = true
        AppLog.i(TAG, "discovery start${if (NearbyJamScanner.localNetworkGranted(context)) "" else " (no local network permission: nothing to find)"}")
        _state.value = CastUiState()
        startNsd()
        currentNetwork = null
        val cb = object : ConnectivityManager.NetworkCallback() {
            override fun onAvailable(network: Network) {
                val was = currentNetwork
                currentNetwork = network
                // Registering reports the current network right away: not a change.
                if (was != null && was != network) restart("network switched")
            }
            override fun onLost(network: Network) { AppLog.d(TAG, "network lost") }
        }
        runCatching { connectivity.registerDefaultNetworkCallback(cb) }
            .onSuccess { networkCallback = cb }
            .onFailure { AppLog.w(TAG, "network callback not registered", it) }
    }

    @Synchronized
    private fun deactivate(reason: String) {
        if (!active) return AppLog.d(TAG, "inactive: $reason")
        active = false
        val found = _state.value.devices.size
        AppLog.i(TAG, "discovery stop: $reason ($found devices found)")
        networkCallback?.let { runCatching { connectivity.unregisterNetworkCallback(it) } }
        networkCallback = null
        stopNsd()
        _state.value = CastUiState(needsPermission = !NearbyJamScanner.localNetworkGranted(context))
    }

    private fun restart(what: String) {
        scope.launch(Dispatchers.IO) {
            synchronized(this@CastScanner) {
                if (!active) return@launch AppLog.d(TAG, "$what: inactive, not restarting")
                AppLog.d(TAG, "$what: restarting discovery")
                stopNsd()
                _state.update { it.copy(error = null) }
                startNsd()
            }
            publish()
        }
    }

    private fun startNsd() {
        val allowed = NearbyJamScanner.localNetworkGranted(context)
        _state.update { it.copy(needsPermission = !allowed) }
        if (!allowed) return AppLog.d(TAG, "no local network permission: skipping mDNS discovery")
        runCatching { multicast.acquire() }.onFailure { AppLog.w(TAG, "multicast lock failed", it) }
        val listener = object : NsdManager.DiscoveryListener {
            override fun onDiscoveryStarted(serviceType: String) { AppLog.d(TAG, "browsing $SERVICE") }
            override fun onDiscoveryStopped(serviceType: String) { AppLog.d(TAG, "stopped browsing $SERVICE") }
            override fun onStartDiscoveryFailed(serviceType: String, errorCode: Int) {
                AppLog.w(TAG, "browse $SERVICE failed to start: NSD error $errorCode", repeated = true)
                _state.update { it.copy(error = "mDNS browse failed: NSD error $errorCode") }
            }
            override fun onStopDiscoveryFailed(serviceType: String, errorCode: Int) {
                AppLog.d(TAG, "browse $SERVICE failed to stop: NSD error $errorCode")
            }
            override fun onServiceFound(info: NsdServiceInfo) = resolve(info)
            override fun onServiceLost(info: NsdServiceInfo) {
                val key = info.serviceName
                infoCallbacks.remove(key)?.let { runCatching { nsd.unregisterServiceInfoCallback(it) } }
                forget(key, "gone")
            }
        }
        runCatching { nsd.discoverServices(SERVICE, NsdManager.PROTOCOL_DNS_SD, listener) }
            .onSuccess { browser = listener }
            .onFailure {
                AppLog.w(TAG, "browse $SERVICE not started", it)
                _state.update { s -> s.copy(error = "mDNS browse not started: ${it.message}") }
            }
    }

    private fun stopNsd() {
        browser?.let { l -> runCatching { nsd.stopServiceDiscovery(l) }.onFailure { AppLog.d(TAG, "stop discovery: ${it.message}") } }
        browser = null
        for (cb in infoCallbacks.values) runCatching { nsd.unregisterServiceInfoCallback(cb) }
        infoCallbacks.clear()
        services.clear()
        runCatching { if (multicast.isHeld) multicast.release() }
    }

    private fun resolve(info: NsdServiceInfo) {
        val key = info.serviceName
        if (infoCallbacks.containsKey(key)) return
        AppLog.d(TAG, "found service \"$key\"")
        val cb = object : NsdManager.ServiceInfoCallback {
            override fun onServiceInfoCallbackRegistrationFailed(errorCode: Int) {
                infoCallbacks.remove(key)
                AppLog.d(TAG, "resolve \"$key\" failed: NSD error $errorCode")
            }
            override fun onServiceUpdated(updated: NsdServiceInfo) = onService(key, updated)
            override fun onServiceLost() = forget(key, "lost")
            override fun onServiceInfoCallbackUnregistered() {}
        }
        infoCallbacks[key] = cb
        runCatching { nsd.registerServiceInfoCallback(info, nsdExecutor, cb) }.onFailure {
            infoCallbacks.remove(key)
            AppLog.d(TAG, "resolve \"$key\" not started: ${it.message}")
        }
    }

    private fun onService(key: String, info: NsdServiceInfo) {
        if (!active) return AppLog.d(TAG, "service \"$key\" update after stop, ignored")
        fun txt(k: String) = info.attributes[k]?.toString(Charsets.UTF_8)?.trim().orEmpty()
        val id = txt("id")
        val name = txt("fn")
        val model = txt("md")
        if (id.isEmpty() || name.isEmpty()) return AppLog.d(TAG, "service \"$key\": TXT without id/fn, ignored")
        val address = info.hostAddresses.firstOrNull { it is Inet4Address } ?: info.hostAddresses.firstOrNull()
            ?: return AppLog.d(TAG, "service \"$key\": no address yet")
        val host = address.hostAddress ?: return AppLog.d(TAG, "service \"$key\": address without text form")
        if (info.port <= 0) return AppLog.d(TAG, "service \"$key\": no port yet")
        val device = CastDevice(id, name, model, host, info.port, isGroup = model == GROUP_MODEL)
        if (services.put(key, device) == device) return
        AppLog.d(TAG, "service \"$key\": $host:${info.port}")
        if (announced.add(id)) {
            AppLog.i(TAG, "found ${if (device.isGroup) "group" else "device"} \"$name\" (${model.ifEmpty { "no model" }}) at $host:${info.port}")
        }
        publish()
    }

    private fun forget(key: String, why: String) {
        val removed = services.remove(key)
        AppLog.d(TAG, "service \"$key\" $why${if (removed != null) ", dropped \"${removed.name}\"" else ""}")
        if (removed != null) publish()
    }

    private fun publish() {
        if (!active) return
        val devices = services.values.groupBy { it.id }.map { (_, same) -> same.first() }.sortedBy { it.name.lowercase() }
        _state.update { it.copy(devices = devices) }
    }

    companion object {
        private const val TAG = "Cast"
        const val SERVICE = "_googlecast._tcp"
        const val GROUP_MODEL = "Google Cast Group"
    }
}

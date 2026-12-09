package com.rutger.fastify.playback

import android.Manifest
import android.annotation.SuppressLint
import android.bluetooth.BluetoothAdapter
import android.bluetooth.BluetoothDevice
import android.bluetooth.BluetoothGatt
import android.bluetooth.BluetoothGattCallback
import android.bluetooth.BluetoothGattCharacteristic
import android.bluetooth.BluetoothGattServer
import android.bluetooth.BluetoothGattServerCallback
import android.bluetooth.BluetoothGattService
import android.bluetooth.BluetoothManager
import android.bluetooth.BluetoothProfile
import android.bluetooth.BluetoothStatusCodes
import android.bluetooth.le.AdvertiseCallback
import android.bluetooth.le.AdvertiseData
import android.bluetooth.le.AdvertiseSettings
import android.bluetooth.le.ScanCallback
import android.bluetooth.le.ScanFilter
import android.bluetooth.le.ScanRecord
import android.bluetooth.le.ScanResult
import android.bluetooth.le.ScanSettings
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.PackageManager
import android.os.ParcelUuid
import com.rutger.fastify.core.JamBroadcastStatus
import com.rutger.fastify.data.JamSettings
import com.rutger.fastify.diag.AppLog
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.TimeoutCancellationException
import kotlinx.coroutines.asCoroutineDispatcher
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.Executors
import kotlin.math.pow

/**
 * Spotify's Bluetooth "social radar" for nearby Jams, wire-compatible with the Spotify app
 * (format from its decompiled sources, README "Jam").
 *
 * - Guest (Nearby Jams on, not in a Jam): advertise inbox bits, GATT server with Writable
 *   Close/Far; a host writing its social radar token there = invite. Also scan for hosts that
 *   offer a Readable Token and read it (pull).
 * - Host (auto-invite on, social radar token known): advertise + serve the Readable Token, scan
 *   for inboxes and write the token into Close or Far by estimated distance (push).
 *
 * Foreground only; everything stops in the background, without permission or with Bluetooth off.
 * All BLE state lives on one thread ([ble]); callbacks hop onto it.
 */
@SuppressLint("MissingPermission") // checked in decide() before anything starts
class BleSocialRadar(
    private val context: Context,
    private val scope: CoroutineScope,
    private val settings: JamSettings,
    private val foreground: StateFlow<Boolean>,
    private val loggedIn: StateFlow<Boolean>,
    private val jam: StateFlow<JamUiState>,
    private val host: StateFlow<JamHostUiState>,
    private val scanner: NearbyJamScanner,
) {
    private sealed interface Mode {
        data class Off(val reason: String) : Mode
        data object Guest : Mode
        data class Host(val token: String) : Mode
    }

    private val _bluetoothOff = MutableStateFlow(false)
    /** Adapter present but switched off: only Wi-Fi/Connect discovery works. */
    val bluetoothOff: StateFlow<Boolean> = _bluetoothOff

    private val ble = Executors.newSingleThreadExecutor { Thread(it, "ble-radar") }.asCoroutineDispatcher()
    private val manager by lazy { context.getSystemService(BluetoothManager::class.java) }
    private val recheck = MutableStateFlow(0)
    private var loop: Job? = null

    // Everything below: only touched on [ble].
    private var mode: Mode = Mode.Off("not started")
    /** Bumped on every mode change; callbacks of an older generation are ignored. */
    private var gen = 0
    private var server: BluetoothGattServer? = null
    private var advertiser: AdvertiseCallback? = null
    private var scan: ScanCallback? = null
    private var worker: Job? = null
    private var queue: Channel<Task>? = null
    private val queued = HashSet<String>()
    private val values = HashMap<UUID, ByteArray>()
    private val prepared = HashMap<String, ByteArray>()
    /** Task key -> earliest next attempt. Kept across modes (addresses rotate, tokens don't). */
    private val cooldown = HashMap<String, Long>()
    private val received = ConcurrentHashMap<String, Long>()

    private sealed interface Task {
        val address: String
        val key: String
        data class Pull(override val address: String) : Task { override val key get() = "pull:$address" }
        data class Push(override val address: String, val rssi: Int, val token: String) : Task {
            override val key get() = "push:$address:$token"
        }
    }

    private val btReceiver = object : BroadcastReceiver() {
        override fun onReceive(c: Context, intent: Intent) {
            val s = intent.getIntExtra(BluetoothAdapter.EXTRA_STATE, -1)
            if (s == BluetoothAdapter.STATE_ON || s == BluetoothAdapter.STATE_OFF) {
                AppLog.i(TAG, "Bluetooth ${if (s == BluetoothAdapter.STATE_ON) "on" else "off"}")
                recheck.value++
            }
        }
    }

    /** Follow app state for the app's lifetime; call once. */
    fun start() {
        if (loop != null) return
        context.registerReceiver(btReceiver, IntentFilter(BluetoothAdapter.ACTION_STATE_CHANGED), Context.RECEIVER_NOT_EXPORTED)
        val base = combine(settings.nearby, foreground, loggedIn, recheck) { on, fg, li, _ -> Triple(on, fg, li) }
        loop = scope.launch {
            combine(base, jam, host) { (on, fg, li), j, h -> decide(on, fg, li, j, h) }
                .distinctUntilChanged()
                .collect { m -> withContext(ble) { apply(m) } }
        }
    }

    /** Permission dialog answered: re-check. */
    fun onPermissionResult() { recheck.value++ }

    private fun decide(nearbyOn: Boolean, fg: Boolean, li: Boolean, j: JamUiState, h: JamHostUiState): Mode {
        val adapter = manager?.adapter
        _bluetoothOff.value = adapter != null && !adapter.isEnabled
        val want = when {
            !li -> Mode.Off("logged out")
            !fg -> Mode.Off("app in background")
            !j.loaded -> Mode.Off("Jam state not read yet")
            j.jam?.isHost == true -> {
                val b = h.broadcast
                val token = b?.socialRadarToken?.takeIf { b.status == JamBroadcastStatus.ON && it.isNotBlank() }
                if (token != null) Mode.Host(token) else Mode.Off("hosting without auto-invite (broadcast ${b?.status ?: "unknown"})")
            }
            j.jam != null -> Mode.Off("in a Jam as guest")
            !nearbyOn -> Mode.Off("Nearby Jams setting off")
            else -> Mode.Guest
        }
        return when {
            want is Mode.Off -> want
            !granted(context) -> Mode.Off("no Bluetooth permission")
            adapter == null -> Mode.Off("no Bluetooth adapter")
            !adapter.isEnabled -> Mode.Off("Bluetooth off")
            adapter.bluetoothLeAdvertiser == null -> Mode.Off("no BLE advertising support")
            else -> want
        }
    }

    private fun apply(next: Mode) {
        if (next == mode) return
        val was = mode
        stopAll(was)
        mode = next
        gen++
        when (next) {
            is Mode.Off -> AppLog.d(TAG, "radar off: ${next.reason}")
            Mode.Guest -> {
                AppLog.i(TAG, "start (guest): inbox + token scan")
                startServer(GUEST_BITS, null)
                startScan(ScanSettings.SCAN_MODE_LOW_POWER)
                startWorker()
            }
            is Mode.Host -> {
                AppLog.i(TAG, "start (host): token ${tokenTag(next.token)}, scanning for inboxes")
                startServer(HOST_BITS, next.token)
                startScan(ScanSettings.SCAN_MODE_BALANCED)
                startWorker()
            }
        }
    }

    private fun role(m: Mode) = when (m) { Mode.Guest -> "guest"; is Mode.Host -> "host"; is Mode.Off -> "off" }

    private fun stopAll(was: Mode) {
        if (was is Mode.Off) return
        val r = role(was)
        worker?.cancel(); worker = null
        queue?.close(); queue = null
        queued.clear()
        scan?.let { cb ->
            runCatching { manager?.adapter?.bluetoothLeScanner?.stopScan(cb) }.onFailure { AppLog.d(TAG, "stop scan: ${it.message}") }
            AppLog.i(TAG, "scan stopped ($r)")
        }
        scan = null
        advertiser?.let { cb ->
            runCatching { manager?.adapter?.bluetoothLeAdvertiser?.stopAdvertising(cb) }.onFailure { AppLog.d(TAG, "stop advertising: ${it.message}") }
            AppLog.i(TAG, "advertising stopped ($r)")
        }
        advertiser = null
        server?.let { s ->
            runCatching { s.clearServices(); s.close() }.onFailure { AppLog.d(TAG, "close GATT server: ${it.message}") }
            AppLog.i(TAG, "GATT server stopped ($r)")
        }
        server = null
        values.clear()
        prepared.clear()
    }

    // ---- GATT server + advertising ----

    private fun startServer(bits: Int, token: String?) {
        val g = gen
        val role = role(mode)
        values[DEVICE_ID] = byteArrayOf() // Spotify serves it empty
        values[DEVICE_TYPE] = byteArrayOf(DEVICE_TYPE_ANDROID)
        if (token != null) values[READABLE_TOKEN] = token.toByteArray(Charsets.UTF_8)
        val s = try {
            manager?.openGattServer(context, serverCallback(g))
        } catch (e: Exception) {
            AppLog.w(TAG, "GATT server ($role) failed to open", e); null
        } ?: return AppLog.w(TAG, "GATT server ($role): openGattServer returned null")
        server = s
        val service = BluetoothGattService(SERVICE, BluetoothGattService.SERVICE_TYPE_PRIMARY)
        fun readable(u: UUID) = BluetoothGattCharacteristic(u, BluetoothGattCharacteristic.PROPERTY_READ, BluetoothGattCharacteristic.PERMISSION_READ)
        fun writable(u: UUID) = BluetoothGattCharacteristic(u, BluetoothGattCharacteristic.PROPERTY_WRITE, BluetoothGattCharacteristic.PERMISSION_WRITE)
        service.addCharacteristic(readable(DEVICE_ID))
        service.addCharacteristic(readable(DEVICE_TYPE))
        if (token != null) service.addCharacteristic(readable(READABLE_TOKEN))
        if (bits and BIT_INBOX != 0) { service.addCharacteristic(writable(WRITABLE_CLOSE)); service.addCharacteristic(writable(WRITABLE_FAR)) }
        if (!s.addService(service)) return AppLog.w(TAG, "GATT server ($role): addService refused")
        pendingAdvertBits = bits // advertise once the service is in (onServiceAdded)
    }

    private var pendingAdvertBits = 0

    private fun serverCallback(g: Int) = object : BluetoothGattServerCallback() {
        override fun onServiceAdded(status: Int, service: BluetoothGattService) {
            scope.launch(ble) {
                if (g != gen) return@launch
                if (status != BluetoothGatt.GATT_SUCCESS) return@launch AppLog.w(TAG, "GATT server (${role(mode)}): service add failed, status $status")
                AppLog.i(TAG, "GATT server started (${role(mode)})")
                startAdvertising(pendingAdvertBits)
            }
        }

        override fun onConnectionStateChange(device: BluetoothDevice, status: Int, newState: Int) {
            AppLog.d(TAG, "GATT server: ${peer(device.address)} ${if (newState == BluetoothProfile.STATE_CONNECTED) "connected" else "disconnected"} (status $status)")
            if (newState == BluetoothProfile.STATE_DISCONNECTED) scope.launch(ble) { prepared.keys.removeAll { it.startsWith(device.address) } }
        }

        override fun onCharacteristicReadRequest(device: BluetoothDevice, requestId: Int, offset: Int, ch: BluetoothGattCharacteristic) {
            scope.launch(ble) {
                val s = server ?: return@launch
                val v = values[ch.uuid]
                when {
                    g != gen || v == null -> respond(s, device, requestId, BluetoothGatt.GATT_READ_NOT_PERMITTED, offset, null)
                    offset < 0 || offset > v.size -> respond(s, device, requestId, BluetoothGatt.GATT_INVALID_OFFSET, offset, null)
                    else -> {
                        if (ch.uuid == READABLE_TOKEN && offset == 0) AppLog.i(TAG, "Jam token read by ${peer(device.address)}")
                        else AppLog.d(TAG, "read ${NAMES[ch.uuid] ?: ch.uuid} by ${peer(device.address)} at $offset")
                        respond(s, device, requestId, BluetoothGatt.GATT_SUCCESS, offset, v.copyOfRange(offset, v.size))
                    }
                }
            }
        }

        override fun onCharacteristicWriteRequest(
            device: BluetoothDevice, requestId: Int, ch: BluetoothGattCharacteristic,
            preparedWrite: Boolean, responseNeeded: Boolean, offset: Int, value: ByteArray?,
        ) {
            scope.launch(ble) {
                val s = server ?: return@launch
                val inbox = ch.uuid == WRITABLE_CLOSE || ch.uuid == WRITABLE_FAR
                if (g != gen || !inbox || value == null) {
                    AppLog.d(TAG, "write to ${NAMES[ch.uuid] ?: ch.uuid} by ${peer(device.address)} refused")
                    if (responseNeeded) respond(s, device, requestId, BluetoothGatt.GATT_REQUEST_NOT_SUPPORTED, offset, null)
                    return@launch
                }
                val key = "${device.address}|${ch.uuid}"
                if (preparedWrite) {
                    // Long write: collect parts until onExecuteWrite.
                    val buf = prepared[key] ?: byteArrayOf()
                    val end = offset + value.size
                    if (offset < 0 || offset > buf.size || end > MAX_TOKEN_BYTES) {
                        prepared.remove(key)
                        if (responseNeeded) respond(s, device, requestId, BluetoothGatt.GATT_INVALID_OFFSET, offset, null)
                        return@launch
                    }
                    prepared[key] = buf.copyOf(maxOf(buf.size, end)).also { value.copyInto(it, offset) }
                } else {
                    onInvite(device.address, ch.uuid, value)
                }
                if (responseNeeded) respond(s, device, requestId, BluetoothGatt.GATT_SUCCESS, offset, value)
            }
        }

        override fun onExecuteWrite(device: BluetoothDevice, requestId: Int, execute: Boolean) {
            scope.launch(ble) {
                val parts = prepared.filterKeys { it.startsWith(device.address + "|") }
                parts.keys.forEach { prepared.remove(it) }
                if (execute && g == gen) parts.forEach { (k, v) -> onInvite(device.address, UUID.fromString(k.substringAfter('|')), v) }
                server?.let { respond(it, device, requestId, BluetoothGatt.GATT_SUCCESS, 0, null) }
            }
        }
    }

    private fun respond(s: BluetoothGattServer, d: BluetoothDevice, id: Int, status: Int, offset: Int, value: ByteArray?) {
        runCatching { s.sendResponse(d, id, status, offset, value) }.onFailure { AppLog.d(TAG, "GATT response to ${peer(d.address)}: ${it.message}") }
    }

    /** A host wrote its token into our inbox. */
    private fun onInvite(address: String, uuid: UUID, bytes: ByteArray) {
        val token = bytes.toString(Charsets.UTF_8).trim().removePrefix(INVITE_PREFIX)
        if (token.isEmpty() || token.length > MAX_TOKEN_BYTES || token.any { it.isWhitespace() || it.isISOControl() }) {
            return AppLog.w(TAG, "invalid invite from ${peer(address)} (${bytes.size} bytes), ignored")
        }
        val now = System.currentTimeMillis()
        val last = received.put(token, now)
        received.entries.removeIf { now - it.value > RECEIVED_TTL_MS * 10 }
        if (last != null && now - last < RECEIVED_TTL_MS) return AppLog.d(TAG, "invite ${tokenTag(token)} from ${peer(address)} again, ignored")
        AppLog.i(TAG, "invite received from ${peer(address)} (${NAMES[uuid]}), token ${tokenTag(token)}")
        scanner.onToken(token, NearbyJamScanner.METHOD_SOCIAL_RADAR, invite = true)
    }

    private fun startAdvertising(bits: Int) {
        val adv = manager?.adapter?.bluetoothLeAdvertiser ?: return AppLog.w(TAG, "advertising (${role(mode)}): no advertiser")
        val g = gen
        val role = role(mode)
        // Spotify: BALANCED, LOW tx power, connectable, service data = uint16 LE bitmask, no name.
        val settings = AdvertiseSettings.Builder()
            .setAdvertiseMode(AdvertiseSettings.ADVERTISE_MODE_BALANCED)
            .setTxPowerLevel(AdvertiseSettings.ADVERTISE_TX_POWER_LOW)
            .setConnectable(true)
            .build()
        val data = AdvertiseData.Builder()
            .addServiceData(ParcelUuid(SERVICE), byteArrayOf((bits and 0xFF).toByte(), ((bits shr 8) and 0xFF).toByte()))
            .setIncludeDeviceName(false)
            .setIncludeTxPowerLevel(false)
            .build()
        val cb = object : AdvertiseCallback() {
            override fun onStartSuccess(settingsInEffect: AdvertiseSettings) {
                AppLog.i(TAG, "advertising started ($role, bits $bits)")
            }
            override fun onStartFailure(errorCode: Int) {
                AppLog.w(TAG, "advertising ($role) failed: error $errorCode (${ADVERTISE_ERRORS[errorCode] ?: "unknown"})")
                scope.launch(ble) { if (g == gen) advertiser = null }
            }
        }
        try {
            adv.startAdvertising(settings, data, cb)
            advertiser = cb
        } catch (e: Exception) {
            AppLog.w(TAG, "advertising ($role) failed to start", e)
        }
    }

    // ---- Scanning + GATT client ----

    private fun startScan(scanMode: Int) {
        val leScanner = manager?.adapter?.bluetoothLeScanner ?: return AppLog.w(TAG, "scan (${role(mode)}): no scanner")
        val g = gen
        val role = role(mode)
        val uuid = ParcelUuid(SERVICE)
        // Same filters as Spotify: service UUID listed (name fallback) or service data present.
        val filters = listOf(
            ScanFilter.Builder().setServiceUuid(uuid).build(),
            ScanFilter.Builder().setServiceData(uuid, byteArrayOf()).build(),
        )
        val cb = object : ScanCallback() {
            override fun onScanResult(callbackType: Int, result: ScanResult) {
                scope.launch(ble) { if (g == gen) onResult(result) }
            }
            override fun onBatchScanResults(results: MutableList<ScanResult>) {
                scope.launch(ble) { if (g == gen) results.forEach { onResult(it) } }
            }
            override fun onScanFailed(errorCode: Int) {
                AppLog.w(TAG, "scan ($role) failed: error $errorCode (${SCAN_ERRORS[errorCode] ?: "unknown"})")
                scope.launch(ble) { if (g == gen) scan = null }
            }
        }
        try {
            leScanner.startScan(filters, ScanSettings.Builder().setScanMode(scanMode).build(), cb)
            scan = cb
            AppLog.i(TAG, "scan started ($role, ${if (scanMode == ScanSettings.SCAN_MODE_LOW_POWER) "low power" else "balanced"})")
        } catch (e: Exception) {
            AppLog.w(TAG, "scan ($role) failed to start", e)
        }
    }

    private fun onResult(r: ScanResult) {
        val address = r.device.address
        val bits = bitmask(r.scanRecord)
        val m = mode
        val task: Task? = when {
            bits == null -> null
            m is Mode.Host && bits and BIT_INBOX != 0 -> Task.Push(address, r.rssi, m.token)
            m is Mode.Guest && bits and BIT_READABLE != 0 -> Task.Pull(address)
            else -> null
        }
        val now = System.currentTimeMillis()
        val skip = when {
            task == null -> "nothing to do"
            task.key in queued -> "queued"
            (cooldown[task.key] ?: 0) > now -> "cooldown"
            else -> null
        }
        AppLog.d(TAG, "scan: ${peer(address)} rssi ${r.rssi} bits ${bits ?: "?"}${skip?.let { " ($it)" } ?: ""}")
        if (task == null || skip != null) return
        if (queue?.trySend(task)?.isSuccess == true) queued.add(task.key)
    }

    private fun startWorker() {
        val q = Channel<Task>(QUEUE_SIZE)
        queue = q
        worker = scope.launch(ble) {
            for (t in q) {
                runTask(t)
                queued.remove(t.key)
            }
        }
    }

    /** One GATT connection at a time ([worker] is sequential). */
    private suspend fun runTask(t: Task) {
        val now = System.currentTimeMillis()
        cooldown.entries.removeIf { it.value < now }
        val device = manager?.adapter?.getRemoteDevice(t.address) ?: return
        try {
            gatt(device) { gatt, service ->
                when (t) {
                    is Task.Pull -> {
                        val ch = service.getCharacteristic(READABLE_TOKEN) ?: throw GattError("no Readable Token characteristic")
                        val token = read(gatt, ch).toString(Charsets.UTF_8).trim()
                        if (token.isEmpty()) throw GattError("empty Readable Token")
                        AppLog.i(TAG, "Jam token read from ${peer(t.address)}: ${tokenTag(token)}")
                        scanner.onToken(token, NearbyJamScanner.METHOD_SOCIAL_RADAR, invite = false)
                    }
                    is Task.Push -> {
                        val type = service.getCharacteristic(DEVICE_TYPE)?.let { ch ->
                            runCatching { read(gatt, ch).firstOrNull()?.toInt() }.getOrNull()
                        } ?: 0
                        val metres = distance(t.rssi, type)
                        val close = metres <= CLOSE_METRES
                        val ch = service.getCharacteristic(if (close) WRITABLE_CLOSE else WRITABLE_FAR)
                            ?: service.getCharacteristic(if (close) WRITABLE_FAR else WRITABLE_CLOSE)
                            ?: throw GattError("no Writable Close/Far characteristic")
                        write(gatt, ch, t.token.toByteArray(Charsets.UTF_8))
                        AppLog.i(TAG, "invite sent to ${peer(t.address)} (${NAMES[ch.uuid]}, ~${"%.1f".format(metres)} m, rssi ${t.rssi}, type $type), token ${tokenTag(t.token)}")
                    }
                }
            }
            cooldown[t.key] = System.currentTimeMillis() + if (t is Task.Push) PUSHED_MS else PULL_COOLDOWN_MS
        } catch (e: CancellationException) {
            if (e is TimeoutCancellationException) failed(t, "timed out after ${GATT_TIMEOUT_MS / 1000} s") else throw e
        } catch (e: GattError) {
            failed(t, e.message ?: "error")
        } catch (e: Exception) {
            failed(t, "${e.javaClass.simpleName}: ${e.message}")
        }
    }

    private fun failed(t: Task, why: String) {
        AppLog.w(TAG, "${if (t is Task.Push) "invite to" else "token read from"} ${peer(t.address)} failed: $why", repeated = true)
        cooldown[t.key] = System.currentTimeMillis() + FAIL_COOLDOWN_MS
    }

    private class GattError(msg: String) : Exception(msg)

    private sealed interface Ev {
        data class Conn(val status: Int, val state: Int) : Ev
        data class Mtu(val mtu: Int, val status: Int) : Ev
        data class Services(val status: Int) : Ev
        data class Read(val uuid: UUID, val value: ByteArray, val status: Int) : Ev
        data class Write(val uuid: UUID, val status: Int) : Ev
    }

    private class Client : BluetoothGattCallback() {
        val events = Channel<Ev>(Channel.UNLIMITED)
        override fun onConnectionStateChange(gatt: BluetoothGatt, status: Int, newState: Int) { events.trySend(Ev.Conn(status, newState)) }
        override fun onMtuChanged(gatt: BluetoothGatt, mtu: Int, status: Int) { events.trySend(Ev.Mtu(mtu, status)) }
        override fun onServicesDiscovered(gatt: BluetoothGatt, status: Int) { events.trySend(Ev.Services(status)) }
        override fun onCharacteristicRead(gatt: BluetoothGatt, ch: BluetoothGattCharacteristic, value: ByteArray, status: Int) {
            events.trySend(Ev.Read(ch.uuid, value, status))
        }
        override fun onCharacteristicWrite(gatt: BluetoothGatt, ch: BluetoothGattCharacteristic, status: Int) { events.trySend(Ev.Write(ch.uuid, status)) }

        /** Next event of type [T]; a disconnect while waiting for something else fails. */
        suspend inline fun <reified T : Ev> next(): T {
            while (true) {
                val e = events.receive()
                if (e is T) return e
                if (e is Ev.Conn && e.state == BluetoothProfile.STATE_DISCONNECTED) throw GattError("disconnected (status ${e.status})")
            }
        }
    }

    private var client: Client? = null

    private suspend fun gatt(device: BluetoothDevice, block: suspend (BluetoothGatt, BluetoothGattService) -> Unit) {
        val c = Client()
        client = c
        val gatt = device.connectGatt(context, false, c, BluetoothDevice.TRANSPORT_LE) ?: throw GattError("connectGatt returned null")
        try {
            withTimeout(GATT_TIMEOUT_MS) {
                val conn = c.next<Ev.Conn>()
                if (conn.state != BluetoothProfile.STATE_CONNECTED || conn.status != BluetoothGatt.GATT_SUCCESS) {
                    throw GattError("connect failed (status ${conn.status})")
                }
                if (gatt.requestMtu(MTU)) c.next<Ev.Mtu>().let { if (it.status != BluetoothGatt.GATT_SUCCESS) AppLog.d(TAG, "MTU request: status ${it.status}") }
                if (!gatt.discoverServices()) throw GattError("discoverServices refused")
                c.next<Ev.Services>().let { if (it.status != BluetoothGatt.GATT_SUCCESS) throw GattError("service discovery failed (status ${it.status})") }
                val service = gatt.getService(SERVICE) ?: throw GattError("no social radar service")
                block(gatt, service)
            }
        } finally {
            runCatching { gatt.disconnect(); gatt.close() }
            client = null
        }
    }

    private suspend fun read(gatt: BluetoothGatt, ch: BluetoothGattCharacteristic): ByteArray {
        if (!gatt.readCharacteristic(ch)) throw GattError("read ${NAMES[ch.uuid]} refused")
        val r = client!!.next<Ev.Read>()
        if (r.status != BluetoothGatt.GATT_SUCCESS) throw GattError("read ${NAMES[ch.uuid]} failed (status ${r.status})")
        return r.value
    }

    private suspend fun write(gatt: BluetoothGatt, ch: BluetoothGattCharacteristic, value: ByteArray) {
        val rc = gatt.writeCharacteristic(ch, value, BluetoothGattCharacteristic.WRITE_TYPE_DEFAULT)
        if (rc != BluetoothStatusCodes.SUCCESS) throw GattError("write ${NAMES[ch.uuid]} refused (code $rc)")
        val w = client!!.next<Ev.Write>()
        if (w.status != BluetoothGatt.GATT_SUCCESS) throw GattError("write ${NAMES[ch.uuid]} failed (status ${w.status})")
    }

    companion object {
        private const val TAG = "SocialRadar"

        val SERVICE: UUID = UUID.fromString("3E1D50CD-7E3E-427D-8E1C-B78AA87FE624")
        private val DEVICE_ID = UUID.fromString("30D3137E-ED18-4715-9F83-CA06A152204F")
        private val DEVICE_TYPE = UUID.fromString("AC4F797F-CA34-49D0-9D84-F5C4B0C9A756")
        private val READABLE_TOKEN = UUID.fromString("8FD51080-CC4C-4A14-B329-5E34E0C95BCA")
        private val WRITABLE_CLOSE = UUID.fromString("19677136-8FEA-4727-8D7B-E92ACFE9D43C")
        private val WRITABLE_FAR = UUID.fromString("6AA44A9D-765A-4AA4-AA80-5F2D665C1CB7")
        private val NAMES = mapOf(
            DEVICE_ID to "Device ID", DEVICE_TYPE to "Device Type", READABLE_TOKEN to "Readable Token",
            WRITABLE_CLOSE to "Close", WRITABLE_FAR to "Far",
        )

        // Advert bitmask (Spotify mpb): 1 Device ID, 2 Readable Token, 4 inbox (Close/Far), 8 desktop launcher.
        private const val BIT_DEVICE_ID = 1
        private const val BIT_READABLE = 2
        private const val BIT_INBOX = 4
        private const val GUEST_BITS = BIT_DEVICE_ID or BIT_INBOX
        private const val HOST_BITS = BIT_DEVICE_ID or BIT_READABLE
        private const val DEVICE_TYPE_ANDROID: Byte = 2
        private const val INVITE_PREFIX = "spotify:nearbyjaminvite:"

        // Distance (Spotify d5d0, remote config defaults): 10^((rxPower - rssi) / (10 * ple)).
        private const val PATH_LOSS = 3.5 // ple_value 35 * 0.1
        private const val CLOSE_METRES = 3.0 // nearby_candidate_threshold_distance_close 300 * 0.01; beyond = Far
        /** rx_power_* (RSSI at 1 m) by peer device type: iOS -47, Android -39, others -30. */
        private fun rxPower(type: Int) = when (type) { 1 -> -47; 2 -> -39; else -> -30 }
        fun distance(rssi: Int, type: Int): Double = 10.0.pow((rxPower(type) - rssi) / (10 * PATH_LOSS))

        private const val MTU = 517
        private const val MAX_TOKEN_BYTES = 512
        private const val QUEUE_SIZE = 8
        private const val GATT_TIMEOUT_MS = 15_000L
        private const val RECEIVED_TTL_MS = 6_000L // jam_awareness_received_tokens_expiration_threshold_millis
        private const val PULL_COOLDOWN_MS = 60_000L
        private const val PUSHED_MS = 30 * 60_000L // each peer once per token (addresses rotate ~15 min)
        private const val FAIL_COOLDOWN_MS = 30_000L

        private val SCAN_ERRORS = mapOf(
            1 to "already started", 2 to "app registration failed", 3 to "internal error",
            4 to "feature unsupported", 5 to "out of hardware resources", 6 to "scanning too frequently",
        )
        private val ADVERTISE_ERRORS = mapOf(
            1 to "data too large", 2 to "too many advertisers", 3 to "already started",
            4 to "internal error", 5 to "feature unsupported",
        )

        val PERMISSIONS = arrayOf(
            Manifest.permission.BLUETOOTH_SCAN, Manifest.permission.BLUETOOTH_ADVERTISE, Manifest.permission.BLUETOOTH_CONNECT,
        )

        fun granted(context: Context) = PERMISSIONS.all { context.checkSelfPermission(it) == PackageManager.PERMISSION_GRANTED }

        /** uint16 LE service data; fallback: local name as decimal (Spotify's scanner accepts both). */
        fun bitmask(r: ScanRecord?): Int? {
            r ?: return null
            r.getServiceData(ParcelUuid(SERVICE))?.takeIf { it.isNotEmpty() }?.let { d ->
                return (d[0].toInt() and 0xFF) or ((d.getOrElse(1) { 0 }.toInt() and 0xFF) shl 8)
            }
            return r.deviceName?.toIntOrNull()?.takeIf { it in 0..0xFFFF }
        }

        private fun peer(address: String) = "…" + address.takeLast(5)
        private fun tokenTag(token: String) = token.take(4) + "…"
    }
}

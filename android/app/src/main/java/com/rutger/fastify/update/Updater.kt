package com.rutger.fastify.update

import android.app.ActivityManager
import android.app.Application
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import androidx.core.app.NotificationCompat
import androidx.work.Constraints
import androidx.work.ExistingPeriodicWorkPolicy
import androidx.work.NetworkType
import androidx.work.PeriodicWorkRequestBuilder
import androidx.work.WorkManager
import com.rutger.fastify.BuildConfig
import com.rutger.fastify.diag.AppLog
import java.io.File
import java.security.MessageDigest
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json
import okhttp3.HttpUrl.Companion.toHttpUrl
import okhttp3.OkHttpClient
import okhttp3.Request

/** version.json, written by android/scripts/publish. [apk]: URL, absolute or relative to the manifest. [notes]: absent in version.json files before release notes. */
@Serializable
data class Release(
    val versionCode: Int,
    val versionName: String,
    val apk: String,
    val sha256: String,
    val size: Long,
    val notes: List<String> = emptyList(),
)

sealed interface UpdateStatus {
    data object Idle : UpdateStatus
    data object Checking : UpdateStatus
    data class UpToDate(val latest: Release) : UpdateStatus
    data class Downloading(val release: Release, val bytes: Long) : UpdateStatus
    /** Downloaded and verified; not installable without a tap (first self-update, permission missing). */
    data class Ready(val release: Release) : UpdateStatus
    /** Committed with install constraints: Android installs it once Fastify isn't in use. */
    data class Scheduled(val release: Release) : UpdateStatus
    data class Installing(val release: Release) : UpdateStatus
    /** Android wants a tap (first self-update, Play Protect, or install permission missing). */
    data class NeedsConfirmation(val release: Release) : UpdateStatus
    data class Failed(val message: String, val release: Release?) : UpdateStatus
}

/**
 * Self-update from GitHub Releases, the way app stores do it:
 * - Check: on app start, on foreground (at most every 30 min) and from [UpdateWorker] every 2 h
 *   (WorkManager, unmetered network, battery not low), also while the app is closed.
 * - Download + verify sha256, into noBackupFilesDir (cacheDir gets evicted while a session waits).
 * - Install: when Fastify is the installer of record, commit the session with
 *   [PackageInstaller.InstallConstraints] (not foreground, so not visible or playing; not in a call). Android itself installs it at the right moment, without UI, even when our process is dead.
 *   Android keeps that wait in memory only (lost on reboot): a session older than the timeout
 *   without a result is abandoned and redone; the worker installs it right away when Fastify isn't in use.
 *   Otherwise (first update) Home shows a card and a notification asks for the tap.
 */
class Updater(
    private val app: Application,
    private val scope: CoroutineScope,
    http: () -> OkHttpClient,
    private val foreground: StateFlow<Boolean>,
) {
    private val baseUrl = BuildConfig.UPDATE_URL.trimEnd('/')
    val enabled = baseUrl.isNotEmpty()

    private val http by lazy { http().newBuilder().callTimeout(0, TimeUnit.SECONDS).readTimeout(60, TimeUnit.SECONDS).build() }
    private val json = Json { ignoreUnknownKeys = true }
    /** Not cacheDir: Android evicts that while a session waits, and installNow needs the file. */
    private val dir = File(app.noBackupFilesDir, "updates")
    private val lock = Mutex()
    private val installer get() = app.packageManager.packageInstaller
    private val notifications get() = app.getSystemService(NotificationManager::class.java)
    @Volatile private var lastCheck = 0L

    private val _status = MutableStateFlow<UpdateStatus>(UpdateStatus.Idle)
    val status: StateFlow<UpdateStatus> = _status

    fun start() {
        logVersionChange()
        scope.launch(Dispatchers.IO) { dropOldCacheDir() }
        if (!enabled) return
        val constraints = Constraints.Builder()
            .setRequiredNetworkType(NetworkType.UNMETERED)
            .setRequiresBatteryNotLow(true)
            .build()
        WorkManager.getInstance(app).enqueueUniquePeriodicWork(
            UpdateWorker.NAME,
            ExistingPeriodicWorkPolicy.UPDATE,
            PeriodicWorkRequestBuilder<UpdateWorker>(CHECK_INTERVAL_HOURS, TimeUnit.HOURS).setConstraints(constraints).build(),
        )
    }

    /** App came to the foreground: re-check when the last check is stale. */
    fun onForeground() {
        if (enabled && System.currentTimeMillis() - lastCheck > FOREGROUND_CHECK_MS) scope.launch { check() }
    }

    /**
     * Fetch version.json; download, verify and schedule the APK when it is newer. Returns a
     * one-line summary. The worker only runs on unmetered networks; app-triggered checks download on any.
     */
    suspend fun check(fromWorker: Boolean = false): String = withContext(Dispatchers.IO) {
        if (!enabled) return@withContext "disabled in this build (no UPDATE_URL)"
        lock.withLock {
            val busy = _status.value
            if (busy is UpdateStatus.Downloading || busy is UpdateStatus.Installing) {
                AppLog.d("Update", "check skipped: ${busy.javaClass.simpleName} in progress")
                return@withLock describe()
            }
            lastCheck = System.currentTimeMillis()
            _status.value = UpdateStatus.Checking
            val release = try {
                fetchRelease()
            } catch (e: Exception) {
                AppLog.w("Update", "check failed", e)
                _status.value = UpdateStatus.Failed("check: ${e.javaClass.simpleName}: ${e.message}", null)
                return@withLock describe()
            }
            AppLog.d("Update", "check (${if (fromWorker) "worker" else "app"}): latest is v${release.versionCode}, running v${BuildConfig.VERSION_CODE}")
            if (release.versionCode <= BuildConfig.VERSION_CODE) {
                dir.deleteRecursively()
                abandonAllSessions()
                _status.value = UpdateStatus.UpToDate(release)
                return@withLock describe()
            }
            var stuck = false
            scheduledSession(release)?.let { session ->
                val id = session.sessionId
                val reason = staleReason(id, release)
                if (reason == null) {
                    AppLog.d("Update", "v${release.versionCode} session #$id still waiting for install constraints")
                    _status.value = UpdateStatus.Scheduled(release)
                    return@withLock describe()
                }
                // Android keeps constraint checks in memory only (lost on reboot) and times them out
                // on uptime, so a session can wait forever without a result: start over.
                AppLog.w("Update", "v${release.versionCode} session #$id abandoned: $reason")
                abandonSession(id)
                stuck = reason.timedOut
            }
            try {
                val file = download(release)
                val silent = canInstallSilently()
                AppLog.i("Update", "v${release.versionCode} ready: ${file.name}, silent=$silent, ${release.notes.size} release notes")
                val idle = appIdle()
                AppLog.d("Update", "install decision: silent=$silent stuck=$stuck fromWorker=$fromWorker idle=$idle")
                if (silent && stuck && fromWorker && idle) {
                    // Constraints were never reported met; we checked them ourselves just now.
                    AppLog.i("Update", "v${release.versionCode}: previous session stuck, app not in use: installing now without constraints")
                    commit(release, CommitMode.NOW)
                } else if (silent) commit(release, CommitMode.CONSTRAINED) else {
                    _status.value = UpdateStatus.Ready(release)
                    if (!foreground.value) notifyNeedsTap(release, null)
                }
            } catch (e: Exception) {
                AppLog.w("Update", "download ${release.versionCode} failed", e)
                _status.value = UpdateStatus.Failed("download: ${e.javaClass.simpleName}: ${e.message}", release)
            }
            describe()
        }
    }

    /**
     * User tapped install: installs right away (may show Android's confirmation) and closes the app.
     * Downloads the APK again first when it's gone.
     */
    fun installNow() {
        val release = when (val s = _status.value) {
            is UpdateStatus.Ready -> s.release
            is UpdateStatus.Scheduled -> s.release
            is UpdateStatus.NeedsConfirmation -> s.release
            is UpdateStatus.Failed -> s.release
            else -> null
        }
        if (release == null) {
            AppLog.w("Update", "install tap ignored: nothing to install (${_status.value.javaClass.simpleName})")
            return
        }
        AppLog.i("Update", "install v${release.versionCode} requested by user")
        scope.launch(Dispatchers.IO) {
            lock.withLock {
                if (!apkFile(release).exists()) {
                    AppLog.i("Update", "v${release.versionCode}: ${apkFile(release).name} missing, downloading again")
                    _status.value = UpdateStatus.Downloading(release, 0)
                    try {
                        download(release)
                    } catch (e: Exception) {
                        AppLog.w("Update", "download ${release.versionCode} failed", e)
                        _status.value = UpdateStatus.Failed("download: ${e.javaClass.simpleName}: ${e.message}", release)
                        return@withLock
                    }
                }
                commit(release, CommitMode.INTERACTIVE)
            }
        }
    }

    fun describe(): String {
        val info = runCatching { app.packageManager.getInstallSourceInfo(app.packageName) }.getOrNull()
        val current = "installed ${BuildConfig.VERSION_NAME} (${BuildConfig.GIT_HASH})"
        val state = when (val s = _status.value) {
            UpdateStatus.Idle -> "not checked in this process"
            UpdateStatus.Checking -> "checking"
            is UpdateStatus.UpToDate -> "up to date, latest v${s.latest.versionCode}"
            is UpdateStatus.Downloading -> "downloading v${s.release.versionCode}: ${s.bytes / 1_048_576}/${s.release.size / 1_048_576} MB"
            is UpdateStatus.Ready -> "v${s.release.versionCode} downloaded, needs a tap"
            is UpdateStatus.Scheduled -> "v${s.release.versionCode} scheduled ${scheduledAgo(s.release)}, installs when Fastify is not in use"
            is UpdateStatus.Installing -> "installing v${s.release.versionCode}"
            is UpdateStatus.NeedsConfirmation -> "v${s.release.versionCode} needs a tap to install"
            is UpdateStatus.Failed -> "FAILED ${s.message}"
        }
        val sessions = installer.mySessions.joinToString { "#${it.sessionId} committed=${it.isCommitted} staged=${it.isStaged}" }
        return "$current, $state; installer=${info?.installingPackageName} updateOwner=${info?.updateOwnerPackageName} " +
            "canRequestInstalls=${app.packageManager.canRequestPackageInstalls()} sessions=[$sessions]"
    }

    /** Silent updates need: install permission granted, and us as installer of record / update owner. */
    private fun canInstallSilently(): Boolean {
        val pm = app.packageManager
        if (!pm.canRequestPackageInstalls()) return false
        val info = runCatching { pm.getInstallSourceInfo(app.packageName) }.getOrNull() ?: return false
        return info.installingPackageName == app.packageName || info.updateOwnerPackageName == app.packageName
    }

    private fun fetchRelease(): Release {
        val req = Request.Builder().url("$baseUrl/version.json").header("Cache-Control", "no-cache").build()
        http.newCall(req).execute().use { resp ->
            val body = resp.body.string()
            if (!resp.isSuccessful) error("HTTP ${resp.code}: ${body.take(200).replace('\n', ' ')}")
            return json.decodeFromString(Release.serializer(), body)
        }
    }

    private fun apkFile(r: Release) = File(dir, "fastify-${r.versionCode}-${r.sha256.take(12)}.apk")

    private val prefs get() = app.getSharedPreferences("update", Context.MODE_PRIVATE)

    /** Our session for [r], waiting for its install constraints (isCommitted stays false until then). */
    private fun scheduledSession(r: Release) = installer.mySessions.firstOrNull {
        it.appPackageName == app.packageName && sessionVersion(it.sessionId) == r.versionCode
    }

    private fun sessionVersion(id: Int) = prefs.getInt("session-$id", -1)

    private class Stale(val text: String, val timedOut: Boolean) {
        override fun toString() = text
    }

    /** Why scheduled session [id] for [r] won't install by itself anymore, or null while it still can. */
    private fun staleReason(id: Int, r: Release): Stale? {
        val at = prefs.getLong("session-$id-at", 0)
        if (at <= 0) return Stale("no schedule time recorded", timedOut = true)
        val age = System.currentTimeMillis() - at
        if (age > CONSTRAINT_TIMEOUT_MS + STALE_MARGIN_MS) return Stale("scheduled ${age / 3_600_000} h ago, past the ${CONSTRAINT_TIMEOUT_MS / 3_600_000} h constraint timeout without a result", timedOut = true)
        if (!apkFile(r).exists()) return Stale("${apkFile(r).name} missing", timedOut = false)
        return null
    }

    private fun scheduledAgo(r: Release): String {
        val at = scheduledSession(r)?.let { prefs.getLong("session-${it.sessionId}-at", 0) } ?: 0
        return if (at <= 0) "(time unknown)" else "${(System.currentTimeMillis() - at) / 60_000} min ago"
    }

    private fun abandonSession(id: Int) {
        runCatching { installer.abandonSession(id) }.onFailure { AppLog.w("Update", "abandon session #$id failed", it) }
        prefs.edit().remove("session-$id").remove("session-$id-at").apply()
    }

    private fun abandonAllSessions() = installer.mySessions.forEach { abandonSession(it.sessionId) }

    /** Same test Android's install constraints use: no visible activity, no foreground service (not playing). */
    private fun appIdle(): Boolean {
        val info = ActivityManager.RunningAppProcessInfo().also { ActivityManager.getMyMemoryState(it) }
        return !foreground.value && info.importance > ActivityManager.RunningAppProcessInfo.IMPORTANCE_FOREGROUND_SERVICE
    }

    /** Downloads used to live in cacheDir, which Android evicts: drop that dir once. */
    private fun dropOldCacheDir() {
        val old = File(app.cacheDir, "updates")
        if (old.exists()) {
            AppLog.i("Update", "removing old download dir ${old.path}")
            old.deleteRecursively()
        }
    }

    /** Downloads to a .part file and only renames it after the sha256 matches: a final file is verified. */
    private fun download(r: Release): File {
        val target = apkFile(r)
        if (target.exists()) return target.also { AppLog.d("Update", "v${r.versionCode}: ${it.name} already downloaded") }
        AppLog.i("Update", "downloading v${r.versionCode} (${r.apk})")
        val started = System.currentTimeMillis()
        dir.deleteRecursively()
        dir.mkdirs()
        val part = File(dir, target.name + ".part")
        val digest = MessageDigest.getInstance("SHA-256")
        val req = Request.Builder().url("$baseUrl/".toHttpUrl().resolve(r.apk) ?: error("bad apk URL ${r.apk}")).build()
        http.newCall(req).execute().use { resp ->
            if (!resp.isSuccessful) error("HTTP ${resp.code} for ${r.apk}: ${runCatching { resp.peekBody(200).string() }.getOrDefault("").replace('\n', ' ')}")
            resp.body.byteStream().use { input ->
                part.outputStream().use { out ->
                    val buf = ByteArray(64 * 1024)
                    var total = 0L
                    var reported = 0L
                    while (true) {
                        val n = input.read(buf)
                        if (n < 0) break
                        out.write(buf, 0, n)
                        digest.update(buf, 0, n)
                        total += n
                        if (total - reported > 512 * 1024) {
                            if (total / (10 * 1024 * 1024) != reported / (10 * 1024 * 1024)) AppLog.d("Update", "v${r.versionCode}: ${total / 1024 / 1024} MB downloaded")
                            reported = total
                            _status.value = UpdateStatus.Downloading(r, total)
                        }
                    }
                }
            }
        }
        val sha = digest.digest().joinToString("") { "%02x".format(it) }
        if (sha != r.sha256.lowercase()) {
            val bytes = part.length()
            part.delete()
            error("sha256 mismatch: got $sha, expected ${r.sha256} ($bytes bytes)")
        }
        if (!part.renameTo(target)) error("rename ${part.name} failed")
        AppLog.i("Update", "v${r.versionCode} downloaded: ${target.length() / 1024} KB in ${System.currentTimeMillis() - started} ms, sha256 ok")
        return target
    }

    private enum class CommitMode {
        /** User is waiting: commit now, Android may ask for a tap, the app closes. */
        INTERACTIVE,
        /** Android commits once Fastify is not in use, within [CONSTRAINT_TIMEOUT_MS]. */
        CONSTRAINED,
        /** Commit now without UI: only when we just checked Fastify isn't in use ([appIdle]). */
        NOW,
    }

    /** Writes the verified APK into a fresh session and commits it per [mode]. Caller holds [lock]. */
    private fun commit(r: Release, mode: CommitMode) {
        val file = apkFile(r)
        if (!file.exists()) {
            // Callers download first; only a race with deletion gets here.
            AppLog.e("Update", "commit ${r.versionCode}: ${file.name} missing after download")
            _status.value = UpdateStatus.Failed("install: ${file.name} missing, re-check", r)
            return
        }
        val interactive = mode == CommitMode.INTERACTIVE
        AppLog.i("Update", "committing v${r.versionCode}, mode=$mode")
        try {
            abandonAllSessions()
            val params = PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL).apply {
                setAppPackageName(app.packageName)
                setSize(file.length())
                setRequireUserAction(PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED)
                setPackageSource(PackageInstaller.PACKAGE_SOURCE_OTHER)
            }
            val id = installer.createSession(params)
            prefs.edit().putInt("session-$id", r.versionCode).putLong("session-$id-at", System.currentTimeMillis()).apply()
            installer.openSession(id).use { session ->
                session.openWrite("fastify.apk", 0, file.length()).use { out ->
                    file.inputStream().use { it.copyTo(out) }
                    session.fsync(out)
                }
            }
            val intent = Intent(app, UpdateReceiver::class.java)
                .putExtra(UpdateReceiver.EXTRA_INTERACTIVE, interactive)
                .putExtra(UpdateReceiver.EXTRA_VERSION, r.versionCode)
            val sender = PendingIntent.getBroadcast(app, id, intent, PendingIntent.FLAG_MUTABLE or PendingIntent.FLAG_UPDATE_CURRENT).intentSender
            when (mode) {
                CommitMode.INTERACTIVE, CommitMode.NOW -> {
                    _status.value = UpdateStatus.Installing(r)
                    installer.openSession(id).use { it.commit(sender) }
                }
                CommitMode.CONSTRAINED -> {
                    // Not foreground = not visible and no foreground service, so not playing (PlaybackService).
                    // No setAppNotInteractingRequired: it also counts any network traffic in the last
                    // minutes, and the librespot session's keep-alive would block the install forever.
                    val constraints = PackageInstaller.InstallConstraints.Builder()
                        .setAppNotForegroundRequired()
                        .setNotInCallRequired()
                        .build()
                    installer.commitSessionAfterInstallConstraintsAreMet(id, sender, constraints, CONSTRAINT_TIMEOUT_MS)
                    _status.value = UpdateStatus.Scheduled(r)
                    AppLog.i("Update", "v${r.versionCode} scheduled as session #$id")
                }
            }
        } catch (e: Exception) {
            AppLog.e("Update", "commit ${r.versionCode} failed", e)
            _status.value = UpdateStatus.Failed("install: ${e.javaClass.simpleName}: ${e.message}", r)
        }
    }

    /** Called by [UpdateReceiver] with the PackageInstaller result. Our process may be fresh here. */
    internal fun onInstallResult(status: Int, message: String?, confirm: Intent?, interactive: Boolean, versionCode: Int) {
        val release = when (val s = _status.value) {
            is UpdateStatus.Installing -> s.release
            is UpdateStatus.Scheduled -> s.release
            is UpdateStatus.Ready -> s.release
            else -> null
        }
        val label = release?.let { "v${it.versionCode}" } ?: "v$versionCode"
        when (status) {
            PackageInstaller.STATUS_PENDING_USER_ACTION -> {
                AppLog.w("Update", "$label: Android asks for confirmation (interactive=$interactive): $message")
                if (interactive && confirm != null && foreground.value) {
                    app.startActivity(confirm.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                } else {
                    release?.let { _status.value = UpdateStatus.NeedsConfirmation(it) }
                    notifyNeedsTap(release, confirm, label)
                }
            }
            PackageInstaller.STATUS_SUCCESS -> AppLog.i("Update", "$label installed")
            PackageInstaller.STATUS_FAILURE_TIMEOUT -> {
                // Constraints weren't met in time (app in use all day): the next check schedules it again.
                AppLog.w("Update", "$label: install constraints not met within timeout")
                lastCheck = 0
                release?.let { _status.value = UpdateStatus.Ready(it) }
            }
            else -> {
                AppLog.e("Update", "$label install failed: status=$status $message")
                _status.value = UpdateStatus.Failed("install status=$status: $message", release)
            }
        }
    }

    /** Fallback when Android wants a tap: a notification, so it doesn't wait for Fastify to be opened. */
    private fun notifyNeedsTap(release: Release?, confirm: Intent?, label: String = release?.let { "v${it.versionCode}" } ?: "update") {
        notifications.createNotificationChannel(NotificationChannel(CHANNEL, "App updates", NotificationManager.IMPORTANCE_DEFAULT))
        val target = confirm ?: app.packageManager.getLaunchIntentForPackage(app.packageName) ?: return
        val tap = PendingIntent.getActivity(app, 1, target.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK), PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        val n = NotificationCompat.Builder(app, CHANNEL)
            .setSmallIcon(android.R.drawable.stat_sys_download_done)
            .setContentTitle("Fastify $label ready")
            .setContentText("Tap to install")
            .setContentIntent(tap)
            .setAutoCancel(true)
            .build()
        runCatching { notifications.notify(NOTIFICATION_ID, n) }
    }

    private fun logVersionChange() {
        val prefs = app.getSharedPreferences("update", Context.MODE_PRIVATE)
        val previous = prefs.getInt("versionCode", -1)
        if (previous != BuildConfig.VERSION_CODE) {
            AppLog.i("Update", "now running ${BuildConfig.VERSION_NAME} (${BuildConfig.GIT_HASH}), was v$previous")
            prefs.edit().clear().putInt("versionCode", BuildConfig.VERSION_CODE).apply()
            notifications.cancel(NOTIFICATION_ID)
        }
    }

    companion object {
        const val CHECK_INTERVAL_HOURS = 2L
        const val FOREGROUND_CHECK_MS = 30 * 60 * 1000L
        const val CONSTRAINT_TIMEOUT_MS = 24 * 60 * 60 * 1000L
        /** Grace on top of [CONSTRAINT_TIMEOUT_MS] for Android's own timeout result to arrive. */
        private const val STALE_MARGIN_MS = 60 * 60 * 1000L
        private const val CHANNEL = "updates"
        private const val NOTIFICATION_ID = 7001
    }
}

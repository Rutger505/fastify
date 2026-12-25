package com.rutger.fastify.diag

import android.content.Context
import android.os.Build
import android.os.SystemClock
import androidx.work.BackoffPolicy
import androidx.work.Constraints
import androidx.work.CoroutineWorker
import androidx.work.ExistingWorkPolicy
import androidx.work.NetworkType
import androidx.work.OneTimeWorkRequestBuilder
import androidx.work.WorkManager
import androidx.work.WorkerParameters
import com.rutger.fastify.BuildConfig
import com.rutger.fastify.core.LogMarker
import com.rutger.fastify.core.LogUploadCredentials
import com.rutger.fastify.core.LogUploadInfo
import com.rutger.fastify.core.LogUploadReason
import com.rutger.fastify.core.LogUploadWait
import com.rutger.fastify.core.logUploadDelay
import com.rutger.fastify.core.logUploadPrepare
import com.rutger.fastify.core.logUploadRecord
import com.rutger.fastify.core.logUploadS3Error
import com.rutger.fastify.core.logUploadSign
import java.io.File
import java.io.IOException
import java.time.ZoneId
import java.util.concurrent.ExecutionException
import java.util.concurrent.Executors
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import okhttp3.OkHttpClient
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody

/**
 * Automatic log upload to S3 (README "Log upload"). Decisions, body and signature come from the core
 * (`logupload.rs`); this keeps the state in prefs, schedules and does the PUT. Triggers add a reason
 * to [KEY_PENDING] and start one timer (debounce, min interval, daily cap: [logUploadDelay]); all
 * uploads run one at a time on [exec]. The min interval counts every automatic attempt ([KEY_LAST_ATTEMPT]), so
 * an error loop while offline doesn't retry every few seconds; the daily cap only successes ([KEY_RECENT]). A failed
 * automatic upload stays pending and is retried by [LogUploadWorker]; the marker only moves on success.
 */
object LogUpload {
    const val TAG = "LogUpload"
    private const val PREFS = "log_upload"
    private const val KEY_PENDING = "pending"
    private const val KEY_RECENT = "recent"
    private const val KEY_LAST_ATTEMPT = "last_attempt"
    private const val KEY_MARKER_FILE = "marker_file"
    private const val KEY_MARKER_OFFSET = "marker_offset"
    private const val KEY_CRASHED = "crashed"
    private const val RETRY_WORK = "fastify-log-upload-retry"
    private const val RETRY_DELAY_MIN = 1L
    private const val MAX_ATTEMPTS = 6
    private const val MANUAL_TIMEOUT_MS = 90_000L

    private val creds = LogUploadCredentials(BuildConfig.LOGS_ACCESS_KEY, BuildConfig.LOGS_SECRET_KEY, BuildConfig.LOGS_BUCKET)
    val enabled = creds.accessKey.isNotEmpty() && creds.secretKey.isNotEmpty()

    private val exec = Executors.newSingleThreadScheduledExecutor { Thread(it, "fastify-logupload").apply { isDaemon = true } }
    private var scheduled: ScheduledFuture<*>? = null // guarded by this
    private lateinit var app: Context
    private lateinit var http: () -> OkHttpClient
    private val prefs by lazy { app.getSharedPreferences(PREFS, Context.MODE_PRIVATE) }

    /** Once, after [AppLog.init]: its crash handler then runs after ours. */
    fun init(context: Context, http: () -> OkHttpClient) {
        app = context.applicationContext
        this.http = http
        if (!enabled) return AppLog.i(TAG, "off: no key in this build (README \"Log upload\")")
        installCrashHandler()
        if (prefs.getBoolean(KEY_CRASHED, false)) {
            prefs.edit().remove(KEY_CRASHED).apply()
            AppLog.i(TAG, "previous process crashed: crash upload")
            trigger(LogUploadReason.CRASH)
        } else if (pending().isNotEmpty()) {
            schedule("pending from an earlier process (${label(pending())})")
        }
    }

    /** Upload soon, within the limits. Any thread. */
    fun trigger(reason: LogUploadReason) {
        if (!enabled || !::app.isInitialized) return
        synchronized(this) {
            val p = pending()
            // Already waiting for this reason (a burst of warnings): nothing changes, no line per trigger.
            if (reason in p && scheduled != null) return
            if (reason !in p) savePending(p + reason)
            schedule(label(setOf(reason)))
        }
    }

    /** Diagnostics → Upload logs: right away, no limits, pending reasons ride along. Returns the object key, throws on failure. */
    suspend fun uploadNow(extra: String?): String = withContext(Dispatchers.IO) {
        if (!enabled || !::app.isInitialized) error("log upload off: no key in this build")
        try {
            exec.submit<String> { upload(pending() + LogUploadReason.MANUAL, extra)!! }.get(MANUAL_TIMEOUT_MS, TimeUnit.MILLISECONDS)
        } catch (e: Exception) {
            val cause = (e as? ExecutionException)?.cause ?: e
            AppLog.w(TAG, "manual failed: ${describe(cause)}")
            throw cause
        }
    }

    /** [LogUploadWorker]: retries the pending upload. True when done (uploaded or nothing pending). */
    internal fun retry(attempt: Int): Boolean {
        if (!enabled || !::app.isInitialized) return true
        return exec.submit<Boolean> {
            val reasons = pending()
            if (reasons.isEmpty()) return@submit true.also { AppLog.d(TAG, "retry: nothing pending") }
            runCatching { upload(reasons, null) }
                .onFailure { AppLog.w(TAG, "${label(reasons)}: retry ${attempt + 1}/$MAX_ATTEMPTS failed: ${describe(it)}") }
                .isSuccess
        }.get()
    }

    @Synchronized
    private fun schedule(cause: String) {
        if (scheduled != null) return AppLog.d(TAG, "$cause: joins the scheduled upload")
        val d = logUploadDelay(recent(), lastAttempt(), pending().toList(), System.currentTimeMillis())
        AppLog.d(TAG, "$cause: upload in ${d.delayMs / 1000} s (${d.wait.name.lowercase()})")
        scheduled = exec.schedule(::flush, d.delayMs, TimeUnit.MILLISECONDS)
    }

    /** exec thread: the timer fired. Still limited (an upload happened meanwhile) → wait again. */
    private fun flush() {
        val reasons = synchronized(this) {
            scheduled = null
            pending()
        }
        if (reasons.isEmpty()) return
        val d = logUploadDelay(recent(), lastAttempt(), reasons.toList(), System.currentTimeMillis())
        if (d.wait != LogUploadWait.DEBOUNCE) return schedule("${label(reasons)}: still limited")
        try {
            upload(reasons, null)
        } catch (e: Exception) {
            AppLog.w(TAG, "${label(reasons)} failed, retry in the background: ${describe(e)}")
            scheduleRetry()
        }
    }

    /** exec thread. Null: automatic upload skipped, nothing new. */
    private fun upload(reasons: Set<LogUploadReason>, extra: String?): String? {
        val manual = LogUploadReason.MANUAL in reasons
        val what = label(reasons)
        AppLog.flush()
        val now = System.currentTimeMillis()
        val p = logUploadPrepare(File(app.filesDir, "logs").path, "fastify", marker(), info(extra), reasons.toList(), now)
        if (p.lines == 0u && !manual) {
            AppLog.d(TAG, "$what: no new log lines, skipped")
            finished(reasons, p.marker)
            return null
        }
        if (!manual) prefs.edit().putLong(KEY_LAST_ATTEMPT, now).apply()
        AppLog.i(TAG, "$what: uploading ${p.lines} lines, ${p.body.size} bytes" + if (p.sinceMarker) "" else " (from the oldest kept line)")
        val started = SystemClock.elapsedRealtime()
        put(p.key, p.body, now)
        if (!manual) prefs.edit().putString(KEY_RECENT, logUploadRecord(recent(), now).joinToString(",")).apply()
        finished(reasons, p.marker)
        AppLog.i(TAG, "$what: uploaded ${p.key} in ${SystemClock.elapsedRealtime() - started} ms")
        return p.key
    }

    private fun put(key: String, body: ByteArray, now: Long) {
        val signed = logUploadSign(creds, key, body, now)
        val request = Request.Builder()
            .url(signed.url)
            .put(body.toRequestBody())
            .apply { signed.headers.forEach { header(it.name, it.value) } }
            .build()
        http().newCall(request).execute().use { r ->
            if (!r.isSuccessful) throw IOException("HTTP ${r.code}: ${logUploadS3Error(r.body.string())}")
        }
    }

    /** Success: marker forward, uploaded reasons done; triggers that came in meanwhile get their own upload. */
    private fun finished(reasons: Set<LogUploadReason>, marker: LogMarker?) {
        synchronized(this) {
            prefs.edit().apply {
                if (marker != null) putString(KEY_MARKER_FILE, marker.file).putLong(KEY_MARKER_OFFSET, marker.offset.toLong())
                putStringSet(KEY_PENDING, (pending() - reasons).map { it.name }.toSet())
            }.apply()
            if (pending().isNotEmpty()) schedule("${label(pending())}: triggered during the upload")
        }
    }

    private fun scheduleRetry() {
        WorkManager.getInstance(app).enqueueUniqueWork(
            RETRY_WORK,
            ExistingWorkPolicy.KEEP,
            OneTimeWorkRequestBuilder<LogUploadWorker>()
                .setConstraints(Constraints.Builder().setRequiredNetworkType(NetworkType.CONNECTED).build())
                .setInitialDelay(RETRY_DELAY_MIN, TimeUnit.MINUTES)
                .setBackoffCriteria(BackoffPolicy.EXPONENTIAL, RETRY_DELAY_MIN, TimeUnit.MINUTES)
                .build(),
        )
    }

    /** Only flags the crash (the trace is AppLog's handler, next in line): uploaded on the next start. */
    private fun installCrashHandler() {
        val previous = Thread.getDefaultUncaughtExceptionHandler()
        Thread.setDefaultUncaughtExceptionHandler { thread, e ->
            runCatching { prefs.edit().putBoolean(KEY_CRASHED, true).commit() }
            previous?.uncaughtException(thread, e)
        }
    }

    private fun info(extra: String?) = LogUploadInfo(
        model = Build.MODEL,
        about = listOf(
            "app: Fastify ${BuildConfig.VERSION_NAME} (versionCode ${BuildConfig.VERSION_CODE}, ${BuildConfig.GIT_HASH}, ${BuildConfig.BUILD_TYPE})",
            "device: ${Build.MANUFACTURER} ${Build.MODEL}, Android ${Build.VERSION.RELEASE} (API ${Build.VERSION.SDK_INT})",
            "debug logging: ${if (AppLog.debug.value) "on" else "off"}, zone ${ZoneId.systemDefault()}",
        ),
        extra = extra,
        logFormat = "local time; MM-dd HH:mm:ss.SSS <level>/<tag>: message",
    )

    private fun pending(): Set<LogUploadReason> =
        prefs.getStringSet(KEY_PENDING, null).orEmpty().mapNotNull { runCatching { LogUploadReason.valueOf(it) }.getOrNull() }.toSet()

    private fun savePending(reasons: Set<LogUploadReason>) {
        prefs.edit().putStringSet(KEY_PENDING, reasons.map { it.name }.toSet()).apply()
    }

    private fun recent(): List<Long> =
        prefs.getString(KEY_RECENT, null).orEmpty().split(',').mapNotNull { it.toLongOrNull() }

    private fun lastAttempt(): Long? = prefs.getLong(KEY_LAST_ATTEMPT, 0).takeIf { it > 0 }

    private fun marker(): LogMarker? =
        prefs.getString(KEY_MARKER_FILE, null)?.let { LogMarker(it, prefs.getLong(KEY_MARKER_OFFSET, 0).toULong()) }

    private fun label(reasons: Set<LogUploadReason>) = reasons.sorted().joinToString("+") { it.name.lowercase() }

    private fun describe(e: Throwable) = "${e.javaClass.simpleName}: ${e.message}"

    /** Retries a failed automatic upload once there's network, with backoff; gives up after [MAX_ATTEMPTS] (the next trigger tries again). */
    class LogUploadWorker(context: Context, params: WorkerParameters) : CoroutineWorker(context, params) {
        override suspend fun doWork(): Result = withContext(Dispatchers.IO) {
            when {
                retry(runAttemptCount) -> Result.success()
                runAttemptCount + 1 >= MAX_ATTEMPTS -> Result.failure().also { AppLog.w(TAG, "giving up after $MAX_ATTEMPTS attempts, kept for the next trigger") }
                else -> Result.retry()
            }
        }
    }
}

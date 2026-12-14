package com.rutger.fastify.diag

import android.content.ClipData
import android.content.Context
import android.content.Intent
import android.os.Build
import android.os.Process
import androidx.core.content.FileProvider
import com.rutger.fastify.BuildConfig
import java.io.File
import java.time.Instant
import java.time.LocalDateTime
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

object LogShare {
    private val FILE_TIME = DateTimeFormatter.ofPattern("yyyyMMdd-HHmmss-SSS")

    /** Bundles all retained log files (oldest first) + this process's logcat and opens the share sheet. */
    suspend fun share(context: Context, extra: String? = null) {
        val file = withContext(Dispatchers.IO) { collect(context, extra) }
        val uri = FileProvider.getUriForFile(context, context.packageName + ".logs", file)
        val send = Intent(Intent.ACTION_SEND).apply {
            type = "text/plain"
            putExtra(Intent.EXTRA_STREAM, uri)
            putExtra(Intent.EXTRA_SUBJECT, "Fastify logs")
            clipData = ClipData.newRawUri("Fastify logs", uri)
            addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
        }
        context.startActivity(
            Intent.createChooser(send, "Share Fastify logs").addFlags(Intent.FLAG_ACTIVITY_NEW_TASK),
        )
    }

    private fun collect(context: Context, extra: String?): File {
        AppLog.flush()
        val out = File(File(context.cacheDir, "shared").apply { mkdirs() }, "fastify-logs.txt")
        out.bufferedWriter().use { w ->
            val files = AppLog.files
            val zone = ZoneId.systemDefault()
            val from = files.firstOrNull()?.let { f ->
                // app-<yyyyMMdd-HHmmss-SSS>.log: when the file was started.
                runCatching { LocalDateTime.parse(f.name.removePrefix("app-").removeSuffix(".log"), FILE_TIME) }.getOrNull()
            }
            val to = files.lastOrNull()?.let { Instant.ofEpochMilli(it.lastModified()).atZone(zone).toLocalDateTime() }
            w.appendLine("Fastify ${BuildConfig.VERSION_NAME} (versionCode ${BuildConfig.VERSION_CODE}, ${BuildConfig.GIT_HASH}, ${BuildConfig.BUILD_TYPE})")
            w.appendLine("Device: ${Build.MANUFACTURER} ${Build.MODEL}, Android ${Build.VERSION.RELEASE} (API ${Build.VERSION.SDK_INT})")
            w.appendLine("Debug logging: ${if (AppLog.debug.value) "on" else "off (D lines only in the logcat part)"}")
            w.appendLine("Log range: ${from ?: "?"} .. ${to ?: "?"} (${files.size} files, ${files.sumOf { it.length() } / 1024} KB, zone $zone)")
            w.appendLine("Collected: ${LocalDateTime.now()}")
            w.appendLine("Line format: MM-dd HH:mm:ss.SSS <level>/<tag>: message (D/I/W/E; core/... = Rust core)")
            if (extra != null) {
                w.appendLine()
                w.appendLine("==== diagnostics ====")
                w.appendLine(extra)
            }
            for (f in files) {
                w.appendLine()
                w.appendLine("==== ${f.name} ====")
                w.append(f.readText())
            }
            w.appendLine()
            w.appendLine("==== logcat (this process) ====")
            runCatching {
                val p = ProcessBuilder("logcat", "-d", "-v", "threadtime", "--pid=" + Process.myPid())
                    .redirectErrorStream(true)
                    .start()
                p.inputStream.bufferedReader().useLines { lines -> lines.forEach { w.appendLine(it) } }
            }.onFailure { w.appendLine("logcat failed: $it") }
        }
        return out
    }
}

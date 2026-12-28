package com.rutger.fastify.data

import android.app.NotificationManager
import android.content.Context
import com.rutger.fastify.diag.AppLog
import java.io.File

/**
 * Audio cache limit (Settings). The core gets it at construction and on every change; the core's
 * LRU evicts least recently played tracks beyond it. Playing a track = keeping it, no pinning.
 */
class AudioCacheSettings(private val context: Context) {
    private val prefs = context.getSharedPreferences("settings", Context.MODE_PRIVATE)

    var limitBytes: Long
        get() = prefs.getLong(KEY_LIMIT, DEFAULT_LIMIT).takeIf { it in CHOICES } ?: DEFAULT_LIMIT
        set(value) = prefs.edit().putLong(KEY_LIMIT, value).apply()

    /**
     * Leftovers of the removed pinned downloads. The core moves the audio files into the cache;
     * this drops the app side: the pinned-collection index and the notification channel.
     */
    fun dropLegacyDownloads() {
        val index = File(context.filesDir, "downloads.json")
        if (index.exists()) {
            AppLog.i("Storage", "pinned downloads removed (now cache only): deleted downloads.json, ${index.length()} bytes")
            if (!index.delete()) AppLog.w("Storage", "could not delete ${index.path}")
        }
        val nm = context.getSystemService(NotificationManager::class.java)
        if (nm.getNotificationChannel(LEGACY_CHANNEL) != null) {
            nm.deleteNotificationChannel(LEGACY_CHANNEL)
            AppLog.d("Storage", "deleted notification channel $LEGACY_CHANNEL")
        }
    }

    companion object {
        private const val KEY_LIMIT = "audio_cache_bytes"
        private const val GB = 1024L * 1024 * 1024
        const val DEFAULT_LIMIT = 8 * GB
        /** ~900 tracks per 8 GB at 320 kbps. */
        val CHOICES = listOf(2 * GB, 4 * GB, 8 * GB, 16 * GB, 32 * GB)
        private const val LEGACY_CHANNEL = "downloads"
    }
}

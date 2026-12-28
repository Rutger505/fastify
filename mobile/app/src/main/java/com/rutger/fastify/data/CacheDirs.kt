package com.rutger.fastify.data

import android.content.Context
import com.rutger.fastify.diag.AppLog
import java.io.File

/**
 * Audio + artwork caches live in noBackupFilesDir, not cacheDir: Android clears cacheDir on low
 * storage, and a cache-first app is slow without them. Both stay bounded by their own limits.
 */
object CacheDirs {
    private const val TAG = "CacheDirs"

    /** Core cache root; the core keeps audio in `<root>/audio`. */
    fun audioRoot(c: Context): File = c.noBackupFilesDir.also { migrate(File(c.cacheDir, "audio"), File(it, "audio")) }

    fun images(c: Context): File = File(c.noBackupFilesDir, "images").also { migrate(File(c.cacheDir, "images"), it) }

    /** One-time move out of cacheDir. Same filesystem, so a dir rename; merges file by file if the target exists. */
    private fun migrate(old: File, new: File) {
        if (!old.exists()) return
        val files = old.walkTopDown().filter { it.isFile }.toList()
        val mb = files.sumOf { it.length() } / 1_048_576
        if (!new.exists() && old.renameTo(new)) {
            AppLog.i(TAG, "moved ${old.path} -> ${new.path}: ${files.size} files, $mb MB")
            return
        }
        var moved = 0
        var failed = 0
        for (f in files) {
            val target = File(new, f.relativeTo(old).path)
            when {
                target.exists() -> f.delete()
                target.parentFile?.let { it.isDirectory || it.mkdirs() } == true && f.renameTo(target) -> moved++
                else -> failed++
            }
        }
        if (failed > 0) {
            AppLog.w(TAG, "merging ${old.path} -> ${new.path}: $failed of ${files.size} files failed, dropping them")
        }
        AppLog.i(TAG, "merged ${old.path} -> ${new.path}: moved $moved of ${files.size} files ($mb MB total)")
        if (!old.deleteRecursively()) AppLog.w(TAG, "removing ${old.path} failed")
    }
}

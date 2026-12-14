package com.rutger.fastify.diag

import com.rutger.fastify.AppContainer
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout

data class ProbeResult(val name: String, val ok: Boolean, val detail: String, val ms: Long)

/** Probes every way of talking to Spotify, so one shared log shows what works. */
class Diagnostics(private val c: AppContainer) {

    suspend fun run(onResult: (ProbeResult) -> Unit): List<ProbeResult> {
        val results = mutableListOf<ProbeResult>()
        var user: String? = null
        suspend fun probe(name: String, block: suspend () -> String) {
            val start = System.currentTimeMillis()
            val r = try {
                ProbeResult(name, true, withTimeout(20_000) { block() }, System.currentTimeMillis() - start)
            } catch (e: Throwable) {
                ProbeResult(name, false, "${e.javaClass.simpleName}: ${e.message}", System.currentTimeMillis() - start)
            }
            AppLog.i("Diag", "${if (r.ok) "OK  " else "FAIL"} ${r.name} (${r.ms} ms): ${r.detail}")
            results += r
            onResult(r)
        }

        probe("Notifications (media controls need these)") {
            val nm = c.app.getSystemService(android.app.NotificationManager::class.java)
            val perm = c.app.checkSelfPermission(android.Manifest.permission.POST_NOTIFICATIONS) ==
                android.content.pm.PackageManager.PERMISSION_GRANTED
            "permission=$perm enabled=${nm.areNotificationsEnabled()} channels=" +
                nm.notificationChannels.joinToString { "${it.id}:${it.importance}" }
        }
        probe("App log (Share logs)") {
            withContext(Dispatchers.IO) {
                // Streamed: in debug mode the files add up to megabytes.
                var lines = 0
                var core = 0
                var pauses = 0
                var resumes = 0
                var last: String? = null
                for (f in AppLog.files) f.useLines { seq ->
                    for (l in seq) {
                        lines++
                        if ("/core/" in l) core++
                        if ("/Playback: PAUSE" in l) pauses++
                        if ("AUTO-RESUME" in l) resumes++
                        if ("core/connect" in l) last = l
                    }
                }
                "debug ${if (AppLog.debug.value) "on" else "off"}, ${AppLog.files.sumOf { it.length() } / 1024} KB, $lines lines, " +
                    "$core core, $pauses pauses, $resumes auto-resumes; last connect: ${last ?: "-"}"
            }
        }
        probe("App update") {
            c.updater.check().also { if (c.updater.status.value is com.rutger.fastify.update.UpdateStatus.Failed) error(it) }
        }
        probe("Librespot session") { c.core.username().also { user = it }.let { "user=$it" } }
        var firstPlaylist: String? = null
        probe("Playlists (rootlist)") {
            val p = c.core.playlists()
            firstPlaylist = p.firstOrNull { it.length > 0u }?.id
            "${p.size} playlists, first: " + p.take(3).joinToString { "${it.name} (${it.length})" }
        }
        firstPlaylist?.let { id ->
            probe("Playlist tracks") { c.core.playlistTracks(id).let { "${it.size} tracks, first: ${it.firstOrNull()?.title}" } }
        }
        probe("Liked songs (collection)") { c.core.likedTracks().let { "${it.size} tracks, first: ${it.firstOrNull()?.title}" } }
        probe("Saved albums (collection)") { c.core.savedAlbums().let { "${it.size} albums, first: ${it.firstOrNull()?.name}" } }
        probe("Search (context-resolve)") {
            c.core.searchTracks("daft punk").let { "${it.size} tracks: " + it.take(3).joinToString { t -> t.title } }
        }
        probe("New releases (followed artists)") {
            c.core.newReleases(60u).let { "${it.size} releases, newest: " + it.take(3).joinToString { a -> "${a.name} (${a.releaseDate})" } }
        }
        probe("Storage") {
            val a = c.core.audioCacheStats()
            val covers = coil3.SingletonImageLoader.get(c.app).diskCache?.size ?: 0L
            "audio ${a.files} tracks, ${a.bytes / 1_048_576u} of ${a.limitBytes / 1_048_576u} MB; covers ${covers / 1_048_576} MB"
        }
        return results
    }
}

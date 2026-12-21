package com.rutger.fastify

import android.app.Application
import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.diag.NetworkLog
import com.rutger.fastify.auth.AuthManager
import com.rutger.fastify.core.FastifyCore
import com.rutger.fastify.data.AudioCacheSettings
import com.rutger.fastify.data.CacheDirs
import com.rutger.fastify.data.ContextHistory
import com.rutger.fastify.data.JamSettings
import com.rutger.fastify.data.LibraryRepository
import com.rutger.fastify.data.NormalisationSettings
import com.rutger.fastify.data.SnapshotStore
import com.rutger.fastify.data.Unplayable
import com.rutger.fastify.data.PlayHistory
import com.rutger.fastify.data.SearchHistory
import com.rutger.fastify.data.ShazamHistory
import com.rutger.fastify.data.TrimStore
import com.rutger.fastify.playback.CastConnector
import com.rutger.fastify.playback.CastScanner
import com.rutger.fastify.playback.ConnectRemote
import com.rutger.fastify.playback.JamController
import com.rutger.fastify.playback.BleSocialRadar
import com.rutger.fastify.playback.JamNearbyHost
import com.rutger.fastify.playback.NearbyJamScanner
import com.rutger.fastify.playback.Normalisation
import com.rutger.fastify.playback.PlayerConnection
import com.rutger.fastify.playback.Prefetcher
import com.rutger.fastify.playback.QueueStore
import com.rutger.fastify.playback.ShuffleStore
import com.rutger.fastify.playback.ContextTitles
import com.rutger.fastify.playback.StreamPool
import com.rutger.fastify.update.ReleaseNotes
import com.rutger.fastify.update.Updater
import java.io.File
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import okhttp3.OkHttpClient

/** Manual DI: every long-lived object, created lazily so app start does as little as possible. */
class AppContainer(val app: Application) {
    val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)

    /** Rust core. Loading the native library happens on first use, off the main thread. */
    val core: FastifyCore by lazy {
        // Core lines (Connect, session) into the log file too, before the core's first line.
        com.rutger.fastify.core.setLogSink(com.rutger.fastify.diag.AppLog.CoreSink)
        com.rutger.fastify.core.setLogDebug(com.rutger.fastify.diag.AppLog.debug.value)
        FastifyCore(app.filesDir.absolutePath, CacheDirs.audioRoot(app).absolutePath, audioCache.limitBytes.toULong())
            // The phone's own Spotify app shows up in Connect under the phone model.
            .also { it.connectSetPhoneApp(android.os.Build.MODEL) }
    }

    val http: OkHttpClient by lazy {
        OkHttpClient.Builder()
            .connectTimeout(10, TimeUnit.SECONDS)
            .readTimeout(20, TimeUnit.SECONDS)
            .callTimeout(30, TimeUnit.SECONDS)
            .build()
    }

    val auth by lazy { AuthManager(app, { http }, { core }, foreground, NetworkLog.state) }
    val history by lazy { PlayHistory(File(app.filesDir, "history.json")) }
    val searchHistory by lazy { SearchHistory(File(app.filesDir, "search_history.json")) }
    val shazamHistory by lazy { ShazamHistory(File(app.filesDir, "shazam_history.json"), File(app.filesDir, "shazam_seen")) }
    val snapshots by lazy { SnapshotStore(File(app.filesDir, "snapshots")) }
    val library by lazy { LibraryRepository({ core }, snapshots, { contextHistory }) }
    val contextHistory by lazy { ContextHistory(File(app.filesDir, "played_contexts.json"), scope) }
    val queueStore by lazy { QueueStore(File(app.filesDir, "queue.json")) }
    val trims by lazy { TrimStore(File(app.filesDir, "trims.json"), scope) }
    val shuffle by lazy { ShuffleStore(File(app.filesDir, "shuffle.json"), app.getSharedPreferences("shuffle", android.content.Context.MODE_PRIVATE)) }
    val unplayable by lazy { Unplayable(app.getSharedPreferences("unplayable", android.content.Context.MODE_PRIVATE)) }
    val streams by lazy { StreamPool(unplayable, normalisation, trims) { core } }
    val normalisation by lazy { Normalisation(NormalisationSettings(app)) }
    val prefetcher by lazy { Prefetcher(scope, unplayable) { core } }
    val remote: ConnectRemote by lazy { ConnectRemote({ core }, { player.localState.value }) }
    val contextTitles by lazy { ContextTitles(app.getSharedPreferences("context_titles", android.content.Context.MODE_PRIVATE)) }
    val player: PlayerConnection by lazy { PlayerConnection(app, remote, shuffle, contextTitles, unplayable.skipped) { jam } }
    val jam: JamController by lazy { JamController(scope, { core }, { http }) }
    val jamSettings by lazy { JamSettings(app) }
    val nearbyJams: NearbyJamScanner by lazy {
        NearbyJamScanner(app, scope, { core }, { http }, jamSettings, foreground, auth.loggedIn, remote.state, jam.state)
    }
    val cast: CastScanner by lazy { CastScanner(app, scope, foreground, auth.loggedIn) }
    val castConnector: CastConnector by lazy { CastConnector(scope, { core }, remote) { player } }
    val jamHost: JamNearbyHost by lazy { JamNearbyHost(app, scope, { core }, jam, jamSettings) }
    val socialRadar: BleSocialRadar by lazy {
        BleSocialRadar(app, scope, jamSettings, foreground, auth.loggedIn, jam.state, jamHost.state, nearbyJams)
    }
    val audioCache by lazy { AudioCacheSettings(app) }

    /** MainActivity is started (visible). */
    val foreground = MutableStateFlow(false)
    val updater by lazy { Updater(app, scope, { http }, foreground) }
    val releaseNotes by lazy { ReleaseNotes(app, scope) }

    private val sessionPrefs by lazy { app.getSharedPreferences("session", android.content.Context.MODE_PRIVATE) }
    private val _username by lazy { MutableStateFlow(sessionPrefs.getString("username", null)) }
    /** Canonical Spotify username (known after the first connect), to tell own playlists apart. */
    val username: StateFlow<String?> get() = _username

    /** Log out (Settings): stop playback and drop everything tied to the account. */
    fun logout() {
        AppLog.i("Auth", "log out from Settings")
        player.stopAndClear()
        queueStore.clear()
        library.clear()
        history.clear()
        contextHistory.clear()
        streams.clear()
        unplayable.clear()
        forgetUser()
        auth.logout()
    }

    fun forgetUser() {
        sessionPrefs.edit().clear().apply()
        _username.value = null
    }

    /** Connect the Spotify session in the background while the UI draws from cache. */
    fun warmUp() {
        scope.launch(Dispatchers.IO) {
            // The core's reconnect coordinator waits for a validated network.
            launch {
                NetworkLog.state.collect { n -> n?.let { core.setNetwork(it.available, it.validated) } }
            }
            audioCache.dropLegacyDownloads()
            if (!auth.isLoggedIn) return@launch
            runCatching { core.connect() }
                .onSuccess {
                    AppLog.i("Core", "session ready for $it")
                    _username.value = it
                    sessionPrefs.edit().putString("username", it).apply()
                }
                .onFailure { AppLog.w("Core", "warm-up connect failed", it, repeated = true) }
        }
    }

    companion object {
        const val TAG = "Fastify"
    }
}

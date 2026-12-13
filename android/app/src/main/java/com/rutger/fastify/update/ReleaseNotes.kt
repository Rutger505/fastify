package com.rutger.fastify.update

import android.content.Context
import com.rutger.fastify.BuildConfig
import com.rutger.fastify.diag.AppLog
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json

/** One release's notes, from assets/release-notes.json (Gradle runs scripts/release-notes) or version.json. */
@Serializable
data class VersionNotes(val versionCode: Int, val notes: List<String> = emptyList())

@Serializable
private data class BundledNotes(val versions: List<VersionNotes> = emptyList())

/**
 * Release notes bundled in the APK: every release up to this build, newest first (Settings → About),
 * and the ones not seen yet after an update (What's new card on Home).
 *
 * Last seen versionCode lives in the "settings" prefs (not "update": the Updater clears those on
 * every version change). No stored value: a fresh install shows nothing; an update from a build
 * that predates this (installed earlier than updated) shows this version's notes.
 */
class ReleaseNotes(private val app: Context, scope: CoroutineScope) {
    data class State(
        /** Every bundled release, newest first; null while loading. */
        val versions: List<VersionNotes>? = null,
        /** Releases in (last seen, current] with notes, newest first; empty = no card. */
        val unseen: List<VersionNotes> = emptyList(),
        val error: String? = null,
    )

    private val prefs = app.getSharedPreferences("settings", Context.MODE_PRIVATE)
    private val _state = MutableStateFlow(State())
    val state: StateFlow<State> = _state

    init {
        scope.launch(Dispatchers.IO) { load() }
    }

    /** What's new card closed: everything up to this build counts as seen. */
    fun dismiss() {
        val shown = _state.value.unseen
        prefs.edit().putInt(KEY_SEEN, CURRENT).apply()
        _state.value = _state.value.copy(unseen = emptyList())
        AppLog.i("ReleaseNotes", "what's new dismissed (${shown.joinToString { "v${it.versionCode}" }}), seen up to v$CURRENT")
    }

    private fun load() {
        val versions = try {
            app.assets.open(ASSET).bufferedReader().use { json.decodeFromString(BundledNotes.serializer(), it.readText()) }
                .versions.sortedByDescending { it.versionCode }
        } catch (e: Exception) {
            AppLog.e("ReleaseNotes", "couldn't read assets/$ASSET", e)
            _state.value = State(versions = emptyList(), error = "assets/$ASSET: ${e.javaClass.simpleName}: ${e.message}")
            return
        }
        AppLog.d("ReleaseNotes", "bundled: ${versions.size} versions, ${versions.sumOf { it.notes.size }} notes")
        _state.value = State(versions = versions, unseen = unseen(versions))
    }

    private fun unseen(versions: List<VersionNotes>): List<VersionNotes> {
        val stored = prefs.getInt(KEY_SEEN, -1)
        val lastSeen = when {
            stored >= 0 -> stored
            isFreshInstall() -> {
                AppLog.i("ReleaseNotes", "fresh install: release notes seen up to v$CURRENT")
                prefs.edit().putInt(KEY_SEEN, CURRENT).apply()
                return emptyList()
            }
            else -> {
                AppLog.d("ReleaseNotes", "no last seen version but updated install: showing v$CURRENT only")
                CURRENT - 1
            }
        }
        if (lastSeen >= CURRENT) {
            AppLog.d("ReleaseNotes", "last seen v$lastSeen, running v$CURRENT: nothing new")
            if (lastSeen > CURRENT) prefs.edit().putInt(KEY_SEEN, CURRENT).apply() // downgrade: show again on the next update
            return emptyList()
        }
        val unseen = versions.filter { it.versionCode in (lastSeen + 1)..CURRENT && it.notes.isNotEmpty() }
        if (unseen.isEmpty()) {
            AppLog.i("ReleaseNotes", "updated v$lastSeen -> v$CURRENT without release notes: no what's new card")
            prefs.edit().putInt(KEY_SEEN, CURRENT).apply()
        } else {
            AppLog.i("ReleaseNotes", "updated v$lastSeen -> v$CURRENT: what's new for ${unseen.joinToString { "v${it.versionCode}" }} (${unseen.sumOf { it.notes.size }} notes)")
        }
        return unseen
    }

    private fun isFreshInstall(): Boolean = try {
        val info = app.packageManager.getPackageInfo(app.packageName, 0)
        info.firstInstallTime == info.lastUpdateTime
    } catch (e: Exception) {
        AppLog.w("ReleaseNotes", "package info unavailable, treating as fresh install", e)
        true
    }

    companion object {
        const val CURRENT = BuildConfig.VERSION_CODE
        private const val ASSET = "release-notes.json"
        private const val KEY_SEEN = "release_notes_seen"
        private val json = Json { ignoreUnknownKeys = true }
    }
}

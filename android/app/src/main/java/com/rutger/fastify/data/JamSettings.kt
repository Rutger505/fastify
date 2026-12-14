package com.rutger.fastify.data

import android.content.Context
import com.rutger.fastify.diag.AppLog
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow

/** Nearby Jam preferences: guest discovery (Settings) and the host's "Auto-invite people nearby" (Jam sheet). */
class JamSettings(context: Context) {
    private val prefs = context.getSharedPreferences("settings", Context.MODE_PRIVATE)

    private val _nearby = MutableStateFlow(prefs.getBoolean(KEY_NEARBY, true))
    /** Look for Jams on the Wi-Fi and on nearby speakers. */
    val nearby: StateFlow<Boolean> = _nearby

    private val _autoInvite = MutableStateFlow(prefs.getBoolean(KEY_AUTO_INVITE, false))
    /** Broadcast our hosted Jam; re-applied to every new Jam we host. */
    val autoInvite: StateFlow<Boolean> = _autoInvite

    /** Auto-invite was ever switched: only then "off" is re-applied too (else Spotify's default stays). */
    val autoInviteChosen: Boolean get() = prefs.contains(KEY_AUTO_INVITE)

    fun setNearby(on: Boolean) {
        if (_nearby.value == on) return
        prefs.edit().putBoolean(KEY_NEARBY, on).apply()
        _nearby.value = on
        AppLog.i("Settings", "nearby Jams ${if (on) "on" else "off"}")
    }

    fun setAutoInvite(on: Boolean) {
        if (_autoInvite.value == on && autoInviteChosen) return
        prefs.edit().putBoolean(KEY_AUTO_INVITE, on).apply()
        _autoInvite.value = on
        AppLog.i("Settings", "Jam auto-invite ${if (on) "on" else "off"}")
    }

    private companion object {
        const val KEY_NEARBY = "nearby_jams"
        const val KEY_AUTO_INVITE = "jam_auto_invite"
    }
}

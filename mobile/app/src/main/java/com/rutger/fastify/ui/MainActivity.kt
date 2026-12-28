package com.rutger.fastify.ui

import android.Manifest
import android.content.pm.PackageManager
import android.content.Intent
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.getValue
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.rutger.fastify.BuildConfig
import com.rutger.fastify.container
import com.rutger.fastify.diag.AppLog
import com.rutger.fastify.playback.NearbyJamScanner
import com.rutger.fastify.ui.screens.toast
import com.rutger.fastify.ui.theme.FastifyTheme

private val JAM_LINK = Regex("""socialsession|spotify(\.app)?\.link/""")
/** Nearby Jam invite (Spotify's Bluetooth push opens it); shared as text here, no spotify: scheme filter. */
private val NEARBY_INVITE = Regex("""spotify:nearbyjaminvite:([A-Za-z0-9_-]+)""")

class MainActivity : ComponentActivity() {
    private val notificationPermission =
        registerForActivityResult(ActivityResultContracts.RequestPermission()) {}

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        AppLog.d("App", "activity created (${if (savedInstanceState != null) "restored" else "fresh"}, action ${intent?.action ?: "-"})")
        enableEdgeToEdge()
        val c = container
        // Without this the media notification (and lock-screen controls) never shows. Also covers
        // installs that were logged in before the permission was requested at login.
        if (c.auth.isLoggedIn) requestNotificationPermission()
        if (savedInstanceState == null) handleIntent(intent)
        setContent {
            FastifyTheme {
                val loggedIn by c.auth.loggedIn.collectAsStateWithLifecycle()
                if (loggedIn) {
                    FastifyNavHost()
                } else {
                    LoginScreen(onLoggedIn = ::requestNotificationPermission)
                }
            }
        }
    }

    private fun requestNotificationPermission() {
        if (checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
            notificationPermission.launch(Manifest.permission.POST_NOTIFICATIONS)
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        AppLog.d("App", "activity new intent: action ${intent.action ?: "-"}")
        handleIntent(intent)
    }

    /** Jam invite opened (open.spotify.com/socialsession/...) or shared as text. */
    private fun handleIntent(intent: Intent?) {
        // Debug builds: `am start -n com.rutger.fastify/.ui.MainActivity --ez open_jam true` opens the Jam sheet
        // without playing anything (the player's Jam button needs a track, which takes over Rutger's playback).
        if (BuildConfig.DEBUG && intent?.getBooleanExtra("open_jam", false) == true) return container.jam.openSheet()
        // Debug builds: `--ez nearby_in_jam true` scans for nearby Jams while in one (resolve is read-only).
        if (BuildConfig.DEBUG && intent?.hasExtra("nearby_in_jam") == true) {
            return container.nearbyJams.forceWhileInJam(intent.getBooleanExtra("nearby_in_jam", false))
        }
        val text = when (intent?.action) {
            Intent.ACTION_VIEW -> intent.dataString
            Intent.ACTION_SEND -> intent.getStringExtra(Intent.EXTRA_TEXT)
            else -> null
        } ?: return
        if (intent?.data?.scheme == "fastify") return
        if (!container.auth.isLoggedIn) return toast("Log in first, then open the Jam invite again")
        NEARBY_INVITE.find(text)?.let {
            AppLog.i("NearbyJam", "nearby Jam invite opened")
            return container.nearbyJams.onToken(it.groupValues[1], NearbyJamScanner.METHOD_SOCIAL_RADAR, invite = true)
        }
        if (!JAM_LINK.containsMatchIn(text)) return toast("Not a Spotify Jam invite: $text")
        container.jam.openInvite(text)
    }

    override fun onStart() {
        super.onStart()
        AppLog.i("App", "foreground (logged in ${container.auth.isLoggedIn})")
        container.foreground.value = true
        container.updater.onForeground()
        // Binding the session early lets the service restore and prepare the last queue right away.
        container.remote.start()
        if (container.auth.isLoggedIn) {
            container.player.connect()
            container.jam.startWatching()
            container.jamHost.startWatching()
            container.nearbyJams.start()
            container.socialRadar.start()
        }
    }

    override fun onStop() {
        container.player.disconnect()
        container.remote.stop()
        container.foreground.value = false
        AppLog.i("App", "background${if (isChangingConfigurations) " (configuration change)" else ""}")
        super.onStop()
    }

    override fun onDestroy() {
        AppLog.d("App", "activity destroyed (finishing $isFinishing, configuration change $isChangingConfigurations)")
        super.onDestroy()
    }
}

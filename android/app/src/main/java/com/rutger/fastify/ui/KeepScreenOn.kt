package com.rutger.fastify.ui

import android.view.View
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.ui.platform.LocalView
import com.rutger.fastify.diag.AppLog

private const val TAG = "KeepScreenOn"

/** Screens currently holding the screen on, per window root view. */
private val holders = HashMap<View, Int>()

/**
 * Keeps the screen on while the calling screen is in composition (player, lyrics).
 * Uses [View.setKeepScreenOn], which only applies while the window is visible: backgrounding the
 * app restores the normal timeout without extra lifecycle handling. Ref-counted because during a
 * player -> lyrics transition both screens are composed and the outgoing one disposes last.
 */
@Composable
fun KeepScreenOn(screen: String) {
    val view = LocalView.current.rootView
    DisposableEffect(view) {
        val count = (holders[view] ?: 0) + 1
        holders[view] = count
        if (count == 1) {
            view.keepScreenOn = true
            AppLog.d(TAG, "on ($screen)")
        }
        onDispose {
            val left = (holders[view] ?: 1) - 1
            if (left <= 0) {
                holders.remove(view)
                view.keepScreenOn = false
                AppLog.d(TAG, "off ($screen left)")
            } else {
                holders[view] = left
            }
        }
    }
}

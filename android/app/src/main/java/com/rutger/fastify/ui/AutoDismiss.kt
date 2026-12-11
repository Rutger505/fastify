package com.rutger.fastify.ui

import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import com.rutger.fastify.data.ERROR_DISMISS_MS
import kotlinx.coroutines.delay

/**
 * UI-side dismiss for errors the app can't clear at the source (player errors from Media3, state
 * derived elsewhere): [value] hides [ERROR_DISMISS_MS] after it appeared and shows again once it
 * changed or went away and came back. [enabled] false = always shown (e.g. no data to show instead).
 */
@Composable
fun <T : Any> rememberAutoDismiss(value: T?, enabled: Boolean = true): T? {
    var expired by remember { mutableStateOf<T?>(null) }
    LaunchedEffect(value, enabled) {
        if (value == null || !enabled) {
            expired = null
            return@LaunchedEffect
        }
        delay(ERROR_DISMISS_MS)
        expired = value
    }
    return value?.takeUnless { enabled && it == expired }
}

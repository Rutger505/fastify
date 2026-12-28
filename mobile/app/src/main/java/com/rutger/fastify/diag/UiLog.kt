package com.rutger.fastify.diag

/**
 * User taps, with the screen they came from: "tap next on player -> this phone". The resulting
 * PLAY/PAUSE/transfer lines say what happened; this says what the user asked for and where.
 */
object UiLog {
    /** Route of the screen on top (Navigator keeps it current); sheets name themselves in the action. */
    @Volatile var screen: String = "-"
        private set

    fun screenChanged(route: String?) {
        val r = route ?: "-"
        if (r == screen) return
        screen = r
        AppLog.d("UI", "screen $r")
    }

    fun tap(action: String, target: String? = null) =
        AppLog.i("UI", "tap $action on $screen" + (target?.let { " -> $it" } ?: ""))
}

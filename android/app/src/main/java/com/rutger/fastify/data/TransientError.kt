package com.rutger.fastify.data

import com.rutger.fastify.diag.AppLog
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch

/**
 * Transient errors (a failed action, a refresh failing while cached data stays on screen) disappear
 * after this long. Failed loads with nothing else to show stay until retried.
 */
const val ERROR_DISMISS_MS = 10_000L

/** One pending dismiss per error field: [schedule] restarts the timer, so a repeated error gets the full time. */
class DismissTimer(private val scope: CoroutineScope) {
    private var job: Job? = null

    @Synchronized
    fun schedule(clear: () -> Unit) {
        job?.cancel()
        job = scope.launch {
            delay(ERROR_DISMISS_MS)
            clear()
        }
    }

    @Synchronized
    fun cancel() {
        job?.cancel()
        job = null
    }
}

/**
 * Auto-dismiss for an error field inside a copy()-style state: [arm] after setting the error clears
 * it [ERROR_DISMISS_MS] later, unless it was replaced by another error (instance check) meanwhile.
 * Cleared at the source, so the same error shows again when it happens again.
 */
class ErrorAutoDismiss<S>(
    scope: CoroutineScope,
    private val state: MutableStateFlow<S>,
    private val tag: String,
    private val error: (S) -> Any?,
    private val clear: (S) -> S,
) {
    private val timer = DismissTimer(scope)

    /** Schedules the current error's dismiss; no error = nothing to do. */
    fun arm() {
        val shown = error(state.value) ?: return
        timer.schedule {
            var cleared = false
            while (true) {
                val cur = state.value
                cleared = error(cur) === shown
                if (!cleared || state.compareAndSet(cur, clear(cur))) break
            }
            if (cleared) AppLog.d(tag, "error auto-dismissed after ${ERROR_DISMISS_MS / 1000} s")
        }
    }
}

/** Nullable error flow whose value clears itself [ERROR_DISMISS_MS] after each [show]. */
class TransientError<T : Any>(scope: CoroutineScope, private val tag: String) {
    private val _value = MutableStateFlow<T?>(null)
    val value: StateFlow<T?> = _value
    private val timer = DismissTimer(scope)

    fun show(error: T) {
        _value.value = error
        timer.schedule {
            if (_value.compareAndSet(error, null)) AppLog.d(tag, "error auto-dismissed after ${ERROR_DISMISS_MS / 1000} s")
        }
    }

    fun clear() {
        timer.cancel()
        _value.value = null
    }
}

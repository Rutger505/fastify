package com.rutger.fastify.data

import android.content.Context
import com.rutger.fastify.core.NormalisationLevel
import com.rutger.fastify.diag.AppLog
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow

/** Volume normalisation (Settings): on/off + level. Read by the audio renderer on every track. */
class NormalisationSettings(context: Context) {
    data class Value(val enabled: Boolean, val level: NormalisationLevel)

    private val prefs = context.getSharedPreferences("settings", Context.MODE_PRIVATE)
    private val _value = MutableStateFlow(load())
    val value: StateFlow<Value> = _value

    fun set(enabled: Boolean = _value.value.enabled, level: NormalisationLevel = _value.value.level) {
        val old = _value.value
        val new = Value(enabled, level)
        if (new == old) return
        prefs.edit().putBoolean(KEY_ENABLED, enabled).putString(KEY_LEVEL, level.name).apply()
        _value.value = new
        AppLog.i("Settings", "volume normalisation ${old.describe()} -> ${new.describe()}")
    }

    private fun load(): Value {
        val name = prefs.getString(KEY_LEVEL, null)
        val level = NormalisationLevel.entries.firstOrNull { it.name == name } ?: NormalisationLevel.NORMAL
        return Value(prefs.getBoolean(KEY_ENABLED, true), level)
    }

    private fun Value.describe() = if (enabled) "on ($level)" else "off"

    private companion object {
        const val KEY_ENABLED = "normalise_volume"
        const val KEY_LEVEL = "normalise_level"
    }
}

// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.work

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.os.BatteryManager
import android.os.Build
import androidx.core.content.ContextCompat
import com.voltget.android.core.Engine
import com.voltget.android.core.Prefs
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch

/**
 * Downloads wait for the charger, or while the battery is low, if the person asked for that. While they wait the engine
 * is told that there is no network: every kind of download already knows how to wait for one and to go on by itself.
 */
object Power {
    enum class Rest { None, Charger, Low }

    private val _rest = MutableStateFlow(Rest.None)
    val rest: StateFlow<Rest> = _rest.asStateFlow()

    private data class Battery(val plugged: Boolean, val low: Boolean)

    private var battery = Battery(plugged = true, low = false)

    /** "Download anyway": until what it was said about has passed. */
    @Volatile
    internal var allowed = false
        private set
    private var listening = false
    private lateinit var prefs: Prefs

    private val receiver = object : BroadcastReceiver() {
        override fun onReceive(context: Context, intent: Intent) = read(intent)
    }

    /** Before the engine starts: what went on last time must not run for a moment first. */
    fun watch(context: Context) {
        val app = context.applicationContext
        prefs = Prefs.of(app)
        listen(app)
        Engine.scope.launch { prefs.changes.collect { listen(app) } }
    }

    @Synchronized
    private fun listen(app: Context) {
        val wanted = prefs.onlyCharging || prefs.notWhenLow
        if (wanted && !listening) {
            listening = true
            // Android's own notice: it comes at once with how things are now.
            ContextCompat.registerReceiver(app, receiver, IntentFilter(Intent.ACTION_BATTERY_CHANGED), ContextCompat.RECEIVER_NOT_EXPORTED)?.let(::read)
        } else if (!wanted && listening) {
            listening = false
            app.unregisterReceiver(receiver)
        }
        decide()
    }

    @Synchronized
    private fun read(i: Intent) {
        val level = i.getIntExtra(BatteryManager.EXTRA_LEVEL, 100) * 100 / i.getIntExtra(BatteryManager.EXTRA_SCALE, 100).coerceAtLeast(1)
        val low = (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P && i.getBooleanExtra(BatteryManager.EXTRA_BATTERY_LOW, false)) || level <= LOW
        battery = Battery(plugged = i.getIntExtra(BatteryManager.EXTRA_PLUGGED, 0) != 0, low = low)
        decide()
    }

    private fun decide() {
        val why = reason(prefs.onlyCharging, prefs.notWhenLow, battery.plugged, battery.low)
        if (why == Rest.None) allowed = false
        val now = if (allowed) Rest.None else why
        if (_rest.value == now) return
        _rest.value = now
        Engine.networksChanged()
    }

    internal fun reason(onlyCharging: Boolean, notWhenLow: Boolean, plugged: Boolean, low: Boolean) = when {
        plugged -> Rest.None
        onlyCharging -> Rest.Charger
        notWhenLow && low -> Rest.Low
        else -> Rest.None
    }

    fun allow(context: Context) {
        synchronized(this) {
            allowed = true
            decide()
        }
        // The job that waits for the charger makes room for one that does not.
        Engine.scope.launch(Dispatchers.Main) { Transfers.restart(context.applicationContext) }
    }

    /** Android's own word for it, where the device does not say: the level its warning comes at. */
    private const val LOW = 15
}

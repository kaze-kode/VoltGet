// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.res.Configuration
import android.os.Process
import java.util.Locale

/**
 * The window in another language or text size without changing the device's, for looking at it (debug builds only):
 *
 *   adb shell setprop debug.voltget.locale ar; adb shell setprop debug.voltget.font 1.5
 *   adb shell am start -n <package>/com.voltget.android.QaActivity
 */
class QaActivity : MainActivity() {
    override fun attachBaseContext(base: Context) {
        val config = Configuration(base.resources.configuration)
        property("locale")?.let { Locale.forLanguageTag(it) }?.let {
            // What a device set to that language has too: dates and digits follow it.
            Locale.setDefault(it)
            config.setLocale(it)
            config.setLayoutDirection(it)
        }
        property("font")?.toFloatOrNull()?.let { config.fontScale = it }
        super.attachBaseContext(base.createConfigurationContext(config))
    }

    private fun property(name: String) =
        Runtime.getRuntime().exec(arrayOf("getprop", "debug.voltget.$name")).inputStream.bufferedReader().use { it.readText().trim() }.ifEmpty { null }
}

/**
 * The process ends as Android ends one it wants the memory of: at once, with nothing told (debug builds only).
 *
 *   adb shell am broadcast -n <package>/com.voltget.android.QaDie
 */
class QaDie : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) = Process.killProcess(Process.myPid())
}

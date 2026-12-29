// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import android.app.ActivityManager
import android.app.ApplicationExitInfo
import android.content.Context
import android.os.Build

/** How the last processes ended. */
internal object Crash {
    private const val WINDOW_MS = 5 * 60_000L

    private fun store(context: Context) = context.getSharedPreferences("ends", Context.MODE_PRIVATE)

    /** Kept on disk at once: it has to be there after the process ended without a word. */
    fun running(context: Context, any: Boolean) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) store(context).edit().putBoolean("running", any).commit()
    }

    /**
     * Before Android 11 nobody says how a process ended. Three that ended while something was downloading, within five
     * minutes, are taken for crashes; Android ending the app for its memory is not that quick again.
     */
    private fun endedOften(context: Context): Boolean {
        val store = store(context)
        if (!store.getBoolean("running", false)) return false
        val now = System.currentTimeMillis()
        val ends = (store.getString("times", "").orEmpty().split(',').mapNotNull { it.toLongOrNull() } + now).filter { now - it in 0 until WINDOW_MS }.takeLast(5)
        store.edit().putString("times", ends.joinToString(",")).putBoolean("running", false).commit()
        return ends.size >= 3
    }

    /**
     * Whether VoltGet crashed twice within five minutes. Downloads that ran then come back paused instead of starting by
     * themselves, so that one that ends VoltGet cannot do it over and over. Android ending the app for its memory, or the
     * person swiping it away, is not a crash.
     */
    fun endedBadly(context: Context): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.R) return endedOften(context)
        val exits = context.getSystemService(ActivityManager::class.java).getHistoricalProcessExitReasons(context.packageName, 0, 4)
        val crashes = exits.filter {
            it.reason == ApplicationExitInfo.REASON_CRASH || it.reason == ApplicationExitInfo.REASON_CRASH_NATIVE || it.reason == ApplicationExitInfo.REASON_ANR
        }
        return crashes.count { System.currentTimeMillis() - it.timestamp < WINDOW_MS } >= 2
    }
}

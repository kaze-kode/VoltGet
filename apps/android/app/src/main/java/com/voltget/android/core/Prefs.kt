// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import android.annotation.SuppressLint
import android.content.Context
import android.content.SharedPreferences
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow

/** The app's own choices. What concerns downloads is the engine's ([Engine.settings]). */
internal class Prefs private constructor(private val store: SharedPreferences) {
    private val _changes = MutableStateFlow(0)
    val changes: StateFlow<Int> = _changes

    /** `system`, `light` or `dark`. */
    var theme: String
        get() = store.getString("theme", "system") ?: "system"
        set(v) = put { putString("theme", v) }

    /** Use mobile data together with Wi-Fi. */
    var bothNetworks: Boolean
        get() = store.getBoolean("both_networks", false)
        set(v) = put { putBoolean("both_networks", v) }

    /** A `Search` by name. */
    var search: String
        get() = store.getString("search", "") ?: ""
        set(v) = put { putString("search", v) }

    /** Asked for at every request of a page, on the browser's threads. */
    @Volatile
    var blockAds: Boolean = store.getBoolean("block_ads", true)
        set(v) {
            field = v
            put { putBoolean("block_ads", v) }
        }

    /** Downloads wait until the charger is connected. */
    var onlyCharging: Boolean
        get() = store.getBoolean("only_charging", false)
        set(v) = put { putBoolean("only_charging", v) }

    /** Downloads wait while Android calls the battery low. */
    var notWhenLow: Boolean
        get() = store.getBoolean("not_when_low", false)
        set(v) = put { putBoolean("not_when_low", v) }

    /** How the list is sorted, a `Sort` by name. */
    var sort: String
        get() = store.getString("sort", "") ?: ""
        set(v) = put { putString("sort", v) }

    /** One-line rows instead of three. */
    var compactList: Boolean
        get() = store.getBoolean("compact_list", false)
        set(v) = put { putBoolean("compact_list", v) }

    /** The live overview on top of the list shows its one-line form. */
    var overviewFolded: Boolean
        get() = store.getBoolean("overview_folded", false)
        set(v) = put { putBoolean("overview_folded", v) }

    /** "When a link is shared": `ask` (the default), `queue` or `now` ([com.voltget.android.share.Rules.Mode]). */
    var shareMode: String
        get() = store.getString("share_mode", "ask") ?: "ask"
        set(v) = put(now = true) { putString("share_mode", v) }

    /** Torrent files and magnet links always open their review first, whatever [shareMode] says. */
    var reviewTorrents: Boolean
        get() = store.getBoolean("review_torrents", false)
        set(v) = put(now = true) { putBoolean("review_torrents", v) }

    var askedNotifications: Boolean
        get() = store.getBoolean("asked_notifications", false)
        set(v) = put { putBoolean("asked_notifications", v) }

    /** [now]: on disk before this returns, for what another app's share is decided by even if the process ends at once. */
    @SuppressLint("ApplySharedPref") // [now] is the point: commit() for what a share is decided by
    private inline fun put(now: Boolean = false, edit: SharedPreferences.Editor.() -> Unit) {
        store.edit().apply(edit).let { if (now) it.commit() else it.apply() }
        _changes.value++
    }

    companion object {
        @Volatile private var one: Prefs? = null
        fun of(context: Context): Prefs = one ?: synchronized(this) {
            one ?: Prefs(context.applicationContext.getSharedPreferences("app", Context.MODE_PRIVATE)).also { one = it }
        }
    }
}

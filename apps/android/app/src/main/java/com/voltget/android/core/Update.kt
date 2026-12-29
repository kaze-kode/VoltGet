// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import org.json.JSONObject

/** How VoltGet's own update stands, as the engine says it (`UpdateStatus`, crates/voltget-update). */
data class Update(
    val state: State,
    /** This build has an address to ask and a key to check with. */
    val configured: Boolean,
    val current: String,
    val version: String?,
    val published: String?,
    val notes: String,
    val size: Long?,
    val received: Long,
    val total: Long?,
    val fault: String?,
    /** The fault is one of trust: nothing is offered again but a new look. */
    val security: Boolean,
    val lastChecked: Long?,
    val mode: String,
    /** To be installed once nothing runs. */
    val waiting: Boolean,
    val justUpdated: Boolean,
    /** `available`, `ready` or `failed`, once: something to tell a person who is not looking. */
    val notice: String?,
) {
    enum class State { Idle, Checking, UpToDate, Available, Downloading, Verifying, Ready, Installing, Failed }

    val busy get() = state == State.Checking || state == State.Downloading || state == State.Verifying

    companion object {
        const val AUTOMATIC = "automatic"
        const val DOWNLOAD = "download"
        const val NOTIFY = "notify"
        const val MANUAL = "manual"

        fun read(o: JSONObject): Update {
            val r = o.optJSONObject("release")
            val name = o.optString("state").replace("_", "")
            return Update(
                state = State.entries.firstOrNull { it.name.equals(name, ignoreCase = true) } ?: State.Idle,
                configured = o.optBoolean("configured"),
                current = o.optString("current_version"),
                version = r?.text("version"),
                published = r?.text("published"),
                notes = r?.text("notes").orEmpty().trim(),
                size = r?.let { if (it.isNull("size")) null else it.optLong("size") },
                received = o.optLong("received"),
                total = if (o.isNull("total")) null else o.optLong("total"),
                fault = o.text("fault"),
                security = o.optBoolean("security"),
                lastChecked = if (o.isNull("last_checked_unix")) null else o.optLong("last_checked_unix"),
                mode = o.text("mode") ?: NOTIFY,
                waiting = o.optBoolean("waiting_for_idle"),
                justUpdated = o.optBoolean("just_updated"),
                notice = o.text("notice"),
            )
        }
    }
}

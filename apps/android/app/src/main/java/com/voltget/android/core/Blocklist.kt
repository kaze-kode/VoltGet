// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import android.content.Context

/**
 * Hosts that only serve advertising, tracking or pop-ups, asked for by another site's page. The list is VoltGet's own
 * (`assets/blocked_hosts.txt`), short, and looked up on the device; nothing is fetched and nothing is reported.
 */
class Blocklist internal constructor(private val hosts: Set<String>) {
    /** [host] or a domain it lies in is listed, and the page is not that site itself. */
    fun blocks(host: String?, page: String?): Boolean {
        val listed = listed(host?.lowercase() ?: return false) ?: return false
        return page == null || !(page.lowercase() == listed || page.lowercase().endsWith(".$listed"))
    }

    private fun listed(host: String): String? {
        var h = host
        while (true) {
            if (h in hosts) return h
            val dot = h.indexOf('.')
            if (dot < 0) return null
            h = h.substring(dot + 1)
        }
    }

    companion object {
        @Volatile private var one: Blocklist? = null

        fun of(context: Context): Blocklist = one ?: synchronized(this) {
            one ?: Blocklist(read(context.assets.open("blocked_hosts.txt").bufferedReader().use { it.readText() })).also { one = it }
        }

        internal fun read(text: String) = text.lineSequence().map { it.substringBefore('#').trim().lowercase() }.filter { it.isNotEmpty() }.toSet()
    }
}

// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.share

import com.voltget.android.ui.Links
import org.json.JSONObject

/**
 * What a share to VoltGet becomes: the decisions only, with no Android in them, so each can be tested on its own.
 * The work is [ShareWork]'s; the window that takes the share is [com.voltget.android.ShareActivity].
 */
object Rules {
    /** The setting "When a link is shared". Ask is today's behaviour and the default. */
    enum class Mode(val key: String) {
        Ask("ask"), Queue("queue"), Now("now");

        companion object {
            fun of(key: String?) = entries.firstOrNull { it.key == key } ?: Ask
        }
    }

    /** What one shared address is. */
    enum class Kind { Web, Ftp, Magnet, Other }

    fun kind(link: String): Kind = when {
        link.startsWith("http://", true) || link.startsWith("https://", true) -> Kind.Web
        link.startsWith("ftp://", true) || link.startsWith("ftps://", true) -> Kind.Ftp
        link.startsWith("magnet:", true) -> Kind.Magnet
        else -> Kind.Other
    }

    /** Where a whole share goes. */
    sealed interface Route {
        /** The add sheet (or the torrent's file list) opens, and the person decides. */
        data object Ask : Route

        /** Added without a window; [start] for "Download now". */
        data class Add(val start: Boolean) : Route
    }

    /**
     * Ask every time asks. The other two add without a window, unless the person wants every torrent and magnet
     * reviewed first and the share holds one: then the whole share is reviewed, as one decision.
     */
    fun route(mode: Mode, reviewTorrents: Boolean, links: List<String>, torrents: Int): Route = when {
        mode == Mode.Ask -> Route.Ask
        reviewTorrents && (torrents > 0 || links.any { kind(it) == Kind.Magnet }) -> Route.Ask
        else -> Route.Add(start = mode == Mode.Now)
    }

    /** The addresses in everything that was shared, each once, in order; at most what [Links.find] keeps. */
    fun links(texts: List<String?>): List<String> = Links.find(texts.filterNotNull().filter { it.isNotBlank() }.joinToString("\n"))

    // ── .torrent files ──────────────────────────────────────────────────────────────────────────────────────────────

    /** The types a .torrent comes as: its own, or what a chat app calls any file. */
    private val ANY_FILE = setOf("application/octet-stream", "binary/octet-stream", "application/x-download", "application/download", "application/force-download", "*/*", "application/*")

    /**
     * A shared file is taken as a torrent when it says so by type, or when its name ends `.torrent` and its type says
     * nothing better (Telegram and WhatsApp send `application/octet-stream`). The engine reads it and refuses what is no
     * torrent, so a wrong name costs a message, never a download.
     */
    fun isTorrent(name: String?, mime: String?): Boolean {
        val type = mime?.substringBefore(';')?.trim()?.lowercase()
        if (type == "application/x-bittorrent") return true
        val named = name?.trim()?.endsWith(".torrent", ignoreCase = true) == true
        return named && (type == null || type.isEmpty() || type in ANY_FILE)
    }

    // ── web page or file ────────────────────────────────────────────────────────────────────────────────────────────

    /** What the server said an address is. */
    sealed interface Judged {
        data object File : Judged

        /** HTML: what the person meant is most likely in the page (a video, a file behind a button). */
        data object Page : Judged
    }

    private val PAGE_TYPES = setOf("text/html", "application/xhtml+xml")

    /**
     * From the engine's `probe`: an HTML answer is a page. An answer that names no type, no size and a name without an
     * extension says nothing that makes it a file, and is treated as a page too: asking costs a tap, downloading a page
     * by mistake costs the person's data.
     */
    fun judge(contentType: String?, name: String?, size: Long?): Judged {
        val type = contentType?.substringBefore(';')?.trim()?.lowercase().orEmpty()
        if (type in PAGE_TYPES) return Judged.Page
        if (type.isEmpty() && size == null && name?.contains('.') != true) return Judged.Page
        return Judged.File
    }

    fun judge(probe: JSONObject): Judged = judge(probe.optString("content_type").takeIf { !probe.isNull("content_type") }, probe.optString("file_name"), if (probe.isNull("size")) null else probe.optLong("size"))

    // ── checking with the server, within bounds ─────────────────────────────────────────────────────────────────────

    /** The most web addresses one share asks the server about, and how many at a time. */
    const val PROBE_LIMIT = 20
    const val PROBES_AT_ONCE = 4

    /** Each answer is waited for this long; the whole share no longer than [PROBE_ALL_MS]. */
    const val PROBE_MS = 10_000L
    const val PROBE_ALL_MS = 30_000L

    /**
     * Only web addresses can be asked beforehand. More than [PROBE_LIMIT] of them in one share are not asked one by
     * one: the share goes to the add sheet, where the person sees them all and decides.
     */
    fun toProbe(links: List<String>): List<String>? = links.filter { kind(it) == Kind.Web }.takeIf { it.size <= PROBE_LIMIT }

    /** A name from the server is used when it is a real one, not the engine's stand-in for "none". */
    fun goodName(name: String?): String? = name?.trim()?.takeIf { it.isNotEmpty() && it != "download" && it.length <= 255 }

    // ── what is already in the list ─────────────────────────────────────────────────────────────────────────────────

    data class Split(val fresh: List<String>, val duplicates: Int)

    /**
     * Which of [links] are new. [preview] is the engine's `preview_batch` of the non-magnet links, one a line in the same
     * order ([batchText]); [known] are the magnets `find_existing` knew. A line the engine calls invalid stays new: the
     * engine says why when it is added, as it would for one link.
     */
    fun split(links: List<String>, preview: JSONObject?, known: Set<String>): Split {
        val batch = links.filter { kind(it) != Kind.Magnet }
        val old = HashSet<String>()
        val items = preview?.optJSONArray("items")
        if (items != null) {
            for (i in 0 until items.length()) {
                val item = items.optJSONObject(i) ?: continue
                val outcome = item.optString("outcome")
                if (outcome == "already_added" || outcome == "duplicate_line") batch.getOrNull(item.optInt("line") - 1)?.let { old += it }
            }
        }
        val fresh = links.filter { it !in old && it !in known }
        return Split(fresh, links.size - fresh.size)
    }

    fun batchText(links: List<String>): String = links.filter { kind(it) != Kind.Magnet }.joinToString("\n")
}

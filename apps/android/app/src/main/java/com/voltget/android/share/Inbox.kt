// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.share

import android.content.Context
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.FileOutputStream
import java.io.IOException

/**
 * Shares accepted in "Add to queue" or "Download now" mode, kept on disk from the moment they are accepted until the
 * engine has them (which writes its own list to disk before it answers). A share outlives the death of the process and
 * a restart of the phone: [ShareJob] and the next start of VoltGet take up what is here.
 *
 * One file a share, in the app's private files. A torrent shared as a file is copied in beside it: the other app's
 * permission to read it ends with the share.
 */
object Inbox {
    /** Not yet handed to the engine. */
    const val NEW = "new"

    /** Web pages, waiting for the person: open them in the browser, or download them anyway. */
    const val PAGES = "pages"

    /** Could not be decided without the person (the server did not answer, too many to ask): the add sheet. */
    const val ASK = "ask"

    data class Item(
        val id: String,
        val links: List<String>,
        /** Paths of the copied .torrent files. */
        val torrents: List<String>,
        val start: Boolean,
        val state: String = NEW,
        /** For [ASK]: why it was not added. */
        val reason: String? = null,
        val at: Long = System.currentTimeMillis(),
    ) {
        fun json(): JSONObject = JSONObject().put("id", id).put("links", JSONArray(links)).put("torrents", JSONArray(torrents)).put("start", start)
            .put("state", state).putOpt("reason", reason).put("at", at)

        /** Never an address in a log line. */
        override fun toString() = "Share($id, ${links.size} links, ${torrents.size} torrents, start=$start, $state)"

        companion object {
            fun of(o: JSONObject) = Item(
                o.getString("id"), o.optJSONArray("links").strings(), o.optJSONArray("torrents").strings(), o.optBoolean("start"),
                o.optString("state", NEW), o.optString("reason").takeIf { !o.isNull("reason") && it.isNotEmpty() }, o.optLong("at"),
            )
        }
    }

    fun dir(context: Context) = File(context.filesDir, "shares").apply { mkdirs() }

    fun newId(): String = "${System.currentTimeMillis()}-${(1000..9999).random()}"

    /** Where a shared .torrent is copied to. */
    fun torrentFile(context: Context, id: String, n: Int) = File(dir(context), "$id-$n.torrent")

    /** Written whole and to the disk itself before this returns: a share that was accepted is never half there. */
    @Synchronized
    fun put(context: Context, item: Item) {
        val dir = dir(context)
        val temp = File(dir, "${item.id}.json.part")
        FileOutputStream(temp).use { out ->
            out.write(item.json().toString().toByteArray())
            out.fd.sync()
        }
        if (!temp.renameTo(File(dir, "${item.id}.json"))) {
            temp.delete()
            throw IOException("the share could not be kept")
        }
    }

    @Synchronized
    fun get(context: Context, id: String): Item? = read(File(dir(context), "$id.json"))

    @Synchronized
    fun all(context: Context): List<Item> = dir(context).listFiles { f -> f.name.endsWith(".json") }.orEmpty().mapNotNull(::read).sortedBy { it.at }

    /** Done with: the record and its copied torrents. */
    @Synchronized
    fun remove(context: Context, item: Item) {
        item.torrents.forEach { File(it).delete() }
        File(dir(context), "${item.id}.json").delete()
    }

    private fun read(f: File): Item? = runCatching { Item.of(JSONObject(f.readText())) }.getOrNull()

    private fun JSONArray?.strings(): List<String> = if (this == null) emptyList() else (0 until length()).map { getString(it) }
}

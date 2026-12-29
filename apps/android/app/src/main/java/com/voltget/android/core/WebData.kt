// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import android.content.Context
import android.util.Log
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.IOException

/** An address the browser keeps. */
data class Page(val url: String, val title: String, val at: Long = 0) {
    val label get() = title.ifBlank { url }
}

/**
 * Bookmarks, history and the open tabs, in the app's own folder and nowhere else: not in a backup, not with the
 * engine. Nothing of a private tab comes here.
 */
class WebData internal constructor(private val file: File) {
    private val _bookmarks = MutableStateFlow<List<Page>>(emptyList())
    private val _history = MutableStateFlow<List<Page>>(emptyList())

    /** Newest first. */
    val bookmarks: StateFlow<List<Page>> = _bookmarks.asStateFlow()
    val history: StateFlow<List<Page>> = _history.asStateFlow()
    var tabs: List<Page> = emptyList()
        private set

    /** Which of [tabs] was shown. */
    var shown = 0
        private set

    init {
        if (file.exists()) {
            try {
                val o = JSONObject(file.readText())
                _bookmarks.value = read(o.optJSONArray("bookmarks"))
                _history.value = read(o.optJSONArray("history"))
                tabs = read(o.optJSONArray("tabs"))
                shown = o.optInt("shown")
            } catch (e: Exception) {
                Log.w("VoltGet", "The browser's list could not be read: ${e.javaClass.simpleName}")
            }
        }
    }

    fun visited(url: String, title: String) {
        if (url.length > LONGEST) return
        val now = System.currentTimeMillis()
        _history.update { old ->
            val last = old.firstOrNull()
            // The same page again, or its title arriving after it: one line, not two.
            val rest = if (last?.url == url) old.drop(1) else old
            (listOf(Page(url, title.take(TITLE).ifBlank { last?.takeIf { it.url == url }?.title.orEmpty() }, now)) + rest).take(HISTORY)
        }
        save()
    }

    fun marked(url: String) = _bookmarks.value.any { it.url == url }

    /** Put there, or taken away when it is there already. */
    fun mark(page: Page) {
        if (page.url.length > LONGEST) return
        _bookmarks.update { old -> if (old.any { it.url == page.url }) old.filter { it.url != page.url } else (listOf(page.copy(at = System.currentTimeMillis())) + old).take(BOOKMARKS) }
        save()
    }

    fun forget(page: Page) {
        _history.update { old -> old.filter { it != page } }
        save()
    }

    fun keepTabs(list: List<Page>, at: Int) {
        if (list == tabs && at == shown) return
        tabs = list.take(TABS)
        shown = at
        save()
    }

    /** Bookmarks stay: they are the person's own list, not a trace. */
    fun clear() {
        _history.value = emptyList()
        tabs = emptyList()
        shown = 0
        save()
    }

    /** What the person may mean by [typed]: bookmarks first, each address once. */
    fun suggest(typed: String): List<Page> {
        val t = typed.trim()
        if (t.length < 2) return emptyList()
        return (_bookmarks.value.asSequence() + _history.value.asSequence())
            .filter { it.url.contains(t, true) || it.title.contains(t, true) }.distinctBy { it.url }.take(6).toList()
    }

    @Synchronized
    private fun save() {
        if (saving) { again = true; return }
        saving = true
        Engine.scope.launch(Dispatchers.IO) {
            while (true) {
                val o = JSONObject().put("bookmarks", write(_bookmarks.value)).put("history", write(_history.value)).put("tabs", write(tabs)).put("shown", shown)
                try {
                    val part = File(file.path + ".new")
                    part.writeText(o.toString())
                    if (!part.renameTo(file)) throw IOException("could not be renamed")
                } catch (e: IOException) {
                    Log.w("VoltGet", "The browser's list could not be kept: ${e.javaClass.simpleName}")
                }
                synchronized(this@WebData) {
                    if (!again) { saving = false; return@launch }
                    again = false
                }
            }
        }
    }

    private var saving = false
    private var again = false

    private fun read(a: JSONArray?) = a.objects().map { Page(it.optString("url"), it.optString("title"), it.optLong("at")) }.filter { it.url.isNotEmpty() }
    private fun write(list: List<Page>) = JSONArray(list.map { JSONObject().put("url", it.url).put("title", it.title.take(TITLE)).put("at", it.at) })

    companion object {
        /** A page can give itself an address of two million letters, and a thousand of them. */
        const val LONGEST = 4000
        private const val TITLE = 200
        private const val HISTORY = 1000
        private const val BOOKMARKS = 1000
        private const val TABS = 50
        @Volatile private var one: WebData? = null

        fun of(context: Context): WebData = one ?: synchronized(this) {
            one ?: WebData(File(context.applicationContext.noBackupFilesDir, "browser.json")).also { one = it }
        }
    }
}

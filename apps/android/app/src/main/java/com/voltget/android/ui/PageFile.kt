// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import android.content.Context
import android.util.Base64
import android.webkit.URLUtil
import android.webkit.WebView
import com.voltget.android.R
import com.voltget.android.core.Engine
import com.voltget.android.core.Storage
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONObject
import org.json.JSONTokener
import java.io.File
import java.io.IOException
import java.util.UUID
import kotlin.coroutines.resume

/**
 * A file the page made itself (`blob:`, `data:`): there is no server to ask, so it is read out of the page, piece by
 * piece, and written beside the downloads. The page gets no way into the app for it: the app asks, the page answers.
 */
internal object PageFile {
    private const val MOST = 100L * 1024 * 1024

    private const val ANSWER_MS = 20_000L

    /** Letters of Base64 asked for at once; whole groups of four, so each piece is bytes by itself. */
    private const val PIECE = 1 shl 20

    private class Refused(val text: Int) : Exception()

    fun save(context: Context, v: WebView, link: String, mime: String?, go: Go) {
        val app = context.applicationContext
        Engine.scope.launch(Dispatchers.Main) {
            val part = File(app.cacheDir, "page-${UUID.randomUUID()}")
            try {
                val name = read(v, link, mime, part)
                val file = withContext(Dispatchers.IO) { place(app, part, name) }
                Storage.announce(app, file.path)
                go.say(app.getString(R.string.browser_saved, Format.ltr(Storage.shown(file.path))))
            } catch (e: Refused) {
                go.say(e.text)
            } catch (e: IOException) {
                go.say(app.getString(R.string.copy_failed, e.message ?: ""))
            } finally {
                withContext(Dispatchers.IO) { part.delete() }
            }
        }
    }

    /** `null` too when no answer comes: a view that was closed meanwhile gives none. */
    private suspend fun ask(v: WebView, js: String): Any? = withTimeoutOrNull(ANSWER_MS) {
        suspendCancellableCoroutine { c ->
            v.evaluateJavascript(js) { answer -> if (c.isActive) c.resume(runCatching { JSONTokener(answer).nextValue() }.getOrNull()) }
        }
    }

    /** Returns the file's name. */
    private suspend fun read(v: WebView, link: String, mime: String?, to: File): String {
        val key = "window.__vg" + UUID.randomUUID().toString().replace("-", "")
        val u = JSONObject.quote(link)
        ask(
            v,
            """(function(){var s=$key={};var a=[].slice.call(document.querySelectorAll('a[download]')).filter(function(x){return x.href===$u})[0];s.n=a?a.download:'';
            var x=new XMLHttpRequest();x.open('GET',$u);x.responseType='blob';x.onerror=function(){s.e='refused'};
            x.onload=function(){var b=x.response;if(b.size>$MOST){s.e='large';return}s.t=b.type;var f=new FileReader();f.onerror=x.onerror;f.onload=function(){s.d=f.result.substring(f.result.indexOf(',')+1)};f.readAsDataURL(b)};
            try{x.send()}catch(e){s.e='refused'}})()""",
        )
        try {
            var length = -1
            for (turn in 0 until 150) {
                val s = ask(v, "(function(){var s=$key;return s?{e:s.e||'',l:s.d===undefined?-1:s.d.length}:null})()") as? JSONObject ?: throw Refused(R.string.browser_made_here)
                when (s.optString("e")) {
                    "large" -> throw Refused(R.string.browser_made_large)
                    "refused" -> throw Refused(R.string.browser_made_here)
                }
                length = s.optInt("l", -1)
                if (length >= 0) break
                delay(200)
            }
            // A page may say anything: no more is read than a file of the size allowed has.
            if (length !in 0..(MOST / 3 * 4 + 8)) throw Refused(R.string.browser_made_here)
            val told = ask(v, "$key.n+'\\n'+$key.t") as? String ?: "\n"
            withContext(Dispatchers.IO) { to.outputStream().buffered() }.use { out ->
                var at = 0
                while (at < length) {
                    val piece = ask(v, "$key.d.substring($at,${at + PIECE})") as? String
                    if (piece.isNullOrEmpty()) throw Refused(R.string.browser_made_here)
                    at += piece.length
                    val bytes = try {
                        Base64.decode(piece, Base64.DEFAULT)
                    } catch (_: IllegalArgumentException) {
                        throw Refused(R.string.browser_made_here)
                    }
                    withContext(Dispatchers.IO) { out.write(bytes) }
                }
            }
            val name = told.substringBefore('\n')
            val type = told.substringAfter('\n').ifBlank { mime }
            return name.ifBlank { URLUtil.guessFileName("https://page/download", null, type) }
        } finally {
            v.evaluateJavascript("delete $key", null)
        }
    }

    /** Into the download folder, under a free name, never over another file. */
    private fun place(context: Context, part: File, wanted: String): File {
        val folder = Engine.settings.value.downloadDir?.let(::File) ?: Storage.defaultFolder(context)
        if (!folder.isDirectory && !folder.mkdirs()) throw IOException(folder.path)
        val name = clean(wanted)
        val ending = name.substringAfterLast('.', "").let { if (it.isEmpty()) "" else ".$it" }
        val stem = name.removeSuffix(ending)
        for (n in 0..999) {
            val file = File(folder, if (n == 0) name else "$stem ($n)$ending")
            if (!file.createNewFile()) continue
            try {
                part.inputStream().use { i -> file.outputStream().use { i.copyTo(it) } }
            } catch (e: IOException) {
                // No half of a file under a whole one's name.
                file.delete()
                throw e
            }
            return file
        }
        throw IOException(name)
    }

    /** A page chooses this name: no folders, no hidden file, nothing that reads as something else. */
    internal fun clean(name: String): String =
        name.map { if (it in "/\\:*?\"<>|" || it.isISOControl() || it in '\u202A'..'\u202E' || it in '\u2066'..'\u2069') '_' else it }
            .joinToString("").let(::fitting).trim().trimStart('.').ifBlank { "download" }

    /** The end of it, with the ending: Android allows 255 bytes, and a letter may take four. */
    private fun fitting(name: String): String {
        var left = LONGEST
        var from = name.length
        while (from > 0) {
            val letter = name.codePointBefore(from)
            left -= if (letter < 0x80) 1 else if (letter < 0x800) 2 else if (letter < 0x10000) 3 else 4
            if (left < 0) break
            from -= Character.charCount(letter)
        }
        return name.substring(from)
    }

    private const val LONGEST = 200
}

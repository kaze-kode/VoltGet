// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.content.Context
import android.content.Intent
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.SystemBarStyle
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.IntentCompat
import com.voltget.android.core.Engine
import com.voltget.android.core.latinFigures
import com.voltget.android.share.ShareWork
import com.voltget.android.ui.Draft
import com.voltget.android.ui.Links
import com.voltget.android.ui.Root
import com.voltget.android.work.Transfers
import com.voltget.android.work.Updates

open class MainActivity : ComponentActivity() {
    /** What another app asked for, until the window has taken it. */
    private var asked by mutableStateOf<Asked?>(null)

    sealed interface Asked {
        data class Add(val draft: Draft) : Asked
        data class Show(val id: Long) : Asked

        /** What [ShareActivity] passes on for "Ask every time": the add sheet for the links, then one for each torrent. */
        data class Many(val drafts: List<Draft>) : Asked

        /** A share kept on disk that waits for the person ([com.voltget.android.share.Inbox]). */
        data class Kept(val share: String) : Asked

        /** From the app's icon, pressed for long; or a web page someone shared, to look for what is on it. */
        data object Paste : Asked

        /** From the notification about VoltGet's own update. */
        data object Updates : Asked
        data class Browse(val url: String = "", val share: String? = null) : Asked
    }

    override fun attachBaseContext(base: Context) {
        super.attachBaseContext(base)
        latinFigures(base.resources.configuration)?.let(::applyOverrideConfiguration)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        // After a rotation the intent is the same one again, and was answered already.
        if (savedInstanceState == null) asked = read(intent)
        setContent {
            Root(asked, { asked = null }) { dark ->
                val style = if (dark) SystemBarStyle.dark(0) else SystemBarStyle.light(0, 0)
                enableEdgeToEdge(style, style)
            }
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        read(intent)?.let { asked = it }
    }

    override fun onStart() {
        super.onStart()
        Engine.setVisible(true)
        ShareWork.front = true
        Updates.setFront(this, true)
        Transfers.retryBegin(this)
    }

    override fun onStop() {
        super.onStop()
        ShareWork.front = false
        Updates.setFront(this, false)
        Engine.setVisible(false)
    }

    /**
     * Any app can send any of these, so nothing here starts a download: it fills the add sheet, and the person decides.
     * The engine is told that somebody else chose the address. Shares from other apps arrive at [ShareActivity], which
     * passes "Ask every time" on to here; the actions below stay for VoltGet's own shortcuts and tests.
     */
    private fun read(intent: Intent): Asked? {
        // From the list of recent apps: the same intent again, long after it was answered.
        if (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY != 0) return null
        return when (intent.action) {
            PASTE -> Asked.Paste
            UPDATE -> Asked.Updates
            BROWSE -> Asked.Browse(intent.getStringExtra(URL)?.takeIf { Links.find(it).singleOrNull() == it && it.startsWith("http", true) }.orEmpty(), intent.getStringExtra(SHARE))
            SHOW -> intent.getLongExtra(ID, -1).takeIf { it >= 0 }?.let { Asked.Show(it) }
            SHARED -> shared(intent)
            KEPT -> intent.getStringExtra(SHARE)?.let { Asked.Kept(it) }
            Intent.ACTION_SEND -> text(intent.getStringExtra(Intent.EXTRA_TEXT))
            Intent.ACTION_PROCESS_TEXT -> text(intent.getCharSequenceExtra(Intent.EXTRA_PROCESS_TEXT)?.toString())
            Intent.ACTION_VIEW -> intent.data?.let { uri ->
                when (uri.scheme?.lowercase()) {
                    "magnet" -> Asked.Add(Draft(uri.toString(), source = "browser_handoff"))
                    "content" -> Asked.Add(Draft(torrent = uri))
                    else -> null
                }
            }
            else -> null
        }
    }

    /** From [ShareActivity], which copied the torrents into the app's own cache. */
    private fun shared(intent: Intent): Asked? {
        val text = intent.getStringExtra(TEXT).orEmpty()
        val links = text.takeIf { it.isNotBlank() }?.let { Draft(it, source = if (intent.getBooleanExtra(MAGNET, false)) "browser_handoff" else "clipboard", shared = true, app = intent.getStringExtra(FROM)) }
        val own = java.io.File(cacheDir, "shared").canonicalPath
        val torrents = intent.getStringArrayListExtra(TORRENTS).orEmpty().map { java.io.File(it) }.filter { it.canonicalPath.startsWith(own) }.map { Draft(torrent = android.net.Uri.fromFile(it), shared = true, app = intent.getStringExtra(FROM)) }
        return listOfNotNull(links).plus(torrents).takeIf { it.isNotEmpty() }?.let { Asked.Many(it) }
    }

    private fun text(text: String?): Asked? = text?.takeIf { it.isNotBlank() }?.let { Asked.Add(Draft(Links.find(it).joinToString("\n").ifEmpty { it.take(2000) }, source = "clipboard")) }

    companion object {
        const val SHOW = "com.voltget.android.SHOW"
        const val PASTE = "com.voltget.android.PASTE"
        const val BROWSE = "com.voltget.android.BROWSE"
        const val UPDATE = "com.voltget.android.UPDATE"
        const val SHARED = "com.voltget.android.SHARED"
        const val KEPT = "com.voltget.android.KEPT"
        const val ID = "id"
        const val URL = "url"
        const val SHARE = "share"
        const val TEXT = "text"
        const val MAGNET = "magnet"
        const val TORRENTS = "torrents"
        const val FROM = "from"
    }
}

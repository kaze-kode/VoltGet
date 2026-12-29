// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Bundle
import android.provider.OpenableColumns
import android.util.Log
import android.widget.Toast
import androidx.activity.ComponentActivity
import androidx.activity.compose.setContent
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.core.content.IntentCompat
import androidx.lifecycle.lifecycleScope
import com.voltget.android.core.Engine
import com.voltget.android.core.Prefs
import com.voltget.android.core.latinFigures
import com.voltget.android.core.Storage
import com.voltget.android.share.Inbox
import com.voltget.android.share.Rules
import com.voltget.android.share.ShareJob
import com.voltget.android.share.ShareWork
import com.voltget.android.ui.Checking
import com.voltget.android.ui.VoltGetTheme
import com.voltget.android.ui.WebPagePrompt
import com.voltget.android.ui.waitText
import com.voltget.android.work.Notifications
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Deferred
import kotlinx.coroutines.async
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import java.io.File

/**
 * Where another app's share arrives: a link or several, text with links in it, a magnet, a `.torrent` file or several.
 *
 * It has no window of its own. "Ask every time" (and a torrent the person wants reviewed) goes on to VoltGet's add sheet,
 * as before. "Add to queue" and "Download now" are kept on disk at once ([Inbox]), handed to the engine, and the app is
 * not opened: a small "asking the server" card shows while the server is asked, and a web page is asked about right
 * here. Anything that takes longer goes on in the background and is told in a notification.
 */
class ShareActivity : ComponentActivity() {
    private var checking by mutableStateOf(false)
    private var pages by mutableStateOf<Inbox.Item?>(null)

    private val storage = registerForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) { storageAnswer?.complete(Storage.missingPermissions(this).isEmpty()) }
    private var storageAnswer: CompletableDeferred<Boolean>? = null
    private val notifications = registerForActivityResult(ActivityResultContracts.RequestPermission()) { notificationsAnswer?.complete(Unit) }
    private var notificationsAnswer: CompletableDeferred<Unit>? = null

    /** What was shared, before anything is copied. */
    private class Shared(val links: List<String>, val torrents: List<Uri>, val magnetOnly: Boolean)

    override fun attachBaseContext(base: Context) {
        super.attachBaseContext(base)
        latinFigures(base.resources.configuration)?.let(::applyOverrideConfiguration)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        val prefs = Prefs.of(this)
        setContent {
            VoltGetTheme(prefs.theme) {
                if (checking && pages == null) Checking()
                pages?.let { item ->
                    WebPagePrompt(
                        item.links,
                        onOpen = { url -> ShareWork.drop(this, item.id); openApp(Intent(this, MainActivity::class.java).setAction(MainActivity.BROWSE).putExtra(MainActivity.URL, url)) },
                        onAnyway = { Engine.scope.launch { ShareWork.anyway(applicationContext, item.id) }; finish() },
                        onSkip = { ShareWork.drop(this, item.id); finish() },
                    )
                }
            }
        }
        // Answered once: a share is never taken twice (the window is kept across a rotation, see the manifest).
        if (savedInstanceState != null) return finish()
        lifecycleScope.launch {
            try {
                take(read(intent) ?: return@launch nothing())
            } catch (e: Exception) {
                Log.w(TAG, "The share was not taken", e)
                Toast.makeText(applicationContext, getString(R.string.share_failed), Toast.LENGTH_LONG).show()
                finish()
            }
        }
    }

    private fun nothing() {
        Toast.makeText(applicationContext, getString(R.string.share_nothing), Toast.LENGTH_LONG).show()
        finish()
    }

    private suspend fun take(shared: Shared) {
        val prefs = Prefs.of(this)
        val route = Rules.route(Rules.Mode.of(prefs.shareMode), prefs.reviewTorrents, shared.links, shared.torrents.size)
        Log.i(TAG, "Shared: ${shared.links.size} links, ${shared.torrents.size} torrents; $route")
        if (route == Rules.Route.Ask) return ask(shared)

        // Android 8 to 10 only: without the permission nothing can be saved, and the person is asked now, not later.
        if (Storage.missingPermissions(this).isNotEmpty()) {
            val answer = CompletableDeferred<Boolean>().also { storageAnswer = it }
            storage.launch(Storage.missingPermissions(this).toTypedArray())
            if (!answer.await()) {
                Toast.makeText(applicationContext, getString(R.string.storage_refused), Toast.LENGTH_LONG).show()
                return finish()
            }
        }
        // Android 13 and later: without it the person would never hear what became of the share. Asked once, as the app does.
        if (!Notifications.allowed(this) && !prefs.askedNotifications) {
            prefs.askedNotifications = true
            val answer = CompletableDeferred<Unit>().also { notificationsAnswer = it }
            notifications.launch("android.permission.POST_NOTIFICATIONS")
            answer.await()
        }

        // Kept before anything else happens: from here on the share outlives this window, the process and a restart.
        val app = applicationContext
        val id = Inbox.newId()
        withContext(kotlinx.coroutines.Dispatchers.IO) {
            val torrents = shared.torrents.mapIndexed { n, uri -> Storage.copyTorrent(app, uri, Inbox.torrentFile(app, id, n)).path }
            ShareJob.schedule(app, laterMs = JOB_AFTER_MS)
            Inbox.put(app, Inbox.Item(id, shared.links, torrents, start = (route as Rules.Route.Add).start))
        }
        Engine.start(app)
        val work: Deferred<ShareWork.Outcome?> = Engine.scope.async { ShareWork.run(app, id) }
        val card = lifecycleScope.launch { delay(CARD_AFTER_MS); checking = true }
        val outcome = withTimeoutOrNull(WAIT_MS) { work.await() }
        card.cancel()
        checking = false
        when (outcome) {
            null -> {
                // Still asking the server: the rest goes on without a window, and is told in a notification.
                Engine.scope.launch { runCatching { work.await() }.getOrNull()?.let { ShareWork.tell(app, it) } }
                finish()
            }
            is ShareWork.Outcome.Added -> {
                ShareWork.tell(app, outcome)
                if (!Notifications.allowed(this)) Toast.makeText(app, Notifications.addedText(app, outcome), Toast.LENGTH_LONG).show()
                finish()
            }
            is ShareWork.Outcome.Pages -> {
                outcome.added?.let { ShareWork.tell(app, it) }
                pages = outcome.item
            }
            is ShareWork.Outcome.Later -> {
                ShareWork.tell(app, outcome)
                // Why it waits: the network rule's reason, or "no network", which the charger and battery rules say as their own (B-40).
                Toast.makeText(app, outcome.item.reason ?: app.waitText("offline"), Toast.LENGTH_LONG).show()
                finish()
            }
            is ShareWork.Outcome.Ask -> openApp(Intent(this, MainActivity::class.java).setAction(MainActivity.KEPT).putExtra(MainActivity.SHARE, outcome.item.id))
        }
    }

    /** As before: the add sheet, filled. Torrents are copied in first; the other app's permission ends with this window. */
    private suspend fun ask(shared: Shared) {
        val app = applicationContext
        val paths = withContext(kotlinx.coroutines.Dispatchers.IO) {
            val dir = File(app.cacheDir, "shared").apply { mkdirs() }
            val stamp = System.currentTimeMillis()
            shared.torrents.mapIndexedNotNull { n, uri -> runCatching { Storage.copyTorrent(app, uri, File(dir, "$stamp-$n.torrent")).path }.getOrNull() }
        }
        if (shared.links.isEmpty() && paths.isEmpty()) return nothing()
        openApp(
            Intent(this, MainActivity::class.java).setAction(MainActivity.SHARED)
                .putExtra(MainActivity.TEXT, shared.links.joinToString("\n"))
                .putExtra(MainActivity.MAGNET, shared.magnetOnly)
                .putExtra(MainActivity.FROM, sharer())
                .putStringArrayListExtra(MainActivity.TORRENTS, ArrayList(paths)),
        )
    }

    /** The name of the app that shared, for the sheet's title. Where Android does not let VoltGet see that app, none is said. */
    private fun sharer(): String? = runCatching {
        referrer?.takeIf { it.scheme == "android-app" }?.host?.takeIf { it != packageName }?.let { packageManager.getApplicationLabel(packageManager.getApplicationInfo(it, 0)).toString() }
    }.getOrNull()

    private fun openApp(intent: Intent) {
        startActivity(intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
        finish()
    }

    /** Everything a share can be. Only `content:` files are read: a `file:` address could point into VoltGet itself. */
    private suspend fun read(intent: Intent): Shared? = withContext(kotlinx.coroutines.Dispatchers.IO) {
        // From the list of recent apps: the same intent again, long after it was answered.
        if (intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY != 0) return@withContext null
        val texts = ArrayList<String?>()
        val streams = ArrayList<Uri>()
        var magnetView = false
        when (intent.action) {
            Intent.ACTION_SEND -> {
                texts += intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString()
                IntentCompat.getParcelableExtra(intent, Intent.EXTRA_STREAM, Uri::class.java)?.let { streams += it }
            }
            Intent.ACTION_SEND_MULTIPLE -> {
                intent.getCharSequenceArrayListExtra(Intent.EXTRA_TEXT)?.let { list -> texts += list.map { it?.toString() } }
                    ?: texts.add(intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString())
                IntentCompat.getParcelableArrayListExtra(intent, Intent.EXTRA_STREAM, Uri::class.java)?.let { streams += it.filterNotNull() }
            }
            Intent.ACTION_PROCESS_TEXT -> texts += intent.getCharSequenceExtra(Intent.EXTRA_PROCESS_TEXT)?.toString()
            Intent.ACTION_VIEW -> {
                val uri = intent.data ?: Uri.EMPTY
                when (uri.scheme?.lowercase()) {
                    "magnet" -> { texts += uri.toString(); magnetView = true }
                    "content" -> streams += uri
                    else -> {}
                }
            }
            else -> {}
        }
        // Some apps hand their files over in the clip only.
        intent.clipData?.let { clip -> for (i in 0 until clip.itemCount) clip.getItemAt(i).uri?.let { if (it !in streams) streams += it } }
        val links = Rules.links(texts)
        val torrents = streams.filter { it.scheme == "content" }.filter { uri ->
            val type = runCatching { contentResolver.getType(uri) }.getOrNull() ?: intent.type
            Rules.isTorrent(name(uri), type) || (intent.action == Intent.ACTION_VIEW && type == null)
        }
        if (links.isEmpty() && torrents.isEmpty()) null else Shared(links, torrents.take(MAX_TORRENTS), magnetView)
    }

    private fun name(uri: Uri): String? = runCatching {
        contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c -> if (c.moveToFirst()) c.getString(0) else null }
    }.getOrNull() ?: uri.lastPathSegment

    private companion object {
        const val TAG = "VoltGet-Share"

        /** The card shows only if the server takes a moment; the window waits for its answer this long at most. */
        const val CARD_AFTER_MS = 300L
        const val WAIT_MS = 6_000L

        /** The share job's first try, if the window's own did not get there: the window has had its chance by then. */
        const val JOB_AFTER_MS = 10_000L
        const val MAX_TORRENTS = 20
    }
}

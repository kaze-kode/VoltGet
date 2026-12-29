// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import android.content.Context
import android.net.Uri
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.asPaddingValues
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.SnackbarData
import androidx.compose.material3.SnackbarDuration
import androidx.compose.material3.SnackbarHost
import androidx.compose.material3.SnackbarHostState
import androidx.compose.material3.SnackbarResult
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.Stable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTagsAsResourceId
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import androidx.lifecycle.repeatOnLifecycle
import com.voltget.android.MainActivity
import com.voltget.android.R
import com.voltget.android.core.Download
import com.voltget.android.core.Engine
import com.voltget.android.core.EngineException
import com.voltget.android.core.Kept
import com.voltget.android.core.MAIN_QUEUE
import com.voltget.android.core.Prefs
import com.voltget.android.core.State
import com.voltget.android.core.Storage
import com.voltget.android.share.Inbox
import com.voltget.android.share.ShareWork
import com.voltget.android.work.Notifications
import java.io.IOException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.filterIsInstance
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONObject

private const val FILES_IN_USE = "files_in_use"

private enum class Section(val label: Int) { Downloads(R.string.nav_downloads), Browser(R.string.nav_browser), Library(R.string.nav_library), When(R.string.nav_when), Settings(R.string.nav_settings) }

/** What the screens can do besides showing. One per window. */
@Stable
class Go(private val context: Context, private val scope: CoroutineScope, private val bar: SnackbarHostState) {
    var draft by mutableStateOf<Draft?>(null)

    /** Shared together: each opens once the one before it is closed. */
    private val next = ArrayDeque<Draft>()
    /** Which list the rail shows. */
    var filter by mutableStateOf(Filter.All)
    /** The download in the inspector. */
    var selected by mutableStateOf<Long?>(null)
    /** The phone's inspector is drawn up. */
    var inspecting by mutableStateOf(false)
    /** What is searched for in the list; `null`: the list is not searched. */
    var search by mutableStateOf<String?>(null)
    var kind by mutableStateOf<Kind?>(null)
    var queue by mutableStateOf<Long?>(null)

    /** What a person would miss after the window was made again (another language, letter size or screen): as plain text, for Android to keep. */
    internal fun keep(): ArrayList<String?> = arrayListOf(filter.name, selected?.toString(), inspecting.toString(), search, kind?.name, queue?.toString(), page)
    internal fun recall(k: List<String?>) {
        if (k.size < 7) return
        filter = Filter.entries.firstOrNull { it.name == k[0] } ?: Filter.All
        selected = k[1]?.toLongOrNull()
        inspecting = k[2] == "true"
        search = k[3]
        kind = Kind.entries.firstOrNull { it.name == k[4] }
        queue = k[5]?.toLongOrNull()
        page = k[6]
    }
    var page by mutableStateOf<String?>(null)
    internal var askStorage: (() -> Unit)? = null
    internal var chooseCopy: ((Download) -> Unit)? = null
    internal var chooseCopies: ((List<Download>) -> Unit)? = null

    /** The menu of what is chosen is open; the search is to open at its kinds. */
    var chosenMenu by mutableStateOf(false)
    var atKinds by mutableStateOf(false)
    internal var pickLinks: (() -> Unit)? = null
    internal var saveLinks: ((String) -> Unit)? = null
    internal var openWhen: (() -> Unit)? = null
    internal var openList: (() -> Unit)? = null
    internal var openBrowser: ((String) -> Unit)? = null
    private var afterStorage: (() -> Unit)? = null
    private var refusedStorage: (() -> Unit)? = null

    /** The queue shown in When and how. */
    var queueShown by mutableStateOf(MAIN_QUEUE)

    /** Chosen in the list, to do something with all of them. */
    var chosen by mutableStateOf<Set<Long>>(emptySet())

    /** The browser looks for a new address for this one. */
    var refreshing by mutableStateOf<Refreshing?>(null)

    /** The dialog for it. */
    var refresh by mutableStateOf<Refreshing?>(null)

    /** While a new address is looked for, the next download of the browser is that. */
    private fun taken(d: Draft): Boolean {
        val r = refreshing ?: return false
        if (d.source != "browser_handoff" || d.text.startsWith("magnet:", true)) return false
        refreshing = null
        refresh = r.copy(found = d)
        return true
    }

    /** A running one is paused first: its address cannot be changed under it. */
    fun refresh(d: Download) {
        if (d.underWay) call("pause", "id" to d.id) { refresh = Refreshing(d) } else refresh = Refreshing(d)
    }

    fun add(d: Draft) {
        if (taken(d)) return
        if (draft == null) draft = d else next.addLast(d)
    }

    /** The add sheet closed: the next one shared with it, if any. */
    fun closed() { draft = next.removeFirstOrNull() }

    /** What a share became, while VoltGet is in front: said here, with a way back. */
    fun added(outcome: ShareWork.Outcome.Added) {
        scope.launch {
            bar.currentSnackbarData?.dismiss()
            val text = Notifications.addedText(context, outcome)
            // Its row is shown where it lies (r21-share-08).
            outcome.ids.singleOrNull()?.let { if (chosen.isEmpty()) selected = it }
            if (outcome.ids.isEmpty()) {
                bar.showSnackbar(text)
                return@launch
            }
            if (bar.showSnackbar(text, context.getString(R.string.undo), duration = SnackbarDuration.Long) == SnackbarResult.ActionPerformed) ShareWork.undo(outcome.ids.toLongArray())
        }
    }

    /** The same for a web page, which may not change what the person is looking at and about to confirm. */
    fun offer(d: Draft): Boolean = taken(d) || (draft == null).also { if (it) draft = d }
    fun open(name: String) { page = name }

    /** The list, searched among [f] and [k]. */
    fun find(f: Filter, k: Kind?, kinds: Boolean = false) { back(); openList?.invoke(); filter = f; kind = k; search = ""; atKinds = kinds }
    fun browse(url: String) { openBrowser?.invoke(url) }
    fun whenAndHow() { back(); openWhen?.invoke() }
    fun importLinks() { pickLinks?.invoke() }

    /** Addresses only, one a line: any program can read it, VoltGet among them. */
    fun exportLinks(all: Collection<Download>) { saveLinks?.invoke(all.sortedBy { it.id }.joinToString("\n", postfix = "\n") { it.url }) }
    fun details(id: Long) { selected = id; page = "download/$id" }
    fun licences() { page = "licences" }
    fun back() { page = null }

    fun say(text: Int) { say(context.getString(text)) }
    fun say(text: String, long: Boolean = false) { scope.launch { bar.currentSnackbarData?.dismiss(); bar.showSnackbar(text, duration = if (long) SnackbarDuration.Long else SnackbarDuration.Short) } }

    /** A refusal, unless what it says is told by a notice of its own ([Engine.Notice.FilesKept]), with the reason and what to do. */
    private fun refused(e: EngineException) { if (e.code != FILES_IN_USE) say(context.refusal(e)) }

    fun paste() = add(clipboardText(context)?.let { Draft(it, source = "clipboard") } ?: Draft())

    /** Ask the engine; a refusal is said to the person, never swallowed. */
    fun call(method: String, vararg args: Pair<String, Any?>, then: suspend () -> Unit = {}) {
        scope.launch {
            try {
                Engine.call(method, *args)
                then()
            } catch (e: EngineException) {
                refused(e)
            }
        }
    }

    fun act(method: String) = call(method)

    /** The same for several. One that refuses does not hold up the rest; what it says is shown once. */
    fun each(list: List<Download>, vararg args: Pair<String, Any?>, method: (Download) -> String) {
        scope.launch {
            var last: EngineException? = null
            for (d in list) {
                try {
                    Engine.call(method(d), "id" to d.id, *args)
                } catch (e: EngineException) {
                    // One that a notice tells of does not hide another reason.
                    if (last == null || e.code != FILES_IN_USE) last = e
                }
            }
            last?.let(::refused)
        }
    }

    /** Each in the way its state needs. */
    fun start(list: List<Download>) = withStorage { each(list) { if (it.state == State.Paused) "resume" else if (it.state == State.Queued) "start" else "retry_now" } }

    fun each(list: List<Download>, method: String, vararg args: Pair<String, Any?>) = each(list, *args) { method }

    fun primary(d: Download) = when {
        d.hold != null -> call("release_hold", "id" to d.id, "hold" to d.hold, "start" to true)
        d.underWay -> call("pause", "id" to d.id)
        d.state == State.Completed -> open(d)
        d.state == State.Failed || d.state == State.Cancelled -> withStorage { call("retry_now", "id" to d.id) }
        d.state == State.Queued -> withStorage { call("start", "id" to d.id) }
        else -> withStorage { call("resume", "id" to d.id) }
    }

    /** End a live recording and keep what it has: neither a pause nor a removal. */
    fun keepRecording(d: Download) = call("stop_capture", "id" to d.id)

    fun open(d: Download) { if (!Storage.open(context, d.path)) say(R.string.no_app_opens) }
    fun openFolder(d: Download) { if (!Storage.openFolder(context, d.path)) say(R.string.no_app_shows_folders) }
    fun login(d: Download, user: String, password: String) =
        call("set_download_login", "id" to d.id, "login" to JSONObject().put("username", user).put("password", password)) { Engine.call("retry_now", "id" to d.id) }
    fun saveCopy(d: Download) { chooseCopy?.invoke(d) }
    fun saveCopies(list: List<Download>) { chooseCopies?.invoke(list) }

    fun copyLink(d: Download) {
        copyText(context, d.url)
        copied()
    }

    /** Android 13 and later shows what was copied itself. */
    fun copied() { if (android.os.Build.VERSION.SDK_INT < android.os.Build.VERSION_CODES.TIRAMISU) say(R.string.link_copied) }

    /** Off the list, with a way back; the file stays. */
    fun remove(d: Download) {
        scope.launch {
            try {
                Engine.call("remove_undoable", "id" to d.id)
                if (bar.showSnackbar(context.getString(R.string.removed), context.getString(R.string.undo), duration = SnackbarDuration.Long) == SnackbarResult.ActionPerformed) {
                    Engine.call("restore_removed", "id" to d.id)
                }
            } catch (e: EngineException) {
                say(context.refusal(e))
            }
        }
    }

    /** Run [then] once VoltGet may write to the Download folder, asking first on the Androids that need it. */
    fun withStorage(refused: () -> Unit = {}, then: () -> Unit) {
        if (Storage.missingPermissions(context).isEmpty()) return then()
        afterStorage = then
        refusedStorage = refused
        askStorage?.invoke()
    }

    internal fun storageAnswered(granted: Boolean) {
        if (granted) afterStorage?.invoke() else { refusedStorage?.invoke(); say(R.string.storage_refused) }
        afterStorage = null
        refusedStorage = null
    }
}

@OptIn(androidx.compose.ui.ExperimentalComposeUiApi::class)
@Composable
fun Root(asked: MainActivity.Asked?, onTaken: () -> Unit, bars: (dark: Boolean) -> Unit) {
    val context = LocalContext.current
    val resources = LocalResources.current
    val prefs = remember { Prefs.of(context) }
    val changed by prefs.changes.collectAsStateWithLifecycle()
    val theme = remember(changed) { prefs.theme }
    val dark = isDark(theme)
    DisposableEffect(dark) { bars(dark); onDispose { } }

    VoltGetTheme(theme) {
        val scope = rememberCoroutineScope()
        val bar = remember { SnackbarHostState() }
        val go = remember { Go(context, scope, bar) }
        val browser = remember { BrowserState(context, go) }
        DisposableEffect(Unit) { onDispose { browser.destroy() } }
        var tab by rememberSaveable { mutableStateOf(Section.Downloads) }
        var kept by rememberSaveable { mutableStateOf(go.keep()) }
        // Kept by Android while VoltGet is away; the rest of the app reads it from `go`.
        remember { go.recall(kept); 0 }
        LaunchedEffect(Unit) { snapshotFlow { go.keep() }.collect { kept = it } }
        go.openWhen = { tab = Section.When }
        go.openList = { tab = Section.Downloads }
        go.openBrowser = { url ->
            tab = Section.Browser
            go.back()
            if (url.isNotEmpty()) browser.load(url)
        }

        val storage = rememberLauncherForActivityResult(ActivityResultContracts.RequestMultiplePermissions()) { go.storageAnswered(Storage.missingPermissions(context).isEmpty()) }
        go.askStorage = { storage.launch(Storage.missingPermissions(context).toTypedArray()) }
        var copying by rememberSaveable { mutableStateOf<String?>(null) }
        var several by rememberSaveable { mutableStateOf(arrayListOf<String>()) }
        val copies = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocumentTree()) { to: Uri? ->
            val from = several
            several = arrayListOf()
            if (to != null && from.isNotEmpty()) scope.launch {
                val done = withContext(Dispatchers.IO) { runCatching { for (path in from) Storage.copyInto(context, path, to) } }
                go.say(done.exceptionOrNull()?.let { resources.getString(R.string.copy_failed, it.message ?: "") } ?: resources.getString(R.string.copy_saved))
            }
        }
        go.chooseCopies = { list -> several = ArrayList(list.map { it.path }); copies.launch(null) }
        val copy = rememberLauncherForActivityResult(ActivityResultContracts.CreateDocument("*/*")) { to: Uri? ->
            val from = copying
            copying = null
            if (to != null && from != null) {
                scope.launch {
                    try {
                        withContext(Dispatchers.IO) { Storage.copyTo(context, from, to) }
                        go.say(R.string.copy_saved)
                    } catch (e: IOException) {
                        go.say(resources.getString(R.string.copy_failed, e.message ?: ""))
                    } catch (e: SecurityException) {
                        go.say(resources.getString(R.string.copy_failed, e.message ?: ""))
                    }
                }
            }
        }
        go.chooseCopy = { d -> copying = d.path; copy.launch(d.path.substringAfterLast('/')) }
        val links = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { from: Uri? ->
            if (from != null) scope.launch {
                val text = withContext(Dispatchers.IO) { runCatching { Storage.readText(context, from) }.getOrNull() }
                if (text == null || Links.find(text).isEmpty()) go.say(R.string.import_none) else go.add(Draft(text, source = "clipboard"))
            }
        }
        go.pickLinks = { links.launch(arrayOf("text/*", "application/octet-stream")) }
        var export by remember { mutableStateOf("") }
        val save = rememberLauncherForActivityResult(ActivityResultContracts.CreateDocument("text/plain")) { to: Uri? ->
            if (to != null) scope.launch {
                val done = withContext(Dispatchers.IO) { runCatching { Storage.writeText(context, to, export) } }
                go.say(done.exceptionOrNull()?.let { resources.getString(R.string.copy_failed, it.message ?: "") } ?: resources.getString(R.string.copy_saved))
            }
        }
        go.saveLinks = { export = it; save.launch("voltget-links.txt") }
        AskForNotifications(prefs)
        // Told while VoltGet is in front: at the foot, with the way there. Elsewhere it is a notification.
        LaunchedEffect(Unit) {
            Engine.update.collect { u ->
                if (u?.notice == null || !com.voltget.android.work.Updates.front || go.page == "updates") return@collect
                scope.launch {
                    if (bar.showSnackbar(title(context, u), resources.getString(R.string.update_view), duration = SnackbarDuration.Long) == SnackbarResult.ActionPerformed) { tab = Section.Settings; go.open("updates") }
                }
            }
        }
        val window = LocalWindowInfo.current
        // Shares whose web pages wait for the person, one question at a time.
        var pages by remember { mutableStateOf<List<Inbox.Item>>(emptyList()) }
        fun kept(item: Inbox.Item) {
            when (item.state) {
                Inbox.PAGES -> if (pages.none { it.id == item.id }) pages = pages + item
                Inbox.ASK -> {
                    tab = Section.Downloads
                    keptDrafts(context, item).forEach(go::add)
                    ShareWork.drop(context, item.id)
                }
            }
        }

        LaunchedEffect(asked) {
            when (asked) {
                is MainActivity.Asked.Add -> { tab = Section.Downloads; go.add(asked.draft); onTaken() }
                is MainActivity.Asked.Many -> { tab = Section.Downloads; asked.drafts.forEach(go::add); onTaken() }
                is MainActivity.Asked.Kept -> { withContext(Dispatchers.IO) { Inbox.get(context, asked.share) }?.let { kept(it) }; onTaken() }
                is MainActivity.Asked.Browse -> {
                    // A shared web page, opened from its notification: the question is answered.
                    asked.share?.let { s -> if (withContext(Dispatchers.IO) { Inbox.get(context, s) }?.state == Inbox.PAGES) ShareWork.drop(context, s) }
                    go.browse(asked.url)
                    onTaken()
                }
                MainActivity.Asked.Paste -> {
                    tab = Section.Downloads
                    // Android shows the clipboard only to a window that is looked at.
                    snapshotFlow { window.isWindowFocused }.first { it }
                    go.paste()
                    onTaken()
                }
                MainActivity.Asked.Updates -> { tab = Section.Settings; go.open("updates"); onTaken() }
                is MainActivity.Asked.Show -> { tab = Section.Downloads; Engine.ready(); if (asked.id in Engine.downloads.value) go.details(asked.id); onTaken() }
                null -> {}
            }
        }

        // What shares became while VoltGet was in front; and, once, what earlier shares left for the person.
        LaunchedEffect(Unit) {
            withContext(Dispatchers.IO) { Inbox.all(context) }.filter { it.state != Inbox.NEW }.forEach { kept(it) }
            ShareWork.said.collect { outcome ->
                when (outcome) {
                    is ShareWork.Outcome.Added -> go.added(outcome)
                    is ShareWork.Outcome.Pages -> { outcome.added?.let(go::added); kept(outcome.item) }
                    is ShareWork.Outcome.Ask -> kept(outcome.item)
                    is ShareWork.Outcome.Later -> go.say(outcome.item.reason ?: context.waitText("offline"))
                }
            }
        }

        // Files that stayed when they were to be deleted: of several removals at once in one sentence.
        LaunchedEffect(Unit) {
            val kept = LinkedHashMap<Long, Kept>()
            Engine.notices.filterIsInstance<Engine.Notice.FilesKept>().collectLatest {
                kept[it.kept.id] = it.kept
                delay(500)
                context.said(staying(kept.values)).takeIf(String::isNotEmpty)?.let { text -> go.say(text, long = true) }
                kept.clear()
            }
        }

        BackHandler(go.page == null && tab != Section.Downloads && !(tab == Section.Browser && browser.canBack)) { tab = Section.Downloads }
        BackHandler(go.page != null) { go.back() }

        val lifecycle = LocalLifecycleOwner.current
        Surface(Modifier.fillMaxSize().semantics { testTagsAsResourceId = true }, color = colors.background) {
            // A cut-out at the side of a phone on its side: nothing lies under it, and nothing inside counts it again.
            val status = WindowInsets.safeDrawing.only(WindowInsetsSides.Top).asPaddingValues().calculateTopPadding()
            val foot = WindowInsets.navigationBars.asPaddingValues().calculateBottomPadding()
            // The system's two strips stand on the panel's colour, as in every approved drawing.
            Column(Modifier.fillMaxSize().background(volt.panel).padding(top = status, bottom = foot).consumeWindowInsets(PaddingValues(top = status, bottom = foot)).background(colors.background)) {
            BoxWithConstraints(Modifier.windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Horizontal))) {
                val bottom = 0.dp
                val shape = shapeOf(maxWidth, maxHeight)
                val all by Engine.downloads.collectAsStateWithLifecycle()
                val lists = Filter.entries.map { f -> Stop(f.name, f.icon, stringResource(f.label), all.values.count(f.keep), alarm = f == Filter.Failed) }
                val places = listOf(
                    Stop("Browser", Icons.Browser, stringResource(R.string.nav_browser)),
                    Stop("Library", Icons.Folder, stringResource(R.string.nav_library)),
                    Stop("When", Icons.Settings, stringResource(R.string.nav_when)),
                    Stop("Settings", Icons.Gear, stringResource(R.string.nav_settings)),
                )
                val selected = if (tab == Section.Downloads) go.filter.name else tab.name
                val onGo: (String) -> Unit = { key ->
                    go.back()
                    val to = Section.entries.firstOrNull { it != Section.Downloads && it.name == key }
                    if (to != null) tab = to else { tab = Section.Downloads; go.filter = Filter.valueOf(key) }
                }
                val open = go.page
                val id = open?.takeIf { it.startsWith("download/") }?.substringAfter('/')?.toLong()
                val inspected = go.selected?.let(all::get)
                // Beside the list: the inspector, or the Properties it opens. Elsewhere they have the page to themselves.
                val beside = shape.pane != null && tab == Section.Downloads && (open == null || id != null)
                val sheet = if (shape.pane == null && tab == Section.Downloads && (open == null || open == "network") && go.chosen.isEmpty()) inspected else null
                // In a low window the page has the brand bar's room in the browser, and the list gives up its own head.
                val bar0 = !(shape.low && tab == Section.Browser && open == null)
                val brand = if (shape.low) 48.dp else if (shape.tablet) 60.dp else 56.dp
                val top = if (bar0) brand else 0.dp
                // Drawn up, the inspector leaves the list's name and two rows (r21-04); on an upright tablet it is 500 dp.
                val room = if (shape.wide) minOf(500.dp, maxHeight * 0.6f) else maxOf(maxHeight - brand - 192.dp, maxHeight * 0.5f)
                val width = maxWidth
                val room0 = maxHeight
                LaunchedEffect(Unit) { lifecycle.lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) { FlowHistory.keep() } }
                BackHandler(sheet != null && go.search == null && open == null) { if (go.inspecting) go.inspecting = false else go.selected = null }
                BackHandler(beside && open == null && inspected != null && go.chosen.isEmpty() && go.search == null) { go.selected = null }

                Column {
                    Box(Modifier.weight(1f)) {
                        // One tree for every window: unfolding or turning the device moves the parts and keeps what is in them.
                        Row(Modifier.fillMaxSize().padding(start = shape.rail, top = top)) {
                            Box(Modifier.weight(1f).padding(end = if (shape.half && beside) 16.dp else 0.dp)) {
                                val under = if (sheet != null) 0.dp else bottom
                                when {
                                    id != null && !beside -> DetailsScreen(id, go, under)
                                    open == "licences" -> LicencesScreen(go, under)
                                    open == "network" -> NetworkScreen(go, under)
                                    open == "stats" -> StatsScreen(go, under)
                                    open == "queues" -> QueuesScreen(go, under)
                                    open == "logins" -> LoginsScreen(go, under)
                                    open == "sharing" -> SharingScreen(go, under)
                                    open == "browser" -> BrowserSettings(go, under)
                                    open == "about" -> AboutScreen(go, under)
                                    open == "updates" -> UpdatesScreen(go, under)
                                    open == "bookmarks" || open == "history" -> PagesScreen(browser, open == "history", under)
                                    tab == Section.Downloads -> DownloadsScreen(go, under, low = shape.low, lifted = sheet != null && go.inspecting && !shape.wide, table = shape.panel, half = shape.half, tablet = shape.tablet)
                                    tab == Section.Browser -> BrowserScreen(browser, under, shape.low)
                                    tab == Section.Library -> LibraryScreen(go, under)
                                    tab == Section.When -> WhenScreen(go, under)
                                    else -> SettingsScreen(go, under)
                                }
                            }
                            val pane = shape.pane
                            if (beside && pane != null && (shape.panel || shape.half || inspected != null || id != null)) {
                                Box(Modifier.width(pane).fillMaxHeight().background(volt.raised)) {
                                    when {
                                        id != null -> key(id) { DetailsScreen(id, go, bottom) }
                                        inspected != null -> key(inspected.id) { InspectorPane(inspected, go, shape.low) }
                                        else -> Message(null, null, stringResource(R.string.choose_one))
                                    }
                                }
                            }
                        }
                        Box(Modifier.padding(top = if (shape.low) 0.dp else top)) {
                            if (shape.panel) SidePanel(lists, places, selected, prefs.bothNetworks, onGo) else Rail(lists, places, selected, reduced = shape.reduced, onGo)
                        }
                        if (bar0) Box(Modifier.padding(start = if (shape.low) shape.rail else 0.dp)) {
                            AppBar(
                                { go.add(Draft()) }, narrow = width < 340.dp, brand, { go.back(); tab = Section.Downloads; if (go.filter == Filter.Failed) go.filter = Filter.All; go.search = "" }.takeIf { shape.tablet },
                                { if (shape.low && tab == Section.Downloads) BarSpeed(all.values) { go.open("network") } },
                            ) { if (tab == Section.Browser && open == null) BrowserMenu(browser) else ListMenu(go) }
                        }
                        SnackbarHost(bar, Modifier.align(Alignment.BottomCenter).padding(horizontal = 12.dp, vertical = 10.dp).widthIn(max = 560.dp)) { Said(it) }
                    }
                    if (tab == Section.Browser && open == null && browser.tab.media.isNotEmpty() && browser.tab.url.isNotEmpty() && !browser.typing) MediaInspector(browser, go, maxOf(room0 - brand - 160.dp, room0 * 0.6f))
                    if (sheet != null) InspectorSheet(sheet, go, room, wide = shape.wide, tight = width < 340.dp)
                }
            }
            }
        }
        go.draft?.let { AddSheet(it, go) { go.closed() } }
        pages.firstOrNull()?.let { item ->
            WebPagePrompt(
                item.links,
                onOpen = { url -> pages = pages - item; ShareWork.drop(context, item.id); go.browse(url) },
                onAnyway = { pages = pages - item; scope.launch { ShareWork.anyway(context.applicationContext, item.id) } },
                onSkip = { pages = pages - item; ShareWork.drop(context, item.id) },
            )
        }
        go.refresh?.let { RefreshDialog(it, go) { go.refresh = null } }
        FullScreen(browser)
    }
}

/** A kept share for the add sheet, with why it was not added; its torrents copied where the sheet reads them. */
private fun keptDrafts(context: Context, item: Inbox.Item): List<Draft> {
    val dir = java.io.File(context.cacheDir, "shared").apply { mkdirs() }
    val torrents = item.torrents.mapNotNull { path ->
        runCatching { java.io.File(path).copyTo(java.io.File(dir, java.io.File(path).name), overwrite = true) }.getOrNull()?.let { Draft(torrent = Uri.fromFile(it), note = item.reason, shared = true) }
    }
    val links = item.links.takeIf { it.isNotEmpty() }?.let { Draft(it.joinToString("\n"), source = "clipboard", note = item.reason, shared = true) }
    return listOfNotNull(links) + torrents
}

/** What VoltGet says at the foot, dark on both themes, with a way back in yellow (r21-share-08). */
@Composable
private fun Said(data: SnackbarData) {
    val shape = RoundedCornerShape(8.dp)
    Row(
        Modifier.fillMaxWidth().background(Color(0xFF1C1D21), shape).border(1.dp, Color(0xFF3A3C42), shape).heightIn(min = 52.dp).padding(start = 16.dp, end = 6.dp, top = 8.dp, bottom = 8.dp)
            .semantics { liveRegion = LiveRegionMode.Polite },
        horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(data.visuals.message, Modifier.weight(1f), style = r21(14.0, 19.0), color = Color(0xFFF4F4F5))
        data.visuals.actionLabel?.let { Text(it, Modifier.clickable(role = Role.Button) { data.performAction() }.padding(horizontal = 10.dp, vertical = 8.dp), style = r21(14.0, 19.0, 650), color = Color(0xFFFFD60A)) }
    }
}

/**
 * How the window is divided (round 2.1, 11.4 and 11.5). [rail]: what the rail or the labelled panel takes; [pane]: the
 * inspector's width beside the list, or `null` for the sheet under it.
 */
internal class WindowShape(val rail: Dp, val pane: Dp?, val panel: Boolean, val reduced: Boolean, val low: Boolean, val wide: Boolean, val half: Boolean) {
    /** The tablet's brand bar, with search in it. */
    val tablet get() = wide && !low && !half
}

/** [height] is what the status bar leaves. */
internal fun shapeOf(width: Dp, height: Dp): WindowShape {
    // A phone on its side: the rail runs beside the brand bar, and the overview is one line in it.
    val low = height < 480.dp && width > height
    // The labelled panel, the list and the inspector at once, where the list keeps the width of a phone's.
    val panel = !low && width >= 232.dp + 380.dp + 400.dp
    val half = !low && !panel && width in 640.dp..839.dp && width > height * 0.8f
    val pane = when {
        low -> if (width >= 560.dp) minOf(330.dp, (width - 64.dp) * 0.45f) else null
        panel || width >= 840.dp -> 380.dp
        // An unfolded phone is nearly square: the list left of the hinge, the inspector right of it.
        half -> width / 2
        else -> null
    }
    // Ten places of 48 dp and the gaps, beside what the inspector's line leaves. The same with and without that line, so the
    // rail does not change when a download is chosen.
    val reduced = low || height - 56.dp - (if (pane == null) 140.dp else 0.dp) < 504.dp
    return WindowShape(if (panel) 232.dp else 64.dp, pane, panel, reduced, low, wide = width >= 600.dp, half)
}

/** Once, and only when there is something to notify about: the first download has been made. */
@Composable
private fun AskForNotifications(prefs: Prefs) {
    val context = LocalContext.current
    val any by Engine.downloads.collectAsStateWithLifecycle()
    val ask = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { }
    LaunchedEffect(any.isNotEmpty()) {
        if (any.isNotEmpty() && !prefs.askedNotifications && !Notifications.allowed(context)) {
            prefs.askedNotifications = true
            ask.launch("android.permission.POST_NOTIFICATIONS")
        }
    }
}

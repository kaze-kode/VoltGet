// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import android.content.ClipboardManager
import android.content.Context
import android.net.Uri
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.animateScrollBy
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.TextAutoSize
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Checkbox
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.rotate
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.collapse
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.error
import androidx.compose.ui.semantics.expand
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.input.VisualTransformation
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextDirection
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.DialogWindowProvider
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.voltget.android.R
import com.voltget.android.core.Engine
import com.voltget.android.core.EngineException
import com.voltget.android.core.MAIN_QUEUE
import com.voltget.android.core.Prefs
import com.voltget.android.core.Probe
import com.voltget.android.core.Read
import com.voltget.android.core.Storage
import com.voltget.android.core.objects
import com.voltget.android.share.Rules
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONArray
import org.json.JSONObject
import java.util.UUID

/** What the add sheet opens with, and who chose the address. */
data class Draft(
    val text: String = "",
    /** The engine's `DownloadSourceKind`; `null` only for what the person typed themselves. */
    val source: String? = null,
    val name: String? = null,
    val mime: String? = null,
    val cookie: String? = null,
    val referer: String? = null,
    val userAgent: String? = null,
    val torrent: Uri? = null,
    /** Typed into the site's own sign-in window in the browser. */
    val user: String? = null,
    val password: String? = null,
    /** From a private tab. */
    val private: Boolean = false,
    /** A torrent file is asked for at once. */
    val pick: Boolean = false,
    /** Why a share came here rather than being added by itself ("When a link is shared"). */
    val note: String? = null,
    /** From another app ("Ask every time"): the short sheet of r21-share-04 to 07, with the whole page one tap away. */
    val shared: Boolean = false,
    /** The name of the app that shared it, where Android says it. */
    val app: String? = null,
) {
    /** Never a cookie in a log line. */
    override fun toString() = "Draft(source=$source)"
}

/** The clipboard's text. Android tells the person that it was read, so it is read only on their press. */
fun clipboardText(context: Context): String? {
    val clip = context.getSystemService(ClipboardManager::class.java).primaryClip ?: return null
    return (0 until clip.itemCount).mapNotNull { clip.getItemAt(it).coerceToText(context)?.toString() }.joinToString("\n").takeIf { it.isNotBlank() }
}

private class PickedFile(val index: Int, val path: String, val length: Long)
private class TorrentPick(val path: String, val name: String, val files: List<PickedFile>)

@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
fun AddSheet(draft: Draft, go: Go, onDone: () -> Unit) {
    val context = LocalContext.current
    val resources = LocalResources.current
    val scope = rememberCoroutineScope()
    val settings by Engine.settings.collectAsStateWithLifecycle()
    val defaultDir by Engine.defaultDir.collectAsStateWithLifecycle()
    val adapters by Engine.adapters.collectAsStateWithLifecycle()

    // What the fields start from; pasting into the open sheet starts them again.
    var from by remember(draft) { mutableStateOf(draft) }
    val given = remember(from) { Links.find(from.text).let { if (it.isEmpty()) from.text.trim() else it.joinToString("\n") } }
    var text by rememberSaveable(from.text) { mutableStateOf(given) }
    var name by rememberSaveable(from.text) { mutableStateOf(from.name ?: "") }
    var nameEdited by rememberSaveable(from.text) { mutableStateOf(false) }
    var more by rememberSaveable(from.text) { mutableStateOf(false) }
    var user by rememberSaveable(from.text) { mutableStateOf(from.user ?: "") }
    // A password is never put in the saved state, which Android writes to disk.
    var password by remember(from) { mutableStateOf(from.password ?: "") }
    val queues by Engine.queues.collectAsStateWithLifecycle()
    val all by Engine.downloads.collectAsStateWithLifecycle()
    val there = remember(all) { all.values.associateBy { it.url } }
    var queue by rememberSaveable { mutableStateOf(MAIN_QUEUE) }
    /** How many addresses a pattern stands for, and the first and last of them. */
    var many by remember(from) { mutableStateOf<Many?>(null) }
    var checksum by rememberSaveable(from.text) { mutableStateOf("") }
    /** Where this one is saved, and over what it may run, when that is not what the settings say. */
    var folder by rememberSaveable(from.text) { mutableStateOf<String?>(null) }
    var unmetered by rememberSaveable(from.text) { mutableStateOf(false) }
    var limit by rememberSaveable(from.text) { mutableStateOf<Long?>(null) }
    /** The short sheet of a share, until the person opens the whole page. */
    var short by rememberSaveable(draft) { mutableStateOf(draft.shared) }
    /** Of several links, those the person does not want. */
    var left by remember(from) { mutableStateOf<Set<String>>(emptySet()) }
    var asked by remember(from) { mutableStateOf<Map<String, Probe>>(emptyMap()) }
    var probe by remember(from) { mutableStateOf<Probe?>(null) }
    var problem by remember(from) { mutableStateOf<String?>(null) }
    /** What became of the last press of Add, while something of it is left to do. Unlike [problem] it outlives the questions about the address. */
    var outcome by remember(from) { mutableStateOf<String?>(null) }
    /** What was left in the field when some of several links were added: still chosen by whoever wrote them. */
    var rest by rememberSaveable(from.text) { mutableStateOf<String?>(null) }
    /** One addition for each link of this sheet, however often it is pressed: the engine makes a second one for a new key only. */
    var once by rememberSaveable(from.text) { mutableStateOf(UUID.randomUUID().toString()) }
    var asking by remember(from) { mutableStateOf(false) }
    var exists by remember(from) { mutableStateOf(false) }
    var busy by remember(from) { mutableStateOf(false) }
    var torrent by remember(from) { mutableStateOf<TorrentPick?>(null) }
    var chosen by remember(from) { mutableStateOf<Set<Int>>(emptySet()) }
    /** The server answered with a web page, and the person has not said "download it anyway". */
    var anyway by remember(from) { mutableStateOf(false) }

    val links = remember(text) { Links.find(text) }
    /** Of several links, those not in the list yet. */
    var split by remember(text) { mutableStateOf<Rules.Split?>(null) }
    // A page that offers `Show.[01-12].zip` means one file of that name.
    // Nor is one of several links a pattern because the others are added.
    val pattern = remember(text) { if ((from.source == "browser_handoff" && text.trim() == given) || text == rest) null else Links.pattern(text) }
    val one = links.singleOrNull()?.takeIf { pattern == null }
    val magnet = one?.startsWith("magnet:", true) == true
    // An address the person changed is the person's own; anything else was chosen by whoever wrote it. What came with
    // the address (a cookie above all) goes with that address only.
    val untouched = text.trim() == given || text == rest
    val source = from.source?.takeIf { untouched }
    val with = if (untouched) from else Draft()
    // Name, login and checksum are asked for one plain link, and count for nothing else, whatever was typed before.
    val single = torrent == null && one != null && !magnet
    val sum = Checksum256(checksum, applies = single)

    suspend fun read(uri: Uri) {
        try {
            val file = withContext(Dispatchers.IO) { Storage.takeTorrent(context, uri) }
            Engine.ready()
            val o = Engine.call("inspect_torrent", "path" to file.path) as JSONObject
            val files = o.getJSONArray("files").objects().map { PickedFile(it.getInt("index"), it.getString("path"), it.getLong("length")) }
            torrent = TorrentPick(file.path, o.getString("name"), files)
            chosen = files.map { it.index }.toSet()
            problem = null
        } catch (e: CancellationException) {
            throw e
        } catch (_: Exception) {
            problem = resources.getString(R.string.error_torrent_invalid)
        }
    }
    LaunchedEffect(from.torrent) { from.torrent?.let { read(it) } }
    val pickTorrent = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri -> if (uri != null) scope.launch { read(uri) } }
    var picked by rememberSaveable { mutableStateOf(false) }
    LaunchedEffect(Unit) {
        if (draft.pick && !picked) {
            picked = true
            pickTorrent.launch(TORRENT)
        }
    }
    var now by rememberSaveable { mutableStateOf(true) }
    var choosing by remember { mutableStateOf<String?>(null) }

    // Ask the server once the person stops typing: its name for the file, its size, whether a pause can resume.
    LaunchedEffect(one, source) {
        probe = null
        problem = null
        exists = false
        if (one == null || magnet || torrent != null) return@LaunchedEffect
        asking = true
        try {
            delay(if (untouched) 0 else 500)
            Engine.ready()
            exists = Engine.call("find_existing", "url" to one) != null
            // Only a web server can be asked beforehand.
            if (!one.startsWith("http", true)) return@LaunchedEffect
            val ctx = JSONObject().putOpt("cookie", with.cookie).putOpt("referrer", with.referer).putOpt("user_agent", with.userAgent)
            val p = Read.probe(Engine.call("probe", "url" to one, "context" to ctx, "source" to origin(source)) as JSONObject)
            probe = p
            if (!nameEdited && with.name == null) name = p.name
        } catch (e: EngineException) {
            problem = context.refusal(e)
        } finally {
            asking = false
        }
    }

    // Several links: which are in the list already, by the engine's own rule, before anything is created.
    LaunchedEffect(links, pattern) {
        split = null
        if (links.size < 2 || pattern != null) return@LaunchedEffect
        delay(if (untouched) 0 else 300)
        try {
            Engine.ready()
            val text = Rules.batchText(links)
            val preview = if (text.isEmpty()) null else Engine.call("preview_batch", "text" to text, "patterns" to false) as? JSONObject
            val known = links.filter { Rules.kind(it) == Rules.Kind.Magnet && Engine.call("find_existing", "url" to it) != null }.toSet()
            split = Rules.split(links, preview, known)
        } catch (e: EngineException) {
            problem = context.refusal(e)
        }
    }

    // In the sheet of a share each link is shown with its own name and size, as its server says them.
    LaunchedEffect(split, short) {
        val fresh = split?.fresh ?: return@LaunchedEffect
        if (!short) return@LaunchedEffect
        for (some in Rules.toProbe(fresh).orEmpty().chunked(Rules.PROBES_AT_ONCE)) coroutineScope {
            for (link in some) launch {
                val p = withTimeoutOrNull(Rules.PROBE_MS) {
                    try {
                        Read.probe(Engine.call("probe", "url" to link, "context" to JSONObject(), "source" to origin(source)) as JSONObject)
                    } catch (_: EngineException) {
                        null
                    }
                }
                if (p != null) asked = asked + (link to p)
            }
        }
    }

    LaunchedEffect(pattern) {
        many = null
        if (pattern == null) return@LaunchedEffect
        delay(300)
        try {
            Engine.ready()
            val o = Engine.call("preview_batch", "text" to pattern, "patterns" to true) as JSONObject
            val items = o.optJSONArray("items").objects()
            val tally = Tally.of(o)
            val fresh = items.filter { it.optString("outcome") == "added" }.map { it.optString("url") }
            many = Many(o.optInt("new"), fresh.firstOrNull(), fresh.lastOrNull().takeIf { !o.optBoolean("truncated") })
            if (o.optInt("new") == 0) problem = tally.refused.firstOrNull()?.let { context.refusal(it) } ?: resources.getString(if (o.optInt("duplicates") > 0) R.string.add_exists else R.string.add_pattern_bad)
        } catch (e: EngineException) {
            problem = context.refusal(e)
        }
    }

    val wanted = (split?.fresh ?: links).filter { it !in left }
    val rules = JSONObject().put("limit_bps", limit ?: JSONObject.NULL).put("interfaces", JSONObject().put("allowed", JSONArray()).put("exclude_metered", unmetered)).put("strict_resume", JSONObject.NULL)

    fun submit(start: Boolean) {
        if (busy) return
        busy = true
        outcome = null
        go.withStorage({ busy = false }) {
            scope.launch {
                try {
                    Engine.ready()
                    val t = torrent
                    if (t != null) {
                        val files = chosen.sorted().takeIf { it.size < t.files.size }?.let { JSONArray(it) }
                        Engine.call("create", "request" to request("", null, start, source, queue, rules, folder), "torrentPath" to t.path, "torrentFiles" to files, "byUser" to true)
                    } else if (pattern != null) {
                        val batch = JSONObject().put("text", pattern).put("patterns", true).put("start", start).put("queue", queue).put("destination_dir", folder.orEmpty()).put("policy", rules)
                        val tally = Tally.of(Engine.call("create_batch", "request" to batch) as JSONObject)
                        if (tally.added == 0) {
                            outcome = if (tally.refused.isEmpty()) resources.getString(R.string.add_exists) else context.said(tally)
                            busy = false
                            return@launch
                        }
                        // What is there already is not added by another press either: the sheet has nothing left to do.
                        if (!tally.whole) go.say(context.said(tally), long = true)
                    } else {
                        val tally = addEach(wanted) { link ->
                            val request = request(link, name.trim().takeIf { single && it.isNotEmpty() }, start, source, queue, rules, folder, with.private)
                                .put("idempotency_key", UUID.nameUUIDFromBytes("$once $link".toByteArray()).toString())
                            if (one != null) request.putOpt("cookie", with.cookie).putOpt("referer", with.referer).putOpt("user_agent", with.userAgent).putOpt("mime_hint", with.mime)
                            if (single) {
                                if (user.isNotBlank()) request.put("login", JSONObject().put("username", user).put("password", password))
                                request.putOpt("expected_sha256", sum.value)
                            }
                            Engine.call("create", "request" to request, "byUser" to true)
                        }
                        if (!tally.whole) {
                            // Only what failed stays, so that Add does not add the others once more.
                            if (tally.added > 0) {
                                if (untouched) rest = tally.left
                                text = tally.left
                            }
                            outcome = context.said(tally)
                            busy = false
                            return@launch
                        }
                        once = UUID.randomUUID().toString()
                    }
                    onDone()
                } catch (e: EngineException) {
                    problem = context.refusal(e)
                    busy = false
                }
            }
        }
    }

    val count = if (pattern != null) many?.count ?: 0 else wanted.size
    val can = !busy && sum.good && (count > 0 || (torrent != null && chosen.isNotEmpty()))
    // A web page: what the person meant is on it, and VoltGet's browser finds it. The page itself only on their word.
    val page = one?.takeIf { !magnet && torrent == null && !anyway && probe?.let { p -> Rules.judge(p.type, p.name, p.size) } == Rules.Judged.Page }
    val t = torrent
    // What the server said stands under the address it was asked about.
    val onMobile = adapters.filter { it.usable }.let { net -> net.isNotEmpty() && net.all { it.kind == "mobile" } }
    // Read before it is chosen, as in DetailsScreen: never a composable call behind ?:.
    val notLink = stringResource(R.string.add_not_link)
    val wrong = outcome ?: problem ?: notLink.takeIf { text.isNotBlank() && links.isEmpty() && t == null }
    val warnings = listOfNotNull(
        from.note?.takeIf { untouched || t != null },
        split?.let { if (it.fresh.isEmpty()) stringResource(R.string.add_all_known) else if (it.duplicates > 0 && !short) stringResource(R.string.add_new_known, it.fresh.size, it.duplicates) else null },
        if (exists) stringResource(R.string.add_exists) else null,
        if (source != null && one?.startsWith("http://", true) == true) stringResource(R.string.insecure_title) else null,
        if (onMobile) stringResource(R.string.add_on_mobile) else null,
    )
    val prefs = remember { Prefs.of(context) }
    val place = folder ?: settings.downloadDir ?: defaultDir
    val name1 = queues.firstOrNull { it.id == queue }?.let { queueName(it) } ?: stringResource(R.string.queue_main)
    // What the settings allow, said as this download will have it.
    val asSet = stringResource(if (settings.excludeMetered) R.string.set_wifi_only else if (prefs.bothNetworks) R.string.nets_both else R.string.nets_one).let { if (prefs.bothNetworks && !settings.excludeMetered) "$it (" + stringResource(R.string.volt_boost) + ")" else it }
    val over = if (unmetered) stringResource(R.string.set_wifi_only) else asSet

    if (short) {
        ShareSheet(onDone) { wide ->
            val title = stringResource(if (page != null) R.string.web_page_title else if (t != null || magnet) R.string.add_torrent_title else if (links.size > 1) R.string.add_titles else R.string.add_title)
            Row(Modifier.fillMaxWidth().padding(start = if (wide) 20.dp else 16.dp, end = if (wide) 20.dp else 16.dp, top = if (wide) 12.dp else 2.dp, bottom = 8.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(title, Modifier.alignByBaseline().semantics { heading() }, style = r21(if (wide) 19.0 else 18.0, 24.0, 650, -.01))
                draft.app?.let { Text(stringResource(R.string.share_from, it), Modifier.alignByBaseline().weight(1f), style = Type21.small, color = colors.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis) }
            }
            val ends = if (wide) 20.dp else 16.dp
            Column(Modifier.weight(1f, fill = false).verticalScroll(rememberScrollState())) {
                when {
                    page != null -> LinkRow(Icons.Browser, 24.dp, Format.ltr(page.substringAfter("://")), stringResource(R.string.web_page_says), ends, tag = "add-web-page")
                    t != null -> {
                        LinkRow(Icons.Page, 24.dp, t.name, listOf(stringResource(R.string.share_file), pluralStringResource(R.plurals.statistics_files, t.files.size, Format.count(context, t.files.size)), Format.size(context, t.files.sumOf { it.length })).joinToString(" · "), ends)
                        for (it in t.files) FileRow(it.path, it.length, it.index in chosen, ends) { on -> chosen = if (on) chosen + it.index else chosen - it.index }
                    }
                    magnet -> {
                        val named = remember(text) { Uri.parse(one.orEmpty().replaceFirst("magnet:?", "magnet://x?")).getQueryParameter("dn") }
                        LinkRow(Icons.Magnet, 24.dp, named ?: stringResource(R.string.kind_torrent), one.orEmpty(), ends)
                        LinkRow(Icons.Clock, 20.dp, stringResource(R.string.magnet_later), stringResource(R.string.magnet_later_explained), ends, light = true)
                    }
                    links.size > 1 -> {
                        val said = split
                        FlowRow(Modifier.padding(start = ends, end = ends, bottom = 6.dp)) {
                            Text(pluralStringResource(R.plurals.links_found, links.size, links.size), style = r21(14.0, 19.0, 700))
                            if (said != null) {
                                Text(" · ", style = r21(14.0, 19.0))
                                Text(stringResource(R.string.add_new_known, said.fresh.size, said.duplicates), style = r21(14.0, 19.0))
                            }
                        }
                        for (link in links) {
                            val new = said == null || link in said.fresh
                            val p = asked[link]
                            val called = p?.name ?: Uri.decode(link.substringBefore('?').trimEnd('/').substringAfterLast('/')).ifEmpty { host(link) }
                            CheckRow(
                                new && link !in left, new && said != null, Kind.ofName(called), called,
                                if (new) listOfNotNull(p?.size?.let { Format.size(context, it) }, host(link).takeIf { it.isNotEmpty() }?.let(Format::ltr)).joinToString(" · ") else listOfNotNull(stringResource(R.string.share_none_new), there[link]?.let(context::stateText)?.replaceFirstChar { it.lowercase(resources.configuration.locales[0]) }).joinToString(" · "), ends,
                            ) { on -> left = if (on) left - link else left + link }
                        }
                    }
                    one != null -> {
                        LinkRow(Kind.ofName(name), 26.dp, name.ifEmpty { host(one) }, null, ends) { Answer(probe, asking, wrong, emptyList()) }
                        LinkRow(Icons.Link, 20.dp, null, one, ends)
                    }
                    else -> LinkRow(Icons.Link, 20.dp, null, text, ends) { Answer(null, false, wrong, emptyList()) }
                }
                if (wrong != null && (links.size > 1 || t != null || magnet)) Answer(null, false, wrong, emptyList(), Modifier.padding(horizontal = ends, vertical = 4.dp))
                for (w in warnings) Text(w, Modifier.padding(horizontal = ends, vertical = 2.dp), style = Type21.note, color = volt.warn)
                // Where it goes and by which rules; the arrow opens the whole page, where everything can be changed.
                if (page == null) LinkRow(Icons.Folder, 20.dp, Format.ltr(Storage.shown(place)), "$name1 · $over", ends, go = { short = false }, tag = "add-whole")
            }
            Column(Modifier.fillMaxWidth().padding(horizontal = ends, vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                if (page != null) {
                    Primary(stringResource(R.string.web_page_open), Modifier.fillMaxWidth().testTag("add-open-page"), icon = Icons.Browser) { onDone(); go.browse(page) }
                    Text(stringResource(R.string.web_page_finds), Modifier.fillMaxWidth(), style = Type21.note, color = colors.onSurfaceVariant, textAlign = TextAlign.Center)
                    Outlined(stringResource(R.string.web_page_anyway), Modifier.fillMaxWidth().testTag("add-page-anyway"), icon = Icons.Page) { anyway = true }
                    Text(stringResource(R.string.web_page_always), style = r21(12.0, 17.0), color = volt.textTertiary)
                } else {
                    val size = t?.let { of -> Format.size(context, of.files.filter { it.index in chosen }.sumOf { it.length }) }
                    val label = when {
                        t != null && t.files.size > 1 -> pluralStringResource(R.plurals.download_files, chosen.size, Format.count(context, chosen.size), size.orEmpty())
                        links.size > 1 -> stringResource(R.string.download_this, Format.count(context, count))
                        else -> stringResource(R.string.add_start)
                    }
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.End), verticalAlignment = Alignment.CenterVertically) {
                        if (wide) Btn(stringResource(R.string.cancel), edge = false, onClick = onDone)
                        if (wide) Btn(label, Modifier.testTag("add-start"), Icons.Down, yellow = true, enabled = can) { submit(true) }
                        else Primary(label, Modifier.weight(1f).testTag("add-start"), can, Icons.Down) { submit(true) }
                        if (links.size == 1 && t == null && !magnet) Btn(stringResource(R.string.add_later), Modifier.testTag("add-paused"), enabled = can) { submit(false) }
                    }
                }
            }
        }
        return
    }

    val field = remember { FocusRequester() }
    var menu by remember { mutableStateOf(false) }
    FormPage(
        stringResource(R.string.add_title), onDone,
        top = {
            AppBar({ if (t == null) runCatching { field.requestFocus() } }, narrow = LocalConfiguration.current.screenWidthDp < 340, 56.dp, null) {
                Box {
                    Act(Icons.More, stringResource(R.string.more), Modifier.testTag("add-menu"), size = 20.dp) { menu = true }
                    Menu(menu, { menu = false }) {
                        DropdownMenuItem({ Text(stringResource(R.string.paste_link), style = r21(15.0, 20.0)) }, { menu = false; clipboardText(context)?.let { from = Draft(it, source = "clipboard") } }, leadingIcon = { Icon(Icons.Paste, null, Modifier.size(18.dp), tint = colors.onSurfaceVariant) })
                        DropdownMenuItem({ Text(stringResource(R.string.add_torrent), style = r21(15.0, 20.0)) }, { menu = false; pickTorrent.launch(TORRENT) }, leadingIcon = { Icon(Icons.Magnet, null, Modifier.size(18.dp), tint = colors.onSurfaceVariant) })
                    }
                }
            }
        },
        foot = {
            if (page != null) {
                Primary(stringResource(R.string.web_page_open), Modifier.fillMaxWidth().testTag("add-open-page"), icon = Icons.Browser) { onDone(); go.browse(page) }
                Outlined(stringResource(R.string.web_page_anyway), Modifier.fillMaxWidth().padding(top = 8.dp).testTag("add-page-anyway"), icon = Icons.Page) { anyway = true }
            } else Primary(if (count > 1) pluralStringResource(R.plurals.add_many, count, count) else stringResource(R.string.add_start), Modifier.fillMaxWidth().testTag("add-start"), can, Icons.Down) { submit(now) }
        },
    ) {
        val scroll = rememberScrollState()
        LaunchedEffect(more) {
            // Where the options open below the edge, opening them has to show some.
            if (more) {
                withFrameNanos {}
                scroll.animateScrollBy(scroll.viewportSize * 0.6f)
            }
        }
        Column(Modifier.fillMaxSize().verticalScroll(scroll).padding(start = 16.dp, end = 16.dp, top = 4.dp), verticalArrangement = Arrangement.spacedBy(14.dp)) {
            if (t == null) {
                Field(
                    text, { text = it; outcome = null }, stringResource(R.string.add_link), "add-link", hint = stringResource(R.string.add_link_hint), lines = if ('\n' in text.trim()) 4 else 1, icon = Icons.Link, focus = field,
                    keyboard = KeyboardOptions(KeyboardCapitalization.None, autoCorrectEnabled = false, keyboardType = KeyboardType.Uri, imeAction = ImeAction.Done),
                    trailing = {
                        if (text.isNotEmpty()) Act(Icons.Close, stringResource(R.string.clear_text), tint = colors.onSurfaceVariant, size = 18.dp) { text = ""; outcome = null }
                        else Act(Icons.Paste, stringResource(R.string.paste_link), Modifier.testTag("add-paste"), size = 18.dp) { clipboardText(context)?.let { from = Draft(it, source = "clipboard") } }
                    },
                    below = if (probe != null || asking || wrong != null || warnings.isNotEmpty()) { { Answer(probe, asking, wrong, warnings) } } else null,
                )
                if (text.isBlank()) Outlined(stringResource(R.string.add_torrent), Modifier.testTag("add-torrent"), icon = Icons.Magnet) { pickTorrent.launch(TORRENT) }
            } else {
                TorrentFiles(t, chosen) { chosen = it }
                if (wrong != null || warnings.isNotEmpty()) Answer(null, false, wrong, warnings)
            }
            if (page != null) Column(Modifier.testTag("add-web-page"), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Text(stringResource(R.string.web_page_title), style = type.titleMedium)
                Text(stringResource(R.string.web_page_explained), style = type.bodyMedium, color = colors.onSurfaceVariant)
            }
            many?.takeIf { it.count > 0 }?.let { m ->
                Column(Modifier.testTag("add-many")) {
                    for (u in listOfNotNull(m.first, "…".takeIf { m.count > 2 }, m.last.takeIf { m.count > 1 })) Text(u, style = type.bodySmall.copy(textDirection = TextDirection.Ltr), color = colors.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.StartEllipsis)
                }
            }
            if (single || (t == null && text.isBlank())) Field(name, { name = it; nameEdited = true }, stringResource(R.string.add_name), "add-name")

            val where: @Composable (Modifier) -> Unit = { m -> Pick(stringResource(R.string.add_folder), Format.ltr(Storage.shown(place)), "add-folder", m) { choosing = "folder" } }
            val line: @Composable (Modifier) -> Unit = { m -> Pick(stringResource(R.string.queue), name1, "add-queue", m) { choosing = "queue" } }
            if (largeLetters()) { where(Modifier.fillMaxWidth()); line(Modifier.fillMaxWidth()) }
            else Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) { where(Modifier.weight(1f)); line(Modifier.weight(1f)) }
            Pick(stringResource(R.string.detail_networks), over, "add-networks", Modifier.fillMaxWidth(), Icons.Bolt) { choosing = "networks" }
            if (single || (t == null && text.isBlank())) Field(
                checksum, { checksum = it }, stringResource(R.string.add_checksum), "add-checksum", error = if (sum.good) null else stringResource(R.string.add_bad_checksum), icon = Icons.Hash, mono = true,
                below = { Text(stringResource(R.string.add_checksum_explained), style = r21(12.5, 17.0), color = colors.onSurfaceVariant) },
            )
            Column {
                Row(
                    Modifier.fillMaxWidth().clickable(role = Role.Button) { more = !more }.semantics { if (more) collapse { more = false; true } else expand { more = true; true } }.testTag("add-more").heightIn(min = 48.dp),
                    horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(stringResource(R.string.add_options), Modifier.weight(1f), style = Type21.name)
                    if (!more) Text(stringResource(if (single) R.string.add_options_what else R.string.limit), style = Type21.small, color = colors.onSurfaceVariant)
                    Icon(Icons.Expand, null, Modifier.size(18.dp).rotate(if (more) 180f else 0f), tint = colors.onSurfaceVariant)
                }
                AnimatedVisibility(more) {
                    Column(Modifier.padding(top = 4.dp, bottom = 12.dp), verticalArrangement = Arrangement.spacedBy(14.dp)) {
                        if (single) {
                            Field(user, { user = it }, stringResource(R.string.add_user), "add-user")
                            Field(password, { password = it }, stringResource(R.string.add_password), "add-password", secret = true)
                        }
                        Pick(stringResource(R.string.limit), limit?.let { Format.rate(context, it) } ?: stringResource(R.string.limit_none), "add-limit", Modifier.fillMaxWidth(), Icons.Gauge) { choosing = "limit" }
                        Text(stringResource(R.string.add_range_tip), style = type.bodySmall, color = colors.onSurfaceVariant)
                    }
                }
                Row(
                    Modifier.fillMaxWidth().toggleable(now, role = Role.Switch) { now = it }.testTag("add-start-now").heightIn(min = 48.dp), horizontalArrangement = Arrangement.SpaceBetween, verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(stringResource(R.string.start_now), style = r21(15.0, 20.0))
                    Toggle(now)
                }
            }
        }
    }
    when (choosing) {
        "queue" -> Choose(stringResource(R.string.queue), queues.map { it.id to queueName(it) }, queue, { choosing = null }) { queue = it }
        "folder" -> {
            val choices = (Storage.choices().map { it.path } + (settings.downloadDir ?: defaultDir)).distinct()
            Choose(stringResource(R.string.add_folder), choices.map { it to Format.ltr(Storage.shown(it)) }, place, { choosing = null }) { folder = it.takeIf { c -> c != (settings.downloadDir ?: defaultDir) } }
        }
        "networks" -> Choose(
            stringResource(R.string.detail_networks), listOfNotNull(false to asSet, (true to stringResource(R.string.set_wifi_only)).takeIf { !settings.excludeMetered }), unmetered && !settings.excludeMetered, { choosing = null },
        ) { unmetered = it }
        "limit" -> LimitDialog(stringResource(R.string.limit), limit, { choosing = null }) { limit = it }
    }
}

private val TORRENT = arrayOf("application/x-bittorrent", "application/octet-stream")

private class Many(val count: Int, val first: String?, val last: String?)

private fun origin(source: String?, private: Boolean = false): JSONObject? =
    source?.let { JSONObject().put("kind", it).put("browser", if (it.startsWith("browser")) "VoltGet" else JSONObject.NULL).put("private", private) }

private fun request(url: String, name: String?, start: Boolean, source: String?, queue: Long, rules: JSONObject, folder: String?, private: Boolean = false): JSONObject = JSONObject()
    .put("url", url)
    .put("destination_dir", folder.orEmpty())
    .putOpt("file_name", name)
    .put("policy", rules)
    .put("start_immediately", start)
    .put("queue", queue)
    .putOpt("source", origin(source, private))

/**
 * The engine's refusal. The two a person meets on a phone every day are said in the app's language; the rest are the
 * engine's own words, without the name of the part they came from.
 */
fun Context.refusal(e: EngineException): String {
    val said = e.message.orEmpty().substringAfter(": ", e.message.orEmpty()).trim()
    return when {
        e.code == Engine.NO_ANSWER -> getString(R.string.no_answer)
        e.code == Engine.NO_ANSWER_YET -> getString(R.string.no_answer_yet)
        "no usable network adapter" in said -> getString(R.string.error_no_interface)
        "did not answer in time" in said -> getString(R.string.error_network)
        said.isEmpty() -> getString(R.string.error_internal)
        else -> said.replaceFirstChar { it.uppercase() }
    }
}

/** What the server said of the address, under it: a tick, the size, and whether a pause can go on (r21-06). */
@Composable
private fun Answer(probe: Probe?, asking: Boolean, problem: String?, warnings: List<String>, modifier: Modifier = Modifier) {
    val context = LocalContext.current
    val style = r21(12.5, 17.0)
    Column(modifier.semantics { liveRegion = LiveRegionMode.Polite }, verticalArrangement = Arrangement.spacedBy(4.dp)) {
        when {
            problem != null -> Text(problem, Modifier.testTag("add-problem"), style = style, color = volt.error)
            asking -> Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                CircularProgressIndicator(Modifier.size(12.dp), color = volt.accentText, strokeWidth = 1.5.dp)
                Text(stringResource(R.string.add_checking), style = style, color = colors.onSurfaceVariant)
            }
            probe != null -> Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                Icon(if (probe.resumable) Icons.Check else Icons.Alert, null, Modifier.padding(top = 1.5.dp).size(14.dp), tint = if (probe.resumable) volt.ok else volt.warn)
                val resumes = stringResource(if (probe.resumable) R.string.add_resumable else R.string.add_not_resumable)
                Text(
                    (probe.size?.let { Format.size(context, it) } ?: stringResource(R.string.size_unknown)) + " · " + resumes.replaceFirstChar { it.lowercase(LocalConfiguration.current.locales[0]) },
                    Modifier.testTag("add-size"), style = style, color = if (probe.resumable) colors.onSurfaceVariant else volt.warn,
                )
            }
        }
        for (w in warnings) Text(w, style = style, color = volt.warn)
    }
}

/**
 * Over the app: a sheet at the foot of a phone, a dialog of 560 dp in the middle of a tablet (r21-share-04 to 07, 12).
 * [content] is told which.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun ShareSheet(onDismiss: () -> Unit, modifier: Modifier = Modifier, content: @Composable ColumnScope.(wide: Boolean) -> Unit) {
    val window = LocalConfiguration.current
    if (window.screenWidthDp >= 600 && window.screenHeightDp >= 480) Dialog(onDismiss, DialogProperties(usePlatformDefaultWidth = false)) {
        // The window a share arrives in dims nothing by its theme; the drawing (share-12) dims what is behind.
        val view = LocalView.current
        val dim = colors.scrim.alpha
        SideEffect { (view.parent as? DialogWindowProvider)?.window?.run { addFlags(android.view.WindowManager.LayoutParams.FLAG_DIM_BEHIND); setDimAmount(dim) } }
        Surface(modifier.ids().padding(24.dp).widthIn(max = 560.dp).fillMaxWidth(), RoundedCornerShape(12.dp), volt.raised, colors.onSurface, border = BorderStroke(1.dp, volt.strong)) {
            Column(Modifier.padding(top = 8.dp, bottom = 10.dp)) { content(true) }
        }
    } else BottomSheet(onDismiss, modifier) { Column(Modifier.navigationBarsPadding().padding(bottom = 6.dp)) { content(false) } }
}

/** A row of that sheet (`.R-lk`): an icon, a name and a line under it; with [go] an arrow, and it can be pressed. */
@Composable
internal fun LinkRow(icon: ImageVector, size: Dp, title: String?, text: String?, ends: Dp, go: (() -> Unit)? = null, light: Boolean = false, tag: String = "", below: (@Composable () -> Unit)? = null) = Row(
    Modifier.fillMaxWidth().let { if (go != null) it.clickable(role = Role.Button, onClick = go) else it }.testTag(tag).heightIn(min = 52.dp).padding(horizontal = ends, vertical = 4.dp),
    horizontalArrangement = Arrangement.spacedBy(12.dp), verticalAlignment = Alignment.CenterVertically,
) {
    Icon(icon, null, Modifier.size(size))
    Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(1.dp)) {
        if (title != null) Text(title, style = r21(14.5, 19.0, if (light) 500 else 600).copy(textDirection = TextDirection.Content, textAlign = startOfScreen()), maxLines = 1, overflow = TextOverflow.MiddleEllipsis)
        if (text != null) Text(text, style = r21(12.5, 17.0).copy(textDirection = TextDirection.Content, textAlign = startOfScreen()), color = colors.onSurfaceVariant, maxLines = if (title == null || light) 2 else 1, overflow = TextOverflow.Ellipsis)
        below?.invoke()
    }
    if (go != null) Icon(Icons.Chevron, null, Modifier.size(18.dp))
}

/** One of several links, with its tick; one that is in the list already is dimmed and cannot be ticked (r21-share-05). */
@Composable
private fun CheckRow(on: Boolean, can: Boolean, icon: ImageVector, title: String, text: String, ends: Dp, onChange: (Boolean) -> Unit) = Row(
    Modifier.fillMaxWidth().toggleable(on, can, Role.Checkbox, onValueChange = onChange).heightIn(min = 52.dp).graphicsLayer { alpha = if (can || on) 1f else .62f }.padding(horizontal = ends, vertical = 4.dp),
    horizontalArrangement = Arrangement.spacedBy(12.dp), verticalAlignment = Alignment.CenterVertically,
) {
    Tick(on)
    Icon(icon, null, Modifier.size(20.dp))
    Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(1.dp)) {
        Text(title, style = r21(14.5, 19.0, 600).copy(textDirection = TextDirection.Content, textAlign = startOfScreen()), maxLines = 1, overflow = TextOverflow.MiddleEllipsis)
        Text(text, style = r21(12.5, 17.0), color = colors.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis)
    }
}

@Composable
private fun TorrentFiles(t: TorrentPick, chosen: Set<Int>, onChoose: (Set<Int>) -> Unit) {
    val context = LocalContext.current
    val resources = LocalResources.current
    Text(t.name, style = type.titleMedium)
    if (t.files.size > 1) {
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
            Text(Format.size(context, t.files.filter { it.index in chosen }.sumOf { it.length }), Modifier.weight(1f), style = type.bodyMedium.tabular, color = colors.onSurfaceVariant)
            Plain(stringResource(R.string.add_select_all), enabled = chosen.size < t.files.size) { onChoose(t.files.map { it.index }.toSet()) }
        }
        LazyColumn(Modifier.heightIn(max = 420.dp)) {
            items(t.files, key = { it.index }) { f ->
                FileRow(f.path, f.length, f.index in chosen) { onChoose(if (it) chosen + f.index else chosen - f.index) }
            }
        }
    }
}

@Composable
fun FileRow(path: String, length: Long, on: Boolean, ends: Dp = 0.dp, onChange: (Boolean) -> Unit) {
    val context = LocalContext.current
    Row(Modifier.fillMaxWidth().toggleable(on, role = Role.Checkbox, onValueChange = onChange).heightIn(min = 48.dp).padding(horizontal = ends), horizontalArrangement = Arrangement.spacedBy(12.dp), verticalAlignment = Alignment.CenterVertically) {
        Tick(on)
        Text(path, Modifier.weight(1f), style = r21(14.5, 19.0, 500), maxLines = 2, overflow = TextOverflow.Ellipsis)
        Text(Format.size(context, length), style = r21(13.0, 18.0, 500), color = colors.onSurfaceVariant)
    }
}

private val Box6 = RoundedCornerShape(6.dp)

/** The frame of everything filled in (`.R-field`): a name over it, 48 dp, and what there is to say under it. */
@Composable
private fun Framed(label: String, modifier: Modifier, below: (@Composable () -> Unit)?, content: @Composable () -> Unit) = Column(modifier, verticalArrangement = Arrangement.spacedBy(6.dp)) {
    Text(label, Modifier.clearAndSetSemantics {}, style = r21(12.5, 16.0, 600), color = colors.onSurfaceVariant)
    content()
    below?.invoke()
}

/** A field with its name over it, which large letters and long languages never push out of its frame. */
@Composable
fun Field(
    value: String,
    onChange: (String) -> Unit,
    label: String,
    tag: String,
    hint: String? = null,
    error: String? = null,
    lines: Int = 1,
    secret: Boolean = false,
    keyboard: KeyboardOptions = KeyboardOptions(KeyboardCapitalization.None, autoCorrectEnabled = false, imeAction = ImeAction.Next),
    onAction: KeyboardActions = KeyboardActions.Default,
    icon: ImageVector? = null,
    mono: Boolean = false,
    focus: FocusRequester? = null,
    below: (@Composable () -> Unit)? = null,
    trailing: (@Composable () -> Unit)? = null,
) = Framed(label, Modifier, if (error != null) { { Text(error, style = r21(12.5, 17.0), color = volt.error) } } else below) {
    var focused by remember { mutableStateOf(false) }
    val text = r21(15.0, 20.0)
    BasicTextField(
        value, onChange,
        Modifier.fillMaxWidth().then(if (focus != null) Modifier.focusRequester(focus) else Modifier).onFocusChanged { focused = it.isFocused }.testTag(tag).semantics { contentDescription = label; if (error != null) this.error(error) },
        // An address, a name and a password read left to right in every language, unless they are Arabic themselves.
        textStyle = (if (mono) text.copy(fontFamily = FontFamily.Monospace, fontSize = 13.sp) else text).copy(color = colors.onSurface, textDirection = TextDirection.ContentOrLtr),
        singleLine = lines == 1, maxLines = lines, cursorBrush = SolidColor(colors.onSurface),
        visualTransformation = if (secret) PasswordVisualTransformation() else VisualTransformation.None,
        keyboardOptions = if (secret) keyboard.copy(keyboardType = KeyboardType.Password) else keyboard, keyboardActions = onAction,
        decorationBox = { inner ->
            Row(
                Modifier.fillMaxWidth().background(volt.input, Box6).border(if (focused || error != null) 2.dp else 1.dp, if (error != null) volt.error else if (focused) colors.onSurface else colors.outline, Box6)
                    .heightIn(min = 48.dp).padding(start = 12.dp, end = if (trailing == null) 12.dp else 0.dp),
                horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically,
            ) {
                if (icon != null) Icon(icon, null, Modifier.size(18.dp))
                Box(Modifier.weight(1f).padding(vertical = 6.dp), contentAlignment = Alignment.CenterStart) {
                    if (value.isEmpty() && hint != null) Text(hint, style = text, color = volt.textTertiary, maxLines = 1, overflow = TextOverflow.Ellipsis)
                    inner()
                }
                trailing?.invoke()
            }
        },
    )
}

/** The same frame for what is chosen from a list. [whole]: a value that must not lose its end (a time's AM or PM) is written smaller where it does not fit. */
@Composable
fun Pick(label: String, value: String, tag: String, modifier: Modifier = Modifier, icon: ImageVector? = null, whole: Boolean = false, onClick: () -> Unit) = Framed(label, modifier, null) {
    Row(
        Modifier.fillMaxWidth().clip(Box6).background(volt.input).border(1.dp, colors.outline, Box6).clickable(role = Role.DropdownList, onClick = onClick).testTag(tag).semantics { contentDescription = label }
            .heightIn(min = 48.dp).padding(horizontal = 12.dp),
        horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically,
    ) {
        if (icon != null) Icon(icon, null, Modifier.size(18.dp))
        Text(value, Modifier.weight(1f), style = r21(15.0, 20.0), maxLines = 1, overflow = TextOverflow.Ellipsis, autoSize = if (whole) TextAutoSize.StepBased(9.sp, 15.sp, 0.25.sp) else null)
        Icon(Icons.Expand, null, Modifier.size(18.dp))
    }
}

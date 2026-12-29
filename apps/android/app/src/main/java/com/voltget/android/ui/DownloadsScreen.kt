// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.wrapContentWidth
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MenuDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.draw.drawBehind
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextDirection
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.IntRect
import androidx.compose.ui.unit.IntSize
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Popup
import androidx.compose.ui.window.PopupPositionProvider
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.voltget.android.R
import com.voltget.android.core.Download
import com.voltget.android.core.Engine
import com.voltget.android.core.Prefs
import com.voltget.android.core.Rule
import com.voltget.android.core.State
import com.voltget.android.core.Storage
import com.voltget.android.work.Power
import kotlinx.coroutines.launch

/** The lists of the rail (round 2.1): every state the person can ask about, each with its count. */
enum class Filter(val label: Int, val icon: ImageVector, val keep: (Download) -> Boolean) {
    All(R.string.filter_all, Icons.Downloads, { true }),
    Active(R.string.filter_active, Icons.Running, { it.state.active }),
    Waiting(R.string.filter_waiting, Icons.Clock, { it.state == State.Queued }),
    Paused(R.string.state_paused, Icons.Paused, { it.state == State.Paused }),
    Completed(R.string.state_completed, Icons.Done, { it.state == State.Completed }),
    Failed(R.string.state_failed, Icons.Failed, { it.state == State.Failed || it.state == State.Cancelled }),
}

/** What a file is, by its name: for its picture in the list and for looking for one kind. */
enum class Kind(val label: Int, val icon: ImageVector, private val endings: String) {
    Video(R.string.kind_video, Icons.Film, "mp4 mkv webm avi mov m4v mpg mpeg ts m2ts wmv flv 3gp ogv vob"),
    Music(R.string.kind_music, Icons.Music, "mp3 m4a aac flac ogg oga opus wav wma aiff mka mid amr"),
    Picture(R.string.kind_picture, Icons.Picture, "jpg jpeg png gif webp bmp svg tif tiff heic heif avif psd raw"),
    Document(R.string.kind_document, Icons.Doc, "pdf doc docx xls xlsx ppt pptx odt ods odp txt rtf epub mobi azw3 csv md html htm xml json"),
    Archive(R.string.kind_archive, Icons.Archive, "zip rar 7z tar gz tgz bz2 xz zst iso img jar cab"),
    App(R.string.kind_app, Icons.App, "apk apks xapk aab exe msi deb rpm dmg pkg appimage"),
    Torrent(R.string.kind_torrent, Icons.Magnet, "torrent"),
    Other(R.string.kind_other, Icons.File, "");

    private val set = endings.split(' ').toSet()

    companion object {
        fun of(d: Download): Kind = if (d.torrent != null) Torrent else of(d.name)

        /** A disc image is an archive to look for, with a picture of its own. */
        fun icon(d: Download): ImageVector = of(d).let { k -> if (k == Archive && d.name.substringAfterLast('.').lowercase() in setOf("iso", "img")) Icons.Disc else k.icon }
        fun ofName(name: String): ImageVector = of(name).let { k -> if (k == Archive && name.substringAfterLast('.').lowercase() in setOf("iso", "img")) Icons.Disc else k.icon }
        fun of(name: String): Kind = name.substringAfterLast('.', "").lowercase().let { e -> if (e.isEmpty()) Other else entries.firstOrNull { e in it.set } ?: Other }
    }
}

enum class Sort(val label: Int, val by: Comparator<Download>) {
    /** What runs is on top; below it the newest first. */
    Newest(R.string.sort_newest, compareByDescending<Download> { it.state.active }.thenByDescending { it.createdAt }.thenByDescending { it.id }),
    Oldest(R.string.sort_oldest, compareBy<Download> { it.createdAt }.thenBy { it.id }),
    Name(R.string.sort_name, compareBy(String.CASE_INSENSITIVE_ORDER, Download::name)),
    Largest(R.string.sort_largest, compareByDescending<Download> { it.total ?: it.done }.thenByDescending { it.id });

    companion object {
        fun of(name: String) = entries.firstOrNull { it.name == name } ?: Newest
    }
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
fun DownloadsScreen(go: Go, bottom: Dp, low: Boolean = false, lifted: Boolean = false, table: Boolean = false, half: Boolean = false, tablet: Boolean = false) {
    val context = LocalContext.current
    val prefs = remember { Prefs.of(context) }
    val changed by prefs.changes.collectAsStateWithLifecycle()
    val sort = remember(changed) { Sort.of(prefs.sort) }
    val wanted = remember(changed) { prefs.compactList }
    val all by Engine.downloads.collectAsStateWithLifecycle()
    val status by Engine.status.collectAsStateWithLifecycle()
    val filter = go.filter
    val kind = go.kind
    val queue = go.queue
    val search = go.search
    var arranging by remember { mutableStateOf(false) }
    val place = rememberLazyListState()
    val scope = rememberCoroutineScope()
    // What has gone from the list is not chosen any more.
    val chosen = go.chosen.filter { it in all }.toSet()
    val shown by remember(sort, kind, queue, filter) {
        derivedStateOf {
            all.values.filter { d -> filter.keep(d) && (kind == null || Kind.of(d) == kind) && (queue == null || d.queue == queue) && found(d, go.search) }.sortedWith(sort.by)
        }
    }
    val inspected = go.selected?.takeIf { it in all }
    BackHandler(search != null) { go.search = null }
    BackHandler(chosen.isNotEmpty()) { go.chosen = emptySet() }

    BoxWithConstraints {
        // Columns beside the labelled panel (r21-10); one line for each where there is little room (r21-15, r21-16). The
        // list drawn small above the open inspector has one line for each too (r21-04).
        val columns = table && !largeLetters() && !wanted
        val tight = maxWidth < 270.dp
        val wide = maxWidth >= 600.dp
        val narrow = maxWidth < 330.dp
        val compact = !columns && (wanted || low || tight || lifted)
        val fit = Fit(
            bar = if (compact) (if (low) 64.dp else if (tight) 44.dp else if (narrow) 48.dp else 60.dp) else if (wide) 120.dp else if (half) 60.dp else if (narrow) 64.dp else 78.dp,
            flow = if (wide) (if (table) 230.dp else 300.dp) else if (tight) 64.dp else if (half) 110.dp else if (narrow) 96.dp else 172.dp,
            flowHeight = if (wide) 68.dp else if (half) 50.dp else if (narrow) 46.dp else 58.dp,
        )
        Column(Modifier.fillMaxSize()) {
            when {
                chosen.isNotEmpty() -> Chosen(chosen.mapNotNull(all::get), shown, go)
                search != null -> Searching(go, shown.size, sort, low, { prefs.sort = it.name }) { scope.launch { place.animateScrollToItem(maxOf(shown.size, 1) + it) } }
                else -> {
                    // The failed ones are a page of things to settle: no overview, no search (r21-07).
                    val alone = filter == Filter.Failed
                    val folded = remember(changed) { prefs.overviewFolded }
                    val over = !low && !lifted && !alone
                    if (over) Overview(all.values, prefs, folded, tight, wide, fit) { go.open("network") }
                    ListHead(
                        stringResource(if (filter == Filter.All) R.string.all_downloads else filter.label), shown.size.takeIf { status == Engine.Status.Ready }, compact, sort, kind != null || queue != null, go,
                        listOfNotNull(inspected?.let(all::get)), tools = !low && !lifted, sizes = !tight, tight = tight,
                        fold = if (over) folded else null, onFold = { prefs.overviewFolded = !folded }, onSearch = if (alone || tablet) null else { { go.search = "" } }, onSort = { prefs.sort = it.name }, onFilter = { arranging = true }, onCompact = { prefs.compactList = !wanted },
                    )
                }
            }
            Unsaved()
            Resting(all.values)
            if (columns && shown.isNotEmpty()) ColumnHeads()

            Box(Modifier.weight(1f)) {
                when (val s = status) {
                    is Engine.Status.Broken -> Message(Icons.Alert, stringResource(R.string.broken_title), s.message)
                    Engine.Status.Starting -> Opening()
                    Engine.Status.Ready ->
                        if (search != null) {
                            // The library's filter leads straight to the kinds.
                            LaunchedEffect(go.atKinds) { if (go.atKinds) { go.atKinds = false; place.scrollToItem(maxOf(shown.size, 1)) } }
                            LazyColumn(Modifier.fillMaxSize().testTag("list"), place, contentPadding = PaddingValues(bottom = bottom + 16.dp)) {
                                if (shown.isEmpty()) item(key = "none") { Text(stringResource(R.string.empty_search), Modifier.padding(16.dp), style = r21(15.0, 20.0)) }
                                items(shown, key = { it.id }, contentType = { if (columns) 2 else if (compact) 1 else 0 }) { d ->
                                    DownloadRow(d, go, chosen, d.id == inspected, compact, columns, fit, Modifier.animateItem())
                                }
                                // The rail's counts and these are the same numbers.
                                item(key = "states") {
                                    Facets(stringResource(R.string.filter_status)) {
                                        for (f in Filter.entries) Chip(stringResource(f.label), f == filter, count = Format.count(context, all.values.count(f.keep)), bad = f == Filter.Failed) { go.filter = f }
                                    }
                                }
                                item(key = "kinds") {
                                    Facets(stringResource(R.string.kind)) {
                                        for (k in Kind.entries) {
                                            val n = all.values.count { Kind.of(it) == k }
                                            if (n > 0 || k == kind) Chip(stringResource(k.label), k == kind, count = Format.count(context, n)) { go.kind = if (k == kind) null else k }
                                        }
                                    }
                                }
                            }
                        } else if (shown.isEmpty()) {
                            if (all.isEmpty() || (kind == null && queue == null)) Empty(filter, go)
                            else Message(null, stringResource(R.string.empty_search), stringResource(R.string.empty_search_explained))
                        } else {
                            val order = shown.map { it.id }
                            var newest by rememberSaveable { mutableLongStateOf(all.keys.max()) }
                            // Runs before the list is measured again, so there is no frame with the wrong rows.
                            DisposableEffect(order) {
                                val added = order.max() > newest
                                newest = maxOf(newest, order.max())
                                if ((added && sort == Sort.Newest) || place.firstVisibleItemIndex == 0) place.requestScrollToItem(0)
                                onDispose {}
                            }
                            LazyColumn(Modifier.fillMaxSize().testTag("list"), place, contentPadding = PaddingValues(bottom = bottom + 16.dp)) {
                                items(shown, key = { it.id }, contentType = { if (columns) 2 else if (compact) 1 else 0 }) { d ->
                                    DownloadRow(d, go, chosen, d.id == inspected, compact, columns, fit, Modifier.animateItem())
                                }
                                if (filter == Filter.Failed) item(key = "note") {
                                    Text(stringResource(R.string.failed_note), Modifier.padding(horizontal = 16.dp, vertical = 14.dp), style = r21(13.0, 19.0), color = volt.textTertiary)
                                }
                            }
                        }
                }
            }
        }
    }

    if (arranging) FilterSheet(all.values, kind, { go.kind = it }, queue, { go.queue = it }) { arranging = false }
}

/** How wide the bar and Volt Flow are drawn at this width of the list (r21-01, r21-10 to r21-12, r21-15, r21-16). */
private class Fit(val bar: Dp, val flow: Dp, val flowHeight: Dp)

/** By name or address. */
private fun found(d: Download, search: String?): Boolean {
    val words = search.orEmpty().trim()
    return words.isEmpty() || d.name.contains(words, true) || d.url.contains(words, true)
}

/** The list's shapes while the engine opens it: no count and no row that is not known yet. */
@Composable
private fun Opening() {
    val said = stringResource(R.string.starting)
    Column(Modifier.fillMaxSize().semantics { contentDescription = said }) {
        for (w in listOf(0.62f, 0.5f, 0.7f, 0.44f)) Row(Modifier.fillMaxWidth().height(76.dp).padding(horizontal = 16.dp), verticalAlignment = Alignment.CenterVertically) {
            Box(Modifier.size(24.dp).background(volt.track, RoundedCornerShape(4.dp)))
            Column(Modifier.weight(1f).padding(start = 14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Box(Modifier.fillMaxWidth(w).height(12.dp).background(volt.track, RoundedCornerShape(3.dp)))
                Box(Modifier.fillMaxWidth(w * 0.6f).height(9.dp).background(volt.track, RoundedCornerShape(3.dp)))
            }
        }
    }
}

/** Why nothing moves, where the person asked for that, and the way around it. */
@Composable
private fun Resting(all: Collection<Download>) {
    val context = LocalContext.current
    val rest by Power.rest.collectAsStateWithLifecycle()
    if (rest == Power.Rest.None || all.none { it.underWay }) return
    Row(Modifier.fillMaxWidth().background(colors.primaryContainer).testTag("resting").padding(start = 20.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        Text(context.restText(rest), Modifier.weight(1f).padding(vertical = 10.dp), style = type.bodyMedium, color = colors.onPrimaryContainer)
        Plain(stringResource(R.string.rest_anyway), color = colors.onPrimaryContainer) { Power.allow(context) }
    }
}

/** The list, or where the torrents got to, cannot be written to the storage: said for as long as it is so, for what is added or changed meanwhile would be lost with VoltGet. */
@Composable
private fun Unsaved() {
    val why by Engine.storeFailing.collectAsStateWithLifecycle()
    why?.let { Unsaved(R.string.store_failing, it, "store-failing") }
    val torrents by Engine.torrentsFailing.collectAsStateWithLifecycle()
    torrents?.let { Unsaved(R.string.torrent_resume_failing, it, "torrents-failing") }
}

@Composable
private fun Unsaved(said: Int, why: String, tag: String) = Text(
    stringResource(said, why.trim().trimEnd('.')), Modifier.fillMaxWidth().background(colors.primaryContainer).testTag(tag).semantics { liveRegion = LiveRegionMode.Polite }.padding(horizontal = 20.dp, vertical = 10.dp),
    style = type.bodyMedium, color = colors.onPrimaryContainer,
)

/** The list's menu in the app bar: everything at once, queues, links in and out. */
@Composable
fun ListMenu(go: Go) {
    val all by Engine.downloads.collectAsStateWithLifecycle()
    var menu by remember { mutableStateOf(false) }
    Box {
        Act(Icons.More, stringResource(R.string.more), Modifier.testTag("list-more"), size = 20.dp) { menu = true }
        Menu(menu, { menu = false }) {
            val item: @Composable (Int, Boolean, () -> Unit) -> Unit = { label, on, act -> DropdownMenuItem({ Text(stringResource(label), Modifier.padding(vertical = 8.dp), style = type.bodyLarge) }, { menu = false; act() }, enabled = on) }
            item(R.string.pause_all, all.values.any { it.underWay }) { go.act("pause_all") }
            item(R.string.resume_all, all.values.any { it.state == State.Paused || it.state == State.Failed }) { go.withStorage { go.act("resume_all") } }
            item(R.string.clear_finished, all.values.any { it.state == State.Completed }) { go.act("remove_completed") }
            HorizontalDivider(color = volt.subtle)
            item(R.string.network_insights, true) { go.open("network") }
            item(R.string.statistics, true) { go.open("stats") }
            item(R.string.queues, true) { go.open("queues") }
            item(R.string.import_links, true) { go.importLinks() }
            item(R.string.export_links, all.isNotEmpty()) { go.exportLinks(all.values) }
        }
    }
}

/**
 * The live overview (round 2.1): the total now in large figures, how many run over how many connections, Volt Flow of
 * the last minute, and with both networks on, the Volt Boost line: each network's speed. All of it the engine's numbers.
 * A tap opens Network insights. Folded it is one line; that choice is kept (the mark for it is in the list's head).
 */
@Composable
private fun Overview(all: Collection<Download>, prefs: Prefs, folded: Boolean, tight: Boolean, wide: Boolean, fit: Fit, onInsights: () -> Unit) {
    val context = LocalContext.current
    val changed by prefs.changes.collectAsStateWithLifecycle()
    val running = all.filter { it.state.active }
    val flow = flowOfAll()
    val now = flow.lastOrNull()
    val total = Format.rate(context, running.sumOf { it.bps })
    val connections = running.sumOf { it.connections ?: 0 }
    val both = remember(changed) { prefs.bothNetworks }
    val counts = pluralStringResource(R.plurals.overview_running, running.size, running.size) +
        if (connections > 0) " · " + pluralStringResource(R.plurals.overview_connections, connections, connections) else ""
    val large = largeLetters()
    Column(
        Modifier.fillMaxWidth().clickable(onClickLabel = stringResource(R.string.network_insights), onClick = onInsights).testTag("overview").semantics(mergeDescendants = true) {},
    ) {
        when {
            folded -> Row(Modifier.heightIn(min = 40.dp).padding(start = if (wide) 20.dp else 16.dp, end = 12.dp, top = 6.dp), horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically) {
                Num(total, 24.0, 28.0, Modifier.testTag("total-speed"))
                Text(counts, Modifier.weight(1f), style = Type21.tiny, color = colors.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis)
            }
            wide -> Row(Modifier.padding(start = 20.dp, end = 20.dp, top = 14.dp, bottom = 6.dp), horizontalArrangement = Arrangement.spacedBy(24.dp), verticalAlignment = Alignment.CenterVertically) {
                Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Num(total, 44.0, 48.0, Modifier.testTag("total-speed"))
                    Text(counts, style = Type21.small, color = colors.onSurfaceVariant, maxLines = 1)
                }
                Box(Modifier.weight(1f), contentAlignment = Alignment.Center) { VoltFlow(flow, Modifier.widthIn(max = fit.flow).fillMaxWidth(), fit.flowHeight) }
                if (now != null) Shares(now, both)
            }
            else -> {
                Row(Modifier.padding(start = 16.dp, end = 12.dp, top = 6.dp), horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically) {
                    Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Num(total, 34.0, 38.0, Modifier.testTag("total-speed"))
                        // May reach under the drawing's edge, as drawn at 360 dp: one line, never cut short by it.
                        Text(counts, if (large) Modifier else Modifier.wrapContentWidth(Alignment.Start, unbounded = true), style = Type21.tiny, color = colors.onSurfaceVariant, maxLines = if (large) 2 else 1, softWrap = large)
                    }
                    if (!large) VoltFlow(flow, Modifier.width(fit.flow), fit.flowHeight)
                }
                if (large) VoltFlow(flow, Modifier.fillMaxWidth().padding(horizontal = 16.dp), fit.flowHeight)
                if (both) Row(Modifier.heightIn(min = 36.dp).padding(start = 16.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                    Row(Modifier.weight(1f).clipToBounds(), horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically) {
                        Row(horizontalArrangement = Arrangement.spacedBy(5.dp), verticalAlignment = Alignment.CenterVertically) {
                            Icon(Icons.Bolt, if (tight) stringResource(R.string.volt_boost) else null, Modifier.size(14.dp), tint = volt.accentEdge)
                            if (!tight) Text(stringResource(R.string.volt_boost), style = Type21.tiny.copy(fontWeight = FontWeight.SemiBold), maxLines = 1, softWrap = false)
                        }
                        if (now != null && now.total > 0) {
                            Band(volt.flowPrimary, kindName(now.first), now.wifi + now.other, total)
                            Band(volt.flowSecondary, stringResource(R.string.net_mobile_short), now.mobile, total)
                        }
                    }
                    Icon(Icons.Chevron, null, Modifier.size(18.dp), tint = volt.textTertiary)
                }
            }
        }
    }
}

/** One network in the Volt Boost line: its colour, its name, its figure; the unit only where it is not the total's. */
@Composable
private fun Band(color: Color, name: String, bps: Long, total: String) = Row(horizontalArrangement = Arrangement.spacedBy(5.dp), verticalAlignment = Alignment.CenterVertically) {
    Box(Modifier.width(10.dp).height(2.dp).background(color))
    Text(name, style = Type21.tiny, color = colors.onSurfaceVariant, maxLines = 1, softWrap = false)
    Text(shortRate(LocalContext.current, bps, total), style = Type21.tiny.copy(fontWeight = FontWeight.SemiBold), maxLines = 1, softWrap = false)
}

/** "9.50" beside a total in MB/s; "640 kB/s" there. */
internal fun shortRate(context: android.content.Context, bps: Long, total: String): String =
    Format.rate(context, bps).let { r -> splitFigure(r).let { (figure, unit) -> if (bps == 0L || unit == splitFigure(total).second) figure else r } }

/** On a tablet: each network with its speed and its part of the whole, beside the flow. */
@Composable
private fun Shares(now: FlowSample, both: Boolean) = Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
    val context = LocalContext.current
    for ((color, name, bps) in listOf(Triple(volt.flowPrimary, kindName(now.first), now.wifi + now.other), Triple(volt.flowSecondary, stringResource(R.string.net_mobile_short), now.mobile))) {
        if (bps == 0L && !both) continue
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
            Box(Modifier.width(12.dp).height(2.dp).background(color))
            Text(name, style = Type21.small)
            Text(Format.rate(context, bps), style = Type21.small.copy(fontWeight = FontWeight.SemiBold))
            if (now.total > 0) Text(Format.percent(context, bps.toFloat() / now.total), style = Type21.small, color = colors.onSurfaceVariant)
        }
    }
    if (both) Row(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically) {
        Icon(Icons.Bolt, null, Modifier.size(13.dp), tint = colors.onSurfaceVariant)
        Text(stringResource(R.string.volt_boost), style = Type21.small, color = colors.onSurfaceVariant)
    }
}

/** A phone on its side: the overview is one line in the brand bar (r21-16). */
@Composable
fun BarSpeed(all: Collection<Download>, onInsights: () -> Unit) {
    val context = LocalContext.current
    val now = flowOfAll().lastOrNull()
    val total = Format.rate(context, all.filter { it.state.active }.sumOf { it.bps })
    Row(Modifier.heightIn(min = 48.dp).clickable(onClickLabel = stringResource(R.string.network_insights), onClick = onInsights).semantics(mergeDescendants = true) {}, verticalAlignment = Alignment.CenterVertically) {
        Num(total, 14.0, 18.0)
        if (now != null && now.wifi + now.other > 0 && now.mobile > 0) Text(
            " · " + kindName(now.first) + " " + shortRate(context, now.wifi + now.other, total) + " · " + stringResource(R.string.net_mobile_short) + " " + shortRate(context, now.mobile, total),
            style = Type21.small, color = colors.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis,
        )
    }
}

/**
 * The list's name with its count and search, and the toolbar for the selected download: start, pause, remove, sort,
 * filter, row size. [fold]: whether the overview above is folded, `null` where there is none.
 */
@Composable
private fun ListHead(
    title: String, count: Int?, compact: Boolean, sort: Sort, filtered: Boolean, go: Go, target: List<Download>, tools: Boolean, sizes: Boolean, tight: Boolean,
    fold: Boolean?, onFold: () -> Unit, onSearch: (() -> Unit)?, onSort: (Sort) -> Unit, onFilter: () -> Unit, onCompact: () -> Unit,
) {
    var sorting by remember { mutableStateOf(false) }
    Column(Modifier.fillMaxWidth()) {
        Row(Modifier.fillMaxWidth().padding(start = 16.dp, top = 4.dp).heightIn(min = 48.dp), verticalAlignment = Alignment.CenterVertically) {
            Row(Modifier.weight(1f), horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically) {
                Text(
                    title, Modifier.weight(1f, fill = false).padding(top = 18.dp).semantics { heading() }, style = if (tight) Type21.page.copy(fontSize = 18.sp) else Type21.page, maxLines = 1, overflow = TextOverflow.Ellipsis,
                )
                // Not known while the engine still opens the list.
                Text(count?.let { Format.count(LocalContext.current, it) } ?: "–", style = r21(14.0, 18.0, 500), color = volt.textTertiary)
            }
            if (fold != null) Box(
                Modifier.size(if (tight) 40.dp else 48.dp, 48.dp).clickable(role = Role.Button, onClick = onFold).testTag("overview-fold"), contentAlignment = Alignment.Center,
            ) { Icon(if (fold) Icons.Expand else Icons.Collapse, stringResource(if (fold) R.string.overview_unfold else R.string.overview_fold), Modifier.size(18.dp), tint = volt.textTertiary) }
            if (onSearch != null) Act(Icons.Search, stringResource(R.string.search), Modifier.testTag("search"), size = 21.dp, onClick = onSearch)
        }
        if (tools) Row(Modifier.padding(start = 4.dp, end = 4.dp, bottom = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            val startable = target.filter { !it.underWay && it.state != State.Completed && it.hold == null }
            val pausable = target.filter { it.underWay }
            Tool(Icons.Running, stringResource(R.string.resume), "tool-resume", enabled = startable.isNotEmpty()) { go.start(startable) }
            Tool(Icons.Pause, stringResource(R.string.pause), "tool-pause", enabled = pausable.isNotEmpty()) { go.each(pausable, "pause") }
            Tool(Icons.Delete, stringResource(R.string.remove_from_list), "tool-remove", enabled = target.size == 1) { target.singleOrNull()?.let(go::remove) }
            Spacer(Modifier.weight(1f))
            Box {
                Tool(Icons.Sort, stringResource(R.string.sort_by), "sort", tint = if (sort != Sort.Newest) volt.accentText else colors.onSurface) { sorting = true }
                SortMenu(sorting, sort, onSort) { sorting = false }
            }
            Tool(Icons.Funnel, stringResource(R.string.filter), "arrange", tint = if (filtered) volt.accentText else colors.onSurface, onClick = onFilter)
            if (sizes) Tool(if (compact) Icons.Rows else Icons.Cards, stringResource(if (compact) R.string.list_detailed else R.string.list_compact), "list-size", tint = colors.onSurfaceVariant, onClick = onCompact)
        }
    }
}

/** One place of the toolbar: 48 x 44 dp, its icon 21 dp. */
@Composable
private fun Tool(icon: ImageVector, label: String, tag: String, enabled: Boolean = true, tint: Color = colors.onSurface, onClick: () -> Unit) = Box(
    Modifier.size(48.dp, 44.dp).clickable(enabled, role = Role.Button, onClick = onClick).testTag(tag), contentAlignment = Alignment.Center,
) { Icon(icon, label, Modifier.size(21.dp), tint = if (enabled) tint else volt.disabled) }

/**
 * Searching (v14): the words, what the list is narrowed by and its order, and how many were found. The states and kinds
 * to choose among stand under what was found; [to] goes there (0: states, 1: kinds).
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun Searching(go: Go, results: Int, sort: Sort, low: Boolean, onSort: (Sort) -> Unit, to: (Int) -> Unit) {
    var sorting by remember { mutableStateOf(false) }
    if (!low) PageHead(stringResource(R.string.search), { go.search = null })
    Row(Modifier.fillMaxWidth().padding(start = if (low) 0.dp else 13.dp, end = 9.dp), verticalAlignment = Alignment.CenterVertically) {
        if (low) Act(Icons.Back, stringResource(R.string.back)) { go.search = null }
        SearchBar(go.search.orEmpty(), Modifier.weight(1f)) { go.search = it }
    }
    if (!low) FlowRow(Modifier.padding(start = 16.dp, end = 12.dp), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        Chip(stringResource(R.string.filter_status) + ": " + stringResource(go.filter.label), null) { to(0) }
        Chip(stringResource(R.string.kind) + ": " + stringResource(go.kind?.label ?: R.string.filter_all), null) { to(1) }
        Box {
            Chip(stringResource(sort.label), null) { sorting = true }
            SortMenu(sorting, sort, onSort) { sorting = false }
        }
    }
    Column(Modifier.fillMaxWidth().background(volt.panel)) {
        Box(Modifier.heightIn(min = 29.dp).padding(horizontal = 16.dp), contentAlignment = Alignment.CenterStart) {
            Text(pluralStringResource(R.plurals.results_count, results, results), Modifier.semantics { liveRegion = LiveRegionMode.Polite }, style = r21(12.0, 16.0, 600), color = colors.onSurfaceVariant)
        }
        HorizontalDivider(color = colors.outlineVariant)
    }
}

/** One group of chips under the results: its name in small capitals, then each with how many it has. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun Facets(title: String, chips: @Composable () -> Unit) = Column(Modifier.padding(start = 16.dp, end = 12.dp, top = 14.dp)) {
    Overline(title)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) { chips() }
}

@Composable
private fun SortMenu(open: Boolean, sort: Sort, onSort: (Sort) -> Unit, onDone: () -> Unit) = Menu(open, onDone) {
    for (s in Sort.entries) DropdownMenuItem(
        { Text(stringResource(s.label), Modifier.padding(vertical = 8.dp), style = type.bodyLarge) }, { onDone(); onSort(s) },
        Modifier.testTag("sort-${s.name}").semantics { selected = s == sort },
        trailingIcon = { if (s == sort) Icon(Icons.Check, null, Modifier.size(20.dp)) },
    )
}

/** The field with its ring (`.input.focus`): 44 dp, the ring 2 dp and 1 dp away. */
@Composable
private fun SearchBar(text: String, modifier: Modifier, onChange: (String) -> Unit) {
    val focus = remember { FocusRequester() }
    val manager = LocalFocusManager.current
    var focused by remember { mutableStateOf(false) }
    LaunchedEffect(Unit) { focus.requestFocus() }
    val label = stringResource(R.string.search_hint)
    Row(
        modifier.border(2.dp, if (focused) volt.accentEdge else Color.Transparent, RoundedCornerShape(8.dp)).padding(3.dp).background(volt.input, RoundedCornerShape(6.dp))
            .border(1.dp, colors.outline, RoundedCornerShape(6.dp)).heightIn(min = 44.dp).padding(start = 12.dp), verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(Icons.Search, null, Modifier.size(17.dp))
        Box(Modifier.weight(1f).padding(horizontal = 8.dp), contentAlignment = Alignment.CenterStart) {
            if (text.isEmpty()) Text(label, style = r21(15.0, 20.0), color = volt.textTertiary, maxLines = 1, overflow = TextOverflow.Ellipsis)
            BasicTextField(
                text, onChange, Modifier.fillMaxWidth().focusRequester(focus).onFocusChanged { focused = it.isFocused }.testTag("search-field").semantics { contentDescription = label }, singleLine = true,
                textStyle = r21(15.0, 20.0).copy(color = colors.onSurface, textDirection = TextDirection.Content), cursorBrush = SolidColor(colors.onSurface),
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search), keyboardActions = KeyboardActions(onSearch = { manager.clearFocus() }),
            )
        }
        if (text.isNotEmpty()) Act(Icons.Close, stringResource(R.string.clear_text), size = 18.dp) { onChange("") } else Spacer(Modifier.size(4.dp, 44.dp))
    }
}

/**
 * What can be done with several at once, or with one held for long (v15): the bar's three, and the rest in the menu that
 * a long press opens over the dimmed screen. The bar's words open it too, for who cannot press long.
 */
@Composable
private fun Chosen(chosen: List<Download>, shown: List<Download>, go: Go) {
    val context = LocalContext.current
    var ask by remember { mutableStateOf<String?>(null) }
    val queues by Engine.queues.collectAsStateWithLifecycle()
    val pausable = chosen.filter { it.underWay }
    val startable = chosen.filter { !it.underWay && it.state != State.Completed && it.hold == null }
    val unfinished = chosen.filter { !it.state.ended }
    val recording = chosen.filter { it.recording }
    val files = chosen.filter { it.state == State.Completed }
    val one = chosen.singleOrNull()
    val done = { go.chosenMenu = false }
    val tools: @Composable () -> Unit = {
        Act(Icons.Running, stringResource(R.string.resume), Modifier.testTag("chosen-resume"), startable.isNotEmpty(), size = 20.dp) { go.start(startable) }
        Act(Icons.Pause, stringResource(R.string.pause), Modifier.testTag("chosen-pause"), pausable.isNotEmpty(), size = 20.dp) { go.each(pausable, "pause") }
        Act(Icons.Delete, stringResource(R.string.delete), Modifier.testTag("chosen-remove"), size = 20.dp) { ask = "remove" }
    }
    val menu: @Composable () -> Unit = {
        if (go.chosenMenu) Dimmed()
        Menu(go.chosenMenu, done, Modifier.widthIn(min = 270.dp)) {
            val item: @Composable (ImageVector, Int, Boolean, () -> Unit) -> Unit = { icon, label, on, act ->
                val bad = label == R.string.delete_files
                DropdownMenuItem(
                    { Text(stringResource(label), Modifier.padding(start = 2.dp), style = r21(15.0, 20.0)) }, { done(); act() }, Modifier.heightIn(min = 48.dp), enabled = on,
                    leadingIcon = { Icon(icon, null, Modifier.size(19.dp)) }, contentPadding = PaddingValues(horizontal = 16.dp),
                    colors = MenuDefaults.itemColors(textColor = if (bad) volt.error else colors.onSurface, leadingIconColor = colors.onSurfaceVariant),
                )
            }
            val line: @Composable () -> Unit = { HorizontalDivider(Modifier.padding(vertical = 5.dp), color = colors.outlineVariant) }
            if (one != null) {
                if (one.state == State.Completed) item(Icons.Open, R.string.open, true) { go.chosen = emptySet(); go.open(one) }
                item(Icons.Doc, R.string.properties, true) { go.chosen = emptySet(); go.details(one.id) }
                item(Icons.Folder, R.string.open_folder, true) { go.openFolder(one) }
            }
            item(Icons.Share, R.string.share, files.isNotEmpty()) { Storage.share(context, *files.map { it.path }.toTypedArray()) }
            item(Icons.Copy, if (one != null) R.string.save_copy else R.string.save_copies, files.isNotEmpty()) { if (one != null) go.saveCopy(one) else go.saveCopies(files) }
            item(Icons.Link, if (one != null) R.string.copy_link else R.string.copy_links, true) { copyText(context, chosen.joinToString("\n") { it.url }); go.copied() }
            if (shown.size > chosen.size) item(Icons.Check, R.string.add_select_all, true) { go.chosen = shown.map { it.id }.toSet() }
            line()
            if (recording.isNotEmpty()) item(Icons.Stop, R.string.stop_keep, true) { go.each(recording, "stop_capture") }
            item(Icons.Layers, R.string.move_to_queue, queues.size > 1) { ask = "queue" }
            item(Icons.Sort, R.string.priority, unfinished.isNotEmpty()) { ask = "priority" }
            item(Icons.Gauge, R.string.limit, unfinished.isNotEmpty()) { ask = "limit" }
            if (one != null && one.state.ended) item(Icons.Retry, R.string.download_again, true) { go.chosen = emptySet(); go.call("download_again", "id" to one.id) }
            line()
            item(Icons.Close, R.string.remove_from_list, true) { if (one != null && files.isNotEmpty()) { go.chosen = emptySet(); go.remove(one) } else ask = "remove" }
            item(Icons.Delete, R.string.delete_files, files.isNotEmpty()) { ask = "files" }
        }
    }
    Column(Modifier.fillMaxWidth().background(volt.selected).testTag("chosen")) {
        Row(Modifier.heightIn(min = 55.dp).padding(start = 4.dp, end = 6.dp), verticalAlignment = Alignment.CenterVertically) {
            Act(Icons.Close, stringResource(R.string.close), size = 20.dp) { go.chosen = emptySet() }
            Box(Modifier.weight(1f)) {
                Box(Modifier.fillMaxWidth().heightIn(min = 48.dp).clickable(onClickLabel = stringResource(R.string.more), role = Role.Button) { go.chosenMenu = true }.testTag("chosen-more"), contentAlignment = Alignment.CenterStart) {
                    Text(pluralStringResource(R.plurals.chosen_count, chosen.size, chosen.size), style = r21(16.0, 20.0, 650), maxLines = 1, overflow = TextOverflow.Ellipsis)
                }
                menu()
            }
            if (!largeLetters()) tools()
        }
        if (largeLetters()) Row(Modifier.padding(horizontal = 4.dp)) { tools() }
        HorizontalDivider(color = volt.strong)
    }
    when (ask) {
        "remove", "files" -> RemoveDialog(chosen, go, ask == "files") { ask = null }
        "queue" -> Choose(stringResource(R.string.move_to_queue), queues.map { it.id to queueName(it) }, chosen.map { it.queue }.distinct().singleOrNull() ?: -1L, { ask = null }) { q ->
            go.each(chosen, "set_download_queue", "queue" to q)
            go.chosen = emptySet()
        }
        "priority" -> Choose(stringResource(R.string.priority), priorities(), unfinished.map { it.priority }.distinct().singleOrNull().orEmpty(), { ask = null }) { go.each(unfinished, "set_priority", "priority" to it) }
        "limit" -> LimitDialog(stringResource(R.string.limit), unfinished.map { it.limitBps }.distinct().singleOrNull(), { ask = null }) { go.each(unfinished, "set_limit", "bps" to it) }
    }
}

/** The screen dimmed behind a menu (`.V-scrim`). The menu takes the touches: one beside it closes it. */
@Composable
private fun Dimmed() = Popup(
    remember {
        object : PopupPositionProvider {
            override fun calculatePosition(anchorBounds: IntRect, windowSize: IntSize, layoutDirection: LayoutDirection, popupContentSize: IntSize) = IntOffset.Zero
        }
    },
) { Box(Modifier.fillMaxSize().background(colors.scrim)) }

@Composable
fun priorities() = listOf("high" to stringResource(R.string.priority_high), "normal" to stringResource(R.string.priority_normal), "low" to stringResource(R.string.priority_low))

/** Off the list is undone by adding again; a deleted file is gone. So the two are asked apart. */
@Composable
private fun RemoveDialog(chosen: List<Download>, go: Go, filesToo: Boolean, onDismiss: () -> Unit) {
    val done = chosen.filter { it.state == State.Completed }
    var files by remember { mutableStateOf(filesToo || done.isEmpty()) }
    androidx.compose.material3.AlertDialog(
        onDismiss, modifier = Modifier.ids(), containerColor = colors.surfaceContainerHigh,
        title = { Text(pluralStringResource(R.plurals.remove_count, chosen.size, chosen.size), style = type.titleLarge) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                if (done.size < chosen.size) Text(stringResource(R.string.remove_unfinished), style = type.bodyMedium)
                if (done.isNotEmpty()) SwitchRow(stringResource(R.string.remove_files_too), stringResource(R.string.remove_files_explained), files, "remove-files", inset = 0.dp) { files = it }
            }
        },
        dismissButton = { Plain(stringResource(R.string.cancel), onClick = onDismiss) },
        confirmButton = {
            Plain(stringResource(R.string.delete), Modifier.testTag("remove-yes"), color = volt.error) {
                onDismiss()
                for (d in chosen) go.call("remove", "id" to d.id, "deleteFile" to (files || d.state != State.Completed))
                go.chosen = emptySet()
            }
        },
    )
}

/** Which kinds and which queue the list shows, with how many of each there are. */
@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
private fun FilterSheet(all: Collection<Download>, kind: Kind?, onKind: (Kind?) -> Unit, queue: Long?, onQueue: (Long?) -> Unit, onDone: () -> Unit) {
    val context = LocalContext.current
    val queues by Engine.queues.collectAsStateWithLifecycle()
    BottomSheet(onDone) {
        Column(Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).navigationBarsPadding().padding(horizontal = 20.dp).padding(bottom = 20.dp).testTag("filters"), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(stringResource(R.string.filter), Modifier.semantics { heading() }, style = r21(18.0, 24.0, 650, -.01))
            Overline(stringResource(R.string.kind), Modifier.padding(top = 8.dp))
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Chip(stringResource(R.string.filter_all), kind == null) { onKind(null) }
                for (k in Kind.entries) Chip(stringResource(k.label), k == kind, k.icon, Format.count(context, all.count { Kind.of(it) == k })) { onKind(k) }
            }
            if (queues.size > 1) {
                Overline(stringResource(R.string.queue), Modifier.padding(top = 8.dp))
                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Chip(stringResource(R.string.filter_all), queue == null) { onQueue(null) }
                    for (q in queues) Chip(queueName(q), q.id == queue, count = Format.count(context, all.count { it.queue == q.id })) { onQueue(q.id) }
                }
            }
        }
    }
}

/**
 * Chosen is said by the surface and a check, not by yellow: that stays for what moves and for the one main action. 32 dp
 * as drawn (`.chip`), with the touches of 48 dp around it. [count]: how many it stands for, in red where [bad]. [on]: `null` for one that opens
 * something instead of being chosen.
 */
@Composable
fun Chip(label: String, on: Boolean?, icon: ImageVector? = null, count: String? = null, bad: Boolean = false, onClick: () -> Unit) {
    val shape = RoundedCornerShape(6.dp)
    val ink = if (on == true) colors.onSurface else colors.onSurfaceVariant
    Box(Modifier.heightIn(min = 48.dp).then(if (on == null) Modifier.clickable(role = Role.Button, onClick = onClick) else Modifier.selectable(on, interactionSource = null, indication = null, role = Role.RadioButton, onClick = onClick)), contentAlignment = Alignment.Center) {
        Row(
            Modifier.heightIn(min = 32.dp).background(if (on == true) volt.selected else Color.Transparent, shape).border(1.dp, if (on == true) volt.strong else colors.outlineVariant, shape).padding(horizontal = 12.dp, vertical = 4.dp),
            horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically,
        ) {
            if (on == true) Icon(Icons.Check, null, Modifier.size(14.dp), tint = ink) else if (icon != null) Icon(icon, null, Modifier.size(16.dp), tint = ink)
            Text(
                buildAnnotatedString {
                    append(label)
                    if (count != null) withStyle(SpanStyle(color = if (bad) volt.error else if (on == true) colors.onSurface else volt.textTertiary)) { append(" $count") }
                },
                style = r21(13.0, 18.0, 600), color = ink, maxLines = 1,
            )
        }
    }
}

@Composable
fun kindName(kind: String) = kindNameOf(LocalContext.current, kind)

fun kindNameOf(context: android.content.Context, kind: String): String = context.getString(
    when (kind) {
        "wifi" -> R.string.net_wifi
        "mobile" -> R.string.net_mobile
        "ethernet" -> R.string.net_ethernet
        "vpn", "tunnel" -> R.string.net_vpn
        else -> R.string.net_other
    },
)

/** How a state looks: its icon, the icon's colour beside words, and its colour alone. The word is always there too, in the row or for TalkBack. */
private class Look(val icon: ImageVector, val mark: Color, val tone: Color)

@Composable
private fun lookOf(d: Download): Look {
    val v = volt
    val quiet = colors.onSurfaceVariant
    val warn = Look(Icons.Alert, v.warnMark, v.warn)
    return when (d.state) {
        State.Failed, State.Cancelled -> Look(Icons.Failed, v.errorMark, v.error)
        State.Completed -> Look(Icons.Done, v.okMark, v.ok)
        State.Paused -> Look(Icons.Paused, quiet, quiet)
        State.Queued -> when {
            d.hold != null -> warn
            d.waiting == "scheduled" || d.waiting == "queue_stopped" -> Look(Icons.Calendar, v.infoMark, v.info)
            d.waiting in setOf("offline", "quota", "credentials", "excluded_route", "user") -> warn
            else -> Look(Icons.Clock, quiet, quiet)
        }
        else -> if (d.retrying) warn else Look(Icons.Arriving, v.accentText, v.accentText)
    }
}

/** The titles of the table (r21-10). */
@Composable
private fun ColumnHeads() = Row(Modifier.fillMaxWidth().heightIn(min = 32.dp).padding(horizontal = 12.dp).clearAndSetSemantics {}, verticalAlignment = Alignment.CenterVertically) {
    val context = LocalContext.current
    val locale = LocalConfiguration.current.locales[0]
    val style = if (locale.language in setOf("ar", "fa", "hi")) overline() else r21(11.0, 14.0, 600, .06)
    @Composable
    fun head(text: String, modifier: Modifier, end: Boolean = false, caps: Boolean = true) = Text(
        if (caps) text.uppercase(locale) else text, modifier.padding(horizontal = 8.dp), style = style, color = volt.textTertiary, maxLines = 1,
        overflow = TextOverflow.Ellipsis, textAlign = if (end) TextAlign.End else TextAlign.Start,
    )
    head(stringResource(R.string.sort_name), Modifier.weight(1f))
    head(stringResource(R.string.detail_size), Modifier.width(76.dp), end = true)
    head(stringResource(R.string.column_progress), Modifier.width(150.dp))
    head(stringResource(R.string.filter_status), Modifier.width(128.dp))
    head(Format.megaUnit(context), Modifier.width(84.dp), end = true)
}

/**
 * A flat row (round 2.1): no card, no divider; the selected one has the selected surface and the yellow edge. Detailed:
 * name and percent (or the check of a finished file), speed and time left or the state in words beside the block bar,
 * then what else matters: size, networks, queue, or what to do. Compact: one line with the state's icon. [columns]: one
 * line with everything in columns. A tap on a finished file opens it; on another download it shows the inspector. A long
 * press chooses it, for its menu or for doing something with several.
 */
@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun DownloadRow(d: Download, go: Go, chosen: Set<Long>, open: Boolean, compact: Boolean, columns: Boolean, fit: Fit, modifier: Modifier) {
    val context = LocalContext.current
    val rules by Engine.schedule.collectAsStateWithLifecycle()
    val words = context.rowState(d, rules)
    val choosing = chosen.isNotEmpty()
    val on = d.id in chosen
    val size = (d.total ?: d.done.takeIf { it > 0 })?.let { Format.size(context, it) }
    val percent = d.fraction?.takeIf { d.state != State.Completed }?.let { Format.percent(context, it) }
    val toggle = { go.chosen = if (on) chosen - d.id else chosen + d.id }
    val moving = d.state == State.Downloading && !d.retrying && (d.torrent == null || d.torrent.phase == "downloading")
    val look = lookOf(d)
    val large = largeLetters()
    val yellow = colors.primary
    val name = d.name.ifEmpty { d.url }
    val icon: @Composable (Dp) -> Unit = { s ->
        Row(horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically) {
            if (choosing) Box(
                Modifier.size(20.dp).background(if (on) colors.onSurface else Color.Transparent, RoundedCornerShape(3.dp)).border(1.5.dp, if (on) colors.onSurface else colors.outline, RoundedCornerShape(3.dp)),
                contentAlignment = Alignment.Center,
            ) { if (on) Icon(Icons.Check, null, Modifier.size(15.dp), tint = colors.surface) }
            Icon(Kind.icon(d), null, Modifier.size(s), tint = colors.onSurfaceVariant)
        }
    }
    Row(
        modifier.fillMaxWidth().then(if (columns) Modifier.padding(horizontal = 12.dp) else Modifier).background(if (on || open) volt.selected else Color.Transparent)
            .drawBehind {
                val edge = 3.dp.toPx()
                if (on || open) drawRect(yellow, Offset(if (layoutDirection == LayoutDirection.Rtl) this.size.width - edge else 0f, 0f), Size(edge, this.size.height))
            }
            .combinedClickable(
                onClickLabel = if (d.state == State.Completed && !choosing) stringResource(R.string.open) else null,
                onLongClickLabel = stringResource(R.string.choose), onLongClick = { if (!on) toggle(); go.chosenMenu = true },
            ) {
                when {
                    choosing -> toggle()
                    d.state == State.Completed -> go.open(d)
                    else -> {
                        go.back()
                        go.selected = if (open) null else d.id
                    }
                }
            }
            .semantics { if (choosing || open) selected = on || open }
            .testTag("download-${d.id}"),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        when {
            columns -> Row(Modifier.weight(1f).heightIn(min = 48.dp), verticalAlignment = Alignment.CenterVertically) {
                Row(Modifier.weight(1f).padding(horizontal = 8.dp), horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically) {
                    icon(18.dp)
                    Name(name, Type21.button)
                }
                Text(size ?: "–", Modifier.width(76.dp).padding(horizontal = 8.dp), style = Type21.text, maxLines = 1, textAlign = TextAlign.End)
                Row(Modifier.width(150.dp).padding(start = 8.dp), horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
                    BlockBar(d, width = 96.dp)
                    if (d.state == State.Completed) Icon(Icons.Check, stringResource(R.string.state_completed), Modifier.size(16.dp), tint = volt.ok)
                    else if (percent != null) Text(percent, style = Type21.button, maxLines = 1)
                }
                Box(Modifier.width(128.dp).padding(horizontal = 8.dp)) {
                    if (moving) Text(d.etaSecs?.let { Format.eta(context, it) } ?: words, style = Type21.small, color = colors.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis)
                    else StateWords(look, words)
                }
                Text(if (moving) Format.mega(context, d.bps) else "–", Modifier.width(84.dp).padding(horizontal = 8.dp), style = Type21.button, maxLines = 1, textAlign = TextAlign.End)
            }
            compact && !large -> Row(Modifier.weight(1f).heightIn(min = 52.dp).padding(start = 16.dp, end = 14.dp), horizontalArrangement = Arrangement.spacedBy(12.dp), verticalAlignment = Alignment.CenterVertically) {
                icon(21.dp)
                Box(Modifier.weight(1f)) { Name(name, Type21.name) }
                Icon(look.icon, words, Modifier.size(16.dp), tint = look.tone)
                BlockBar(d, height = 8.dp, width = fit.bar)
                End(d, percent)
            }
            else -> Row(Modifier.weight(1f).heightIn(min = 76.dp).padding(start = 16.dp, end = 14.dp, top = 10.dp, bottom = 6.dp), horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                Box(Modifier.padding(top = 1.dp)) { icon(22.dp) }
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                    Row(horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically) {
                        Box(Modifier.weight(1f)) { if (large) FileName(name, Type21.name) else Name(name, Type21.name) }
                        End(d, percent)
                    }
                    // Large letters get the bar a line of its own; it never pushes the words away.
                    if (large) BlockBar(d, Modifier.fillMaxWidth().padding(vertical = 3.dp), width = null)
                    Row(horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically) {
                        if (moving) Text(
                            buildAnnotatedString {
                                withStyle(SpanStyle(color = colors.onSurface, fontWeight = FontWeight.SemiBold)) { append(Format.rate(context, d.bps)) }
                                d.etaSecs?.let { append(" · " + Format.eta(context, it)) }
                            },
                            Modifier.weight(1f), style = r21(13.0, 17.0), color = colors.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis,
                        ) else StateWords(look, words, Modifier.weight(1f))
                        if (!large) BlockBar(d, width = fit.bar)
                    }
                    val third = listOfNotNull(size, thirdOf(d, rules, moving)).joinToString(" · ")
                    if (third.isNotEmpty()) Text(third, style = Type21.tiny, color = volt.textTertiary, maxLines = if (large) 2 else 1, overflow = TextOverflow.Ellipsis)
                }
            }
        }
    }
}

/** A name in one line, its end left out where it is too long, as drawn; TalkBack says all of it. */
@Composable
private fun Name(text: String, style: TextStyle) = Text(text, style = style.copy(textDirection = TextDirection.Content, textAlign = startOfScreen()), maxLines = 1, overflow = TextOverflow.Ellipsis)

/** What else matters of a download, after its size: what carries it, when it runs, or what the person can do. */
@Composable
private fun thirdOf(d: Download, rules: List<Rule>, moving: Boolean): String? {
    val context = LocalContext.current
    val locale = LocalConfiguration.current.locales[0]
    val adapters by Engine.adapters.collectAsStateWithLifecycle()
    val queues by Engine.queues.collectAsStateWithLifecycle()
    val rest by Power.rest.collectAsStateWithLifecycle()
    val queue = queues.firstOrNull { it.id == d.queue }
    return when {
        d.state == State.Completed -> stringResource(R.string.tap_to_open)
        d.state == State.Failed && d.error?.code in EXPIRED && d.torrent == null && !d.media -> stringResource(R.string.row_new_address)
        d.torrent != null && d.state.active -> stringResource(R.string.kind_torrent) + " · " + pluralStringResource(R.plurals.row_peers, d.torrent.peers, d.torrent.peers)
        moving -> d.links.filter { it.bps > 0 }.map { l -> adapters.firstOrNull { it.id == l.id }?.kind?.let { kindNameOf(context, it) } ?: l.name }.distinct().takeIf { it.isNotEmpty() }?.joinToString(" + ")
        d.state != State.Queued -> null
        rest != Power.Rest.None && d.waiting == "offline" -> stringResource(R.string.rest_row)
        d.waiting == "queue_stopped" || d.waiting == "scheduled" -> {
            // Only where one rule starts this queue, and starts it every day.
            val daily = rules.filter { it.enabled && it.queue == d.queue && it.action == "start_queue" }.singleOrNull()?.let { it.date == null && it.days.all { day -> day } } == true
            val every = stringResource(R.string.schedule_every_day).replaceFirstChar { c -> c.lowercase(locale) }
            listOfNotNull(queue?.let { queueName(it) }, every.takeIf { daily }).joinToString(" · ").ifEmpty { null }
        }
        d.waiting == "queue_full" && queue != null -> {
            val all by Engine.downloads.collectAsStateWithLifecycle()
            val next = queue.order.firstOrNull { id -> all[id]?.let { it.state == State.Queued && it.waiting == "queue_full" } == true }
            if (next == d.id) stringResource(R.string.row_next, queue.maxActive) else queueOf(d)
        }
        else -> queueOf(d)
    }
}

@Composable
private fun StateWords(look: Look, words: String, modifier: Modifier = Modifier) = Row(modifier, horizontalArrangement = Arrangement.spacedBy(4.dp), verticalAlignment = Alignment.CenterVertically) {
    Icon(if (look.icon === Icons.Done) Icons.Check else look.icon, null, Modifier.size(13.dp), tint = look.mark)
    Text(words, style = r21(13.0, 17.0, 500), color = look.tone, maxLines = 1, overflow = TextOverflow.Ellipsis)
}

/** The end of a row: the percent, or the check of a finished file. */
@Composable
private fun End(d: Download, percent: String?) = Box(Modifier.widthIn(min = 34.dp), contentAlignment = Alignment.CenterEnd) {
    when {
        d.state == State.Completed -> Icon(Icons.Check, stringResource(R.string.state_completed), Modifier.size(17.dp), tint = volt.ok)
        percent != null -> Text(percent, style = Type21.button, maxLines = 1)
    }
}

/** The one thing a person most likely wants of a download in this state. */
fun actionOf(d: Download) = when {
    d.hold != null -> Icons.Alert to R.string.insecure_allow
    d.underWay -> Icons.PauseFilled to R.string.pause
    d.state == State.Completed -> Icons.Open to R.string.open
    d.state == State.Failed || d.state == State.Cancelled -> Icons.Retry to R.string.retry
    d.state == State.Queued -> Icons.Play to R.string.start_now
    else -> Icons.Play to R.string.resume
}

@Composable
private fun Empty(filter: Filter, go: Go) {
    Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = 16.dp, vertical = 24.dp)) {
        Text(stringResource(R.string.empty_title), Modifier.semantics { heading() }, style = r21(18.0, 24.0, 600))
        Text(
            stringResource(
                when (filter) {
                    Filter.All -> R.string.empty_all
                    Filter.Active -> R.string.empty_active
                    Filter.Waiting -> R.string.empty_waiting
                    Filter.Paused -> R.string.empty_paused
                    Filter.Completed -> R.string.empty_finished
                    Filter.Failed -> R.string.empty_failed
                },
            ),
            Modifier.padding(top = 12.dp).widthIn(max = 360.dp), style = r21(14.0, 21.0), color = colors.onSurfaceVariant,
        )
        if (filter == Filter.All) Column(Modifier.padding(top = 18.dp).widthIn(max = 360.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Btn(stringResource(R.string.paste_link), Modifier.fillMaxWidth().testTag("paste"), Icons.Paste, yellow = true) { go.paste() }
            Btn(stringResource(R.string.open_browser), Modifier.fillMaxWidth().testTag("empty-browser"), Icons.Browser) { go.browse("") }
            Btn(stringResource(R.string.add_torrent), Modifier.fillMaxWidth().testTag("empty-torrent"), Icons.Magnet) { go.add(Draft(pick = true)) }
        }
    }
}

@Composable
fun Message(icon: ImageVector?, title: String?, text: String) {
    Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(32.dp), verticalArrangement = Arrangement.Center, horizontalAlignment = Alignment.CenterHorizontally) {
        if (icon != null) Icon(icon, null, Modifier.size(40.dp), tint = volt.error)
        if (title != null) Text(title, Modifier.padding(top = 12.dp), style = type.headlineSmall, textAlign = TextAlign.Center)
        Text(text, Modifier.padding(top = 8.dp).widthIn(max = 360.dp), style = type.bodyMedium, color = colors.onSurfaceVariant, textAlign = TextAlign.Center)
    }
}

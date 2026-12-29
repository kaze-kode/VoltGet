// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import android.net.Uri
import androidx.compose.animation.core.animateDpAsState
import androidx.compose.animation.core.snap
import androidx.compose.animation.core.tween
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.Orientation
import androidx.compose.foundation.gestures.draggable
import androidx.compose.foundation.gestures.rememberDraggableState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.IntrinsicSize
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextDirection
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.voltget.android.R
import com.voltget.android.core.Details
import com.voltget.android.core.Download
import com.voltget.android.core.Engine
import com.voltget.android.core.MAIN_QUEUE
import com.voltget.android.core.Read
import com.voltget.android.core.State
import com.voltget.android.core.Storage
import com.voltget.android.work.Power
import kotlinx.coroutines.delay
import org.json.JSONObject

/*
 * The inspector (round 2.1, r21-04, r21-07, r21-10 to r21-12, r21-16): the selected download under the list on a phone
 * and an upright tablet, beside it where there is room. Pause, Properties and Open folder never move.
 */

/**
 * The phone's inspector. Closed it is one line and the three actions; drawn up (or tapped) it shows the transfer live.
 * Drawn down it closes, and drawn down again it goes. [room]: its height when drawn up. [tight]: a window of 320 dp.
 */
@Composable
fun InspectorSheet(d: Download, go: Go, room: Dp, wide: Boolean, tight: Boolean) {
    val open = go.inspecting
    val failed = needsPerson(d)
    val still = reducedMotion()
    var pulled by remember { mutableFloatStateOf(0f) }
    val enough = with(LocalDensity.current) { 28.dp.toPx() }
    val edge = if (volt.accentText == colors.primary) volt.strong else colors.outlineVariant
    // What the body has between the line above it and the actions under it.
    val body by animateDpAsState(if (open && !failed) (room - 127.dp).coerceAtLeast(120.dp) else 0.dp, if (still) snap() else tween(220), label = "inspector")
    Surface(color = volt.raised, contentColor = colors.onSurface, modifier = Modifier.fillMaxWidth().testTag("inspector")) {
        Column(Modifier.heightIn(max = room)) {
            HorizontalDivider(color = edge)
            // The handle and the line under it are one target to draw or tap.
            Column(
                Modifier.fillMaxWidth()
                    .draggable(
                        rememberDraggableState { pulled += it }, Orientation.Vertical,
                        onDragStarted = { pulled = 0f },
                        onDragStopped = {
                            when {
                                pulled < -enough -> go.inspecting = true
                                pulled > enough && go.inspecting -> go.inspecting = false
                                pulled > enough -> go.selected = null
                            }
                        },
                    )
                    .clickable(onClickLabel = stringResource(if (open) R.string.show_less else R.string.show_more), role = Role.Button) { if (failed) go.selected = null else go.inspecting = !open }
                    .testTag("inspector-handle"),
            ) {
                Box(Modifier.fillMaxWidth().height(18.dp), contentAlignment = Alignment.Center) { Box(Modifier.size(32.dp, 4.dp).background(colors.outline.copy(alpha = 0.7f), CircleShape)) }
                InspectorHead(d, go, if (open || failed) Icons.Expand else Icons.Collapse, if (wide) 32.dp else 30.dp, peek = !open, speed = !open && !failed && !tight, source = true)
            }
            if (failed) Column(Modifier.weight(1f, fill = false).verticalScroll(rememberScrollState()).testTag("inspector-body")) { Repair(d, go) }
            else if (body > 0.dp) Box(Modifier.weight(1f, fill = false).height(body).clipToBounds()) {
                Column(Modifier.verticalScroll(rememberScrollState()).testTag("inspector-body")) { InspectorBody(d, go, if (wide) Place21.Wide else Place21.Sheet) }
            }
            InspectorActions(d, go)
        }
    }
}

/** Where the inspector stands: the phone's sheet, the upright tablet's, beside the list, or beside it on a phone on its side. */
private enum class Place21 { Sheet, Wide, Pane, Low }

/** The inspector in a pane of its own, beside the list. */
@Composable
fun InspectorPane(d: Download, go: Go, low: Boolean) {
    Column(Modifier.fillMaxSize().testTag("inspector")) {
        Spacer(Modifier.height(if (low) 12.dp else 16.dp))
        InspectorHead(d, go, null, if (low) 26.dp else 32.dp, peek = low, speed = false, source = false)
        Column(Modifier.weight(1f).verticalScroll(rememberScrollState()).testTag("inspector-body")) {
            if (needsPerson(d)) Repair(d, go) else InspectorBody(d, go, if (low) Place21.Low else Place21.Pane)
        }
        InspectorActions(d, go, short = low)
    }
}

/** [peek]: what moves and what is left; else the state and, with [source], where it comes from. */
@Composable
private fun InspectorHead(d: Download, go: Go, mark: ImageVector?, icon: Dp, peek: Boolean, speed: Boolean, source: Boolean) {
    val context = LocalContext.current
    val failed = needsPerson(d)
    Row(
        Modifier.fillMaxWidth().padding(start = 16.dp, end = if (mark != null) 4.dp else 16.dp, bottom = 8.dp), horizontalArrangement = Arrangement.spacedBy(12.dp), verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(if (failed) Icons.Failed else Kind.icon(d), null, Modifier.size(icon), tint = if (failed) volt.error else colors.onSurfaceVariant)
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            val name = d.name.ifEmpty { d.url }
            val lines = if (largeLetters()) 2 else 1
            val size = (d.total ?: d.done.takeIf { it > 0 })?.let { Format.size(context, it) }
            val running = d.state == State.Downloading && !d.retrying
            val facts = when {
                failed -> listOf(Format.ltr(name), d.total?.let { stringResource(R.string.kept, stringResource(R.string.size_of, Format.size(context, d.done), Format.size(context, it))) } ?: stringResource(R.string.kept, Format.size(context, d.done)))
                go.page == "network" && running -> {
                    val now = flowOf(d.id).lastOrNull()
                    val total = Format.rate(context, d.bps)
                    if (now != null && now.mobile > 0 && now.wifi + now.other > 0) listOf(
                        kindName(now.first) + " " + shortRate(context, now.wifi + now.other, total), stringResource(R.string.net_mobile_short) + " " + Format.rate(context, now.mobile),
                        (d.connections ?: 0).let { pluralStringResource(R.plurals.overview_connections, it, it) },
                    ) else listOfNotNull(now?.let { kindName(if (it.mobile > 0) "mobile" else it.first) }, d.connections?.let { pluralStringResource(R.plurals.overview_connections, it, it) })
                }
                peek -> listOfNotNull(
                    size, d.fraction?.takeIf { d.state != State.Completed }?.let { Format.percent(context, it) },
                    if (running && d.etaSecs != null) stringResource(R.string.time_left, Format.eta(context, d.etaSecs)) else context.shortState(d),
                )
                else -> listOfNotNull(size, context.shortState(d), host(d.source ?: d.url).takeIf { source && d.torrent == null && it.isNotEmpty() }?.let(Format::ltr))
            }
            if (failed) Text(context.shortState(d), Modifier.semantics { heading() }, style = Type21.head, maxLines = lines, overflow = TextOverflow.Ellipsis)
            else Text(name, style = Type21.head.copy(textDirection = TextDirection.Content, textAlign = startOfScreen()), maxLines = lines, overflow = TextOverflow.Ellipsis)
            Text(facts.joinToString(" · "), style = Type21.small, color = colors.onSurfaceVariant, maxLines = lines, overflow = TextOverflow.Ellipsis)
        }
        if (speed && d.state == State.Downloading) Num(Format.rate(context, d.bps), 17.0, 22.0)
        if (mark != null) Box(Modifier.size(48.dp), contentAlignment = Alignment.Center) { Icon(mark, null, Modifier.size(22.dp)) }
    }
}

/** Read while it is looked at: once for each state, and every two seconds while bytes move (average and peak change). Another [turn] reads it again. */
@Composable
fun detailsOf(d: Download, turn: Int = 0): Details? {
    var details by remember(d.id) { mutableStateOf<Details?>(null) }
    LaunchedEffect(d.id, d.state, d.torrent?.phase, turn) {
        while (true) {
            runCatching { (Engine.call("get", "id" to d.id) as? JSONObject)?.let { details = Read.details(it, Engine.downloads.value[d.id]) } }
            if (!d.state.active) break
            delay(2_000)
        }
    }
    return details
}

@Composable
private fun InspectorBody(d: Download, go: Go, at: Place21) {
    val x = detailsOf(d)
    val large = largeLetters()
    when (at) {
        Place21.Wide -> Row(Modifier.padding(horizontal = 20.dp), horizontalArrangement = Arrangement.spacedBy(32.dp)) {
            Column(Modifier.weight(420f), verticalArrangement = Arrangement.spacedBy(10.dp)) { Moving(d, at) }
            Column(Modifier.weight(308f).padding(top = 6.dp)) {
                Waits(d, go)
                Statistics(d, x, across = 2, at)
                InspectorFacts(d, x, at)
                AllProperties(d, go)
            }
        }
        Place21.Low -> Column(Modifier.padding(horizontal = 16.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Moving(d, at)
            Waits(d, go)
        }
        else -> Column(Modifier.padding(start = 16.dp, end = 16.dp, top = 2.dp)) {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) { Moving(d, at) }
            Waits(d, go)
            Statistics(d, x, across = if (large) 2 else 4, at)
            InspectorFacts(d, x, at)
            AllProperties(d, go)
        }
    }
}

/** The speed, how far it is, the blocks as they lie on the disk, and this download's own Volt Flow. */
@Composable
private fun Moving(d: Download, at: Place21) {
    val context = LocalContext.current
    val low = at == Place21.Low
    if (d.state == State.Downloading || d.state.active) {
        if (low) Num(Format.rate(context, d.bps), 24.0, 28.0, Modifier.testTag("inspector-speed"))
        else Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween, verticalAlignment = Alignment.Bottom) {
            Num(Format.rate(context, d.bps), 34.0, 38.0, Modifier.testTag("inspector-speed"))
            Column(horizontalAlignment = Alignment.End, verticalArrangement = Arrangement.spacedBy(1.dp)) {
                d.fraction?.let { Text(Format.percent(context, it), style = r21(17.0, 22.0, 600, -.02)) }
                d.etaSecs?.let { Text(stringResource(R.string.time_left, Format.eta(context, it)), style = Type21.small, color = colors.onSurfaceVariant, maxLines = 1) }
            }
        }
    }
    if (d.state != State.Completed) BlockBar(d, Modifier.fillMaxWidth(), blocks = 30, height = if (low) 10.dp else 12.dp, width = null, ranges = true)
    if (at == Place21.Sheet && d.state != State.Completed) FlowRow(Modifier.fillMaxWidth().offset(y = (-4).dp), horizontalArrangement = Arrangement.SpaceBetween) {
        Text(d.total?.let { stringResource(R.string.size_of, Format.size(context, d.done), Format.size(context, it)) } ?: Format.size(context, d.done), style = Type21.note, color = colors.onSurfaceVariant)
        val regions = regionsOf(d)
        val facts = listOfNotNull(
            regions.takeIf { it > 0 }?.let { pluralStringResource(R.plurals.regions, it, it) },
            d.connections?.takeIf { d.state.active && it > 0 }?.let { pluralStringResource(R.plurals.overview_connections, it, it) },
        )
        if (facts.isNotEmpty()) Text(facts.joinToString(" · "), Modifier.padding(start = 8.dp), style = Type21.note, color = colors.onSurfaceVariant)
    }
    if (d.state.active) {
        if (low) VoltFlow(flowOf(d.id), Modifier.fillMaxWidth().padding(top = 8.dp), 48.dp)
        else NamedFlow(flowOf(d.id), if (at == Place21.Sheet) 68.dp else if (at == Place21.Wide) 96.dp else 84.dp, Modifier.padding(top = 6.dp), units = at != Place21.Pane)
    }
}

/** In how many places of the file bytes are written now: the engine marks them in its map. */
internal fun regionsOf(d: Download): Int = if (!d.state.active) 0 else d.map?.count { it.toInt() and 0x80 != 0 } ?: 0

/**
 * Volt Flow with each network's name and speed at its own band: every value drawn is also said. [units]: with "MB/s", which
 * a narrow pane says once, in the total over it.
 */
@Composable
fun NamedFlow(flow: List<FlowSample>, height: Dp, modifier: Modifier = Modifier, units: Boolean = true) {
    val context = LocalContext.current
    val now = flow.lastOrNull() ?: FlowSample(0, 0, 0)
    val mobile = flow.any { it.mobile > 0 }
    val first = flow.any { it.wifi + it.other > 0 }
    val total = Format.rate(context, now.total)
    fun said(bps: Long) = if (units) Format.rate(context, bps) else shortRate(context, bps, total)
    Column(modifier, verticalArrangement = Arrangement.spacedBy(6.dp)) {
        if (first) Over(kindName(now.first) + " · " + said(now.wifi + now.other), icon = if (now.first == "wifi") Icons.Wifi else Icons.Nodes)
        else if (mobile) Over(kindName("mobile") + " · " + said(now.mobile), icon = Icons.Signal)
        VoltFlow(flow, Modifier.fillMaxWidth(), height, axis = true)
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
            Box(Modifier.weight(1f)) { if (first && mobile) Over(kindName("mobile") + " · " + said(now.mobile), icon = Icons.Signal) }
            Text(stringResource(R.string.flow_last_60) + " · " + stringResource(R.string.prop_now, "").trim() + " ●", style = r21(11.0, 14.0), color = volt.textTertiary, maxLines = 1)
        }
    }
}

/** Four figures without boxes: time left, connections, peak and average. A value the engine does not have is not shown. */
@Composable
private fun Statistics(d: Download, x: Details?, across: Int, at: Place21) {
    val context = LocalContext.current
    val average = x?.let { averageOf(it, d) }
    val peak = x?.peakBps?.takeIf { it > 0 }
    val list = listOfNotNull(
        d.etaSecs?.takeIf { d.state == State.Downloading }?.let { stringResource(R.string.stat_left) to Format.clock(context, it) },
        d.connections?.takeIf { d.state.active && it > 0 }?.let { stringResource(if (at == Place21.Wide) R.string.detail_connections else R.string.stat_connections) to Format.count(context, it) },
        peak?.let { stringResource(R.string.stat_peak) to Format.rate(context, it) },
        average?.let { stringResource(if (at == Place21.Pane) R.string.stat_average_short else R.string.stat_average) to Format.rate(context, it) },
    )
    Stats(list, across, Modifier.padding(top = if (at == Place21.Wide) 0.dp else if (at == Place21.Pane) 14.dp else 16.dp))
}

/** Figures under their names in capitals (`.R-stats`), in columns of one width. */
@Composable
fun Stats(list: List<Pair<String, String>>, across: Int, modifier: Modifier = Modifier) {
    if (list.isEmpty()) return
    // Below 360 dp four figures with their units need the room of the gaps.
    val gap = if (LocalConfiguration.current.screenWidthDp < 360) 5.dp else 12.dp
    Column(modifier, verticalArrangement = Arrangement.spacedBy(14.dp)) {
        for (line in list.chunked(across)) Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(gap)) {
            for ((label, value) in line) Column(Modifier.weight(1f).semantics(mergeDescendants = true) {}, verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Over(label, size = 10.5)
                Num(value, 17.0, 22.0, fit = true)
            }
            // A last line that is not full keeps its columns.
            repeat(across - line.size) { Spacer(Modifier.weight(1f)) }
        }
    }
}

/** The honest average: the engine's own bytes over its own time (`transfer_bytes / transfer_millis`). */
fun averageOf(x: Details, d: Download): Long? {
    val ms = x.transferMillis ?: return null
    val bytes = x.transferBytes ?: d.total?.takeIf { d.state == State.Completed } ?: return null
    return (bytes * 1000.0 / ms).toLong().takeIf { ms > 0 && it > 0 }
}

@Composable
private fun InspectorFacts(d: Download, x: Details?, at: Place21) {
    val context = LocalContext.current
    val adapters by Engine.adapters.collectAsStateWithLifecycle()
    Spacer(Modifier.height(if (at == Place21.Wide) 13.dp else 13.dp))
    if (at != Place21.Sheet) host(d.source ?: d.url).takeIf { it.isNotEmpty() && d.torrent == null }?.let { Kv(stringResource(R.string.detail_source), Format.ltr(it)) }
    Kv(stringResource(R.string.add_folder), Format.ltr(Storage.shown(d.path.substringBeforeLast('/'))))
    if (d.state == State.Completed) Kv(stringResource(R.string.detail_size), Format.size(context, d.total ?: d.done))
    val nets = (d.links.ifEmpty { x?.links.orEmpty() }).filter { it.bytes > 0 }
    val short = stringResource(R.string.net_mobile_short)
    if (nets.isNotEmpty()) Kv(
        stringResource(R.string.detail_networks),
        nets.joinToString(" · ") { l -> "${adapters.firstOrNull { it.id == l.id }?.kind?.let { if (it == "mobile") short else kindNameOf(context, it) } ?: l.name} ${Format.size(context, l.bytes)}" },
    )
    if (at == Place21.Sheet) x?.let { checksShort(context, d, it) }?.let { Kv(stringResource(R.string.section_checks), it) }
}

@Composable
private fun AllProperties(d: Download, go: Go) = Row(
    Modifier.fillMaxWidth().padding(top = 5.dp).clickable(role = Role.Button) { go.details(d.id) }.testTag("inspector-all").heightIn(min = 44.dp), verticalAlignment = Alignment.CenterVertically,
) {
    Text(stringResource(R.string.all_properties), Modifier.weight(1f), style = Type21.name)
    Icon(Icons.Chevron, null, Modifier.size(20.dp))
}

/** Whether the download stopped for a reason only the person can settle: its reason and the way back are shown at once. */
fun needsPerson(d: Download) = d.state == State.Failed && d.error != null

/**
 * What happened in words, what is kept, and the way back that fits the reason (r21-07): for an address that has run out, a
 * new one, or the browser, which opens the page the download came from, or its site where that page is not known.
 */
@Composable
fun Repair(d: Download, go: Go, inset: Dp = 16.dp) {
    val context = LocalContext.current
    val error = d.error ?: return
    val address = error.code in EXPIRED && !d.media && d.torrent == null
    var page by remember(d.id) { mutableStateOf<String?>(null) }
    var signing by remember { mutableStateOf(false) }
    LaunchedEffect(d.id) { if (address) page = runCatching { Engine.call("refresh_page", "id" to d.id) as? String }.getOrNull() }
    Column(Modifier.fillMaxWidth().padding(start = inset, end = inset, bottom = 12.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        Text(
            context.errorText(error) + if (address) " " + (if (d.done > 0) stringResource(R.string.repair_address, d.fraction?.let { Format.percent(context, it) } ?: Format.size(context, d.done)) else stringResource(R.string.repair_address_none)) else "",
            Modifier.testTag("repair"), style = r21(14.0, if (LocalConfiguration.current.locales[0].language == "ar") 23.0 else 21.0), color = colors.onSurfaceVariant,
        )
        val site = page ?: (d.source ?: d.url).let { Uri.parse(it) }.takeIf { it.scheme?.startsWith("http", true) == true && it.host != null }?.let { "${it.scheme}://${it.authority?.substringAfterLast('@')}/" }
        if (address) {
            val new: @Composable (Modifier) -> Unit = { m -> Btn(stringResource(R.string.refresh_title), m.testTag("repair-address"), Icons.Link, yellow = true) { go.refresh(d) } }
            val find: @Composable (Modifier) -> Unit = { m -> if (site != null) Btn(stringResource(R.string.refresh_browser), m.testTag("repair-browser"), Icons.Browser) { go.refreshing = Refreshing(d); go.browse(site) } }
            if (largeLetters()) Column(verticalArrangement = Arrangement.spacedBy(8.dp)) { new(Modifier.fillMaxWidth()); find(Modifier.fillMaxWidth()) }
            else Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) { new(Modifier.weight(1f)); if (site != null) find(Modifier.weight(1f)) }
        }
        if (error.kind == "auth_required") Btn(stringResource(R.string.login_title), Modifier.fillMaxWidth().testTag("repair-login"), Icons.Key, yellow = true) { signing = true }
    }
    if (signing) LoginDialog({ signing = false }) { u, p -> go.login(d, u, p) }
}

/** Why a wanted download does not run, with the one action that ends the wait (v13). */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun Waits(d: Download, go: Go) {
    val context = LocalContext.current
    val rest by Power.rest.collectAsStateWithLifecycle()
    var signing by remember { mutableStateOf(false) }
    if (d.hold != null) {
        Text(stringResource(R.string.insecure_title) + ". " + stringResource(R.string.insecure_explained), Modifier.padding(top = 8.dp), style = type.bodyMedium, color = volt.warn)
        return
    }
    if (d.state != State.Queued || d.waiting == null) return
    Text(context.stateText(d), Modifier.padding(top = 8.dp).testTag("waits"), style = type.bodyMedium, color = colors.onSurfaceVariant)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
        when {
            rest != Power.Rest.None && d.waiting == "offline" -> Plain(stringResource(R.string.rest_anyway), color = volt.accentText) { Power.allow(context) }
            d.waiting == "credentials" -> Plain(stringResource(R.string.login_title), color = volt.accentText) { signing = true }
            d.waiting == "quota" || d.waiting == "offline" || d.waiting == "excluded_route" -> Plain(stringResource(R.string.nav_when), color = volt.accentText) { go.whenAndHow() }
            d.waiting == "queue_stopped" || d.waiting == "scheduled" -> Plain(stringResource(R.string.queues), color = volt.accentText) { go.open("queues") }
        }
        if (d.waiting in setOf("queue_full", "queue_stopped", "global_limit", "scheduled")) Plain(stringResource(R.string.start_now), color = volt.accentText) { go.withStorage { go.call("start", "id" to d.id) } }
    }
    if (signing) LoginDialog({ signing = false }) { u, p -> go.login(d, u, p) }
}

/**
 * The three actions, always in the same places. After a failure: try again, Properties, remove. While a live stream is
 * recorded: pause, Properties, stop and keep. [short]: the words of a narrow pane.
 */
@Composable
private fun InspectorActions(d: Download, go: Go, short: Boolean = false) {
    val look = actionOf(d)
    val failed = needsPerson(d)
    Row(Modifier.fillMaxWidth().heightIn(min = 52.dp).height(IntrinsicSize.Min).padding(start = 8.dp, end = 8.dp, bottom = 4.dp), horizontalArrangement = Arrangement.spacedBy(4.dp)) {
        InspectorAction(look.first, if (look.first === Icons.PauseFilled) 19.dp else 18.dp, stringResource(look.second), Modifier.weight(1f).testTag("inspector-primary"), if (failed) colors.onSurface else volt.accentText, if (failed) colors.onSurface else volt.accentEdge) { go.primary(d) }
        InspectorAction(Icons.Doc, 18.dp, stringResource(if (short) R.string.properties_short else R.string.properties), Modifier.weight(1f).testTag("inspector-properties"), colors.onSurface) { go.details(d.id) }
        if (failed) InspectorAction(Icons.Delete, 18.dp, stringResource(R.string.remove), Modifier.weight(1f).testTag("inspector-remove"), volt.error) { go.remove(d); go.selected = null }
        else if (d.recording) InspectorAction(Icons.Stop, 18.dp, stringResource(R.string.stop_keep), Modifier.weight(1f).testTag("inspector-stop-keep"), colors.onSurface, lines = 2) { go.keepRecording(d) }
        else InspectorAction(Icons.FolderOpen, 18.dp, stringResource(if (short) R.string.folder_short else R.string.open_folder), Modifier.weight(1f).testTag("inspector-folder"), colors.onSurface) { go.openFolder(d) }
    }
}

/** [lines]: two for a label that is long in most languages, rather than letters too small to read. */
@Composable
private fun InspectorAction(icon: ImageVector, size: Dp, label: String, modifier: Modifier, color: Color, tint: Color = color, lines: Int = 1, onClick: () -> Unit) {
    val press = modifier.fillMaxHeight().heightIn(min = 48.dp).clip(RoundedCornerShape(6.dp)).clickable(role = Role.Button, onClick = onClick)
    if (largeLetters()) Column(press.padding(horizontal = 4.dp, vertical = 6.dp), horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.Center) {
        Icon(icon, null, Modifier.size(20.dp), tint = tint)
        Text(label, Modifier.padding(top = 2.dp), style = type.labelMedium, color = color, maxLines = 2, overflow = TextOverflow.Ellipsis, textAlign = TextAlign.Center)
    } else Row(press, horizontalArrangement = Arrangement.Center, verticalAlignment = Alignment.CenterVertically) {
        Icon(icon, null, Modifier.size(size), tint = tint)
        if (lines == 1) OneLine(label, Modifier.padding(start = 8.dp), style = Type21.button.copy(color = color), least = 10.sp)
        else Text(label, Modifier.weight(1f, fill = false).padding(start = 8.dp), style = r21(12.0, 15.0, 600), color = color, maxLines = lines, overflow = TextOverflow.Ellipsis)
    }
}

/** The queue a download waits in, when it is not the main one. */
@Composable
fun queueOf(d: Download): String? {
    val queues by Engine.queues.collectAsStateWithLifecycle()
    return if (d.queue == MAIN_QUEUE) null else queues.firstOrNull { it.id == d.queue }?.name
}

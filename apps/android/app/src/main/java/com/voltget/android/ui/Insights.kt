// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.voltget.android.R
import com.voltget.android.core.Adapter
import com.voltget.android.core.Download
import com.voltget.android.core.Engine
import com.voltget.android.core.Link
import com.voltget.android.core.Prefs
import com.voltget.android.core.Quota
import com.voltget.android.core.Read
import com.voltget.android.core.State
import org.json.JSONObject

/**
 * Network insights (round 2.1, r21-03): the last minute of every download together, by network, large; each network with
 * its speed now, its part of the whole and what it brought since VoltGet was started; the allowance and the way to When and
 * how. Every figure is the engine's (`per_interface`), sampled once a second while VoltGet is on screen; nothing is estimated.
 */
@Composable
fun NetworkScreen(go: Go, bottom: Dp) {
    val context = LocalContext.current
    val prefs = remember { Prefs.of(context) }
    val changed by prefs.changes.collectAsStateWithLifecycle()
    val both = remember(changed) { prefs.bothNetworks }
    val all by Engine.downloads.collectAsStateWithLifecycle()
    val session by FlowHistory.session.collectAsStateWithLifecycle()
    val quota by produceState<Quota?>(null) { Engine.ready(); value = allowance() }
    var menu by remember { mutableStateOf(false) }
    val running = all.values.filter { it.state.active }
    val flow = flowOfAll()
    val now = flow.lastOrNull() ?: FlowSample(0, 0, 0)
    Column(Modifier.fillMaxSize()) {
        PageHead(stringResource(R.string.network_insights), go::back) {
            Box {
                Act(Icons.More, stringResource(R.string.more), Modifier.testTag("network-more"), size = 20.dp) { menu = true }
                Menu(menu, { menu = false }) {
                    DropdownMenuItem({ Text(stringResource(R.string.statistics), style = r21(15.0, 20.0)) }, { menu = false; go.open("stats") }, Modifier.testTag("network-stats"), leadingIcon = { Icon(Icons.Chart, null, Modifier.size(18.dp), tint = colors.onSurfaceVariant) })
                    DropdownMenuItem({ Text(stringResource(R.string.nav_when), style = r21(15.0, 20.0)) }, { menu = false; go.whenAndHow() }, leadingIcon = { Icon(Icons.Settings, null, Modifier.size(18.dp), tint = colors.onSurfaceVariant) })
                }
            }
        }
        Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = 16.dp).padding(bottom = bottom + 16.dp).lineLength().testTag("network")) {
            val connections = running.sumOf { it.connections ?: 0 }
            val together = now.mobile > 0 && now.wifi + now.other > 0
            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Overline(stringResource(R.string.volt_boost) + " · " + stringResource(if (both) R.string.on else R.string.off), color = if (both) volt.accentText else volt.textTertiary)
                Num(Format.rate(context, now.total), 44.0, 48.0)
                Text(
                    listOfNotNull(
                        pluralStringResource(R.plurals.downloads_count, running.size, running.size),
                        if (connections > 0) pluralStringResource(R.plurals.overview_connections, connections, connections) else null,
                        if (together) stringResource(R.string.networks_together) else null,
                    ).joinToString(" · "),
                    style = Type21.small, color = colors.onSurfaceVariant,
                )
            }
            NamedFlow(flow, 150.dp, Modifier.padding(top = 16.dp))

            // The networks side by side, then their parts of the whole as one bar. One that is not used is said to be at nothing.
            class Net(val color: Color, val name: String, val bps: Long, val bytes: Long)
            val nets = listOf(
                Net(volt.flowPrimary, kindName(now.first), now.wifi + now.other, session.wifi + session.other),
                Net(volt.flowSecondary, kindName("mobile"), now.mobile, session.mobile),
            )
            Row(Modifier.padding(top = 18.dp)) {
                for (n in nets) Column(Modifier.weight(1f).semantics(mergeDescendants = true) {}, verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    Row(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically) {
                        Box(Modifier.width(12.dp).height(2.dp).background(n.color))
                        Text(n.name, style = Type21.small, color = colors.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis)
                    }
                    Num(Format.rate(context, n.bps), 24.0, 28.0)
                    Text(
                        stringResource(R.string.share_of_total, Format.percent(context, if (now.total > 0) n.bps.toFloat() / now.total else 0f)) + " · " + stringResource(R.string.this_session, Format.size(context, n.bytes)),
                        Modifier.padding(end = 8.dp), style = Type21.note, color = colors.onSurfaceVariant,
                    )
                }
            }
            Row(Modifier.fillMaxWidth().padding(top = 12.dp).height(6.dp), horizontalArrangement = Arrangement.spacedBy(2.dp)) {
                if (now.total == 0L) Box(Modifier.weight(1f).fillMaxHeight().background(volt.track, RoundedCornerShape(1.dp)))
                else for (n in nets) if (n.bps > 0) Box(Modifier.weight(n.bps.toFloat()).fillMaxHeight().background(n.color, RoundedCornerShape(1.dp)))
            }
            val moving = flow.filter { it.total > 0 }
            Stats(
                listOf(
                    stringResource(R.string.stat_connections) to Format.count(context, connections),
                    stringResource(R.string.stat_peak) to if (moving.isEmpty()) "–" else Format.rate(context, moving.maxOf { it.total }),
                    stringResource(R.string.stat_average) to if (moving.isEmpty()) "–" else Format.rate(context, moving.sumOf { it.total } / moving.size),
                    stringResource(R.string.net_mobile_short) to Format.size(context, session.mobile),
                ),
                across = if (largeLetters()) 2 else 4, Modifier.padding(top = 20.dp),
            )
            val used = quota?.let { q ->
                Format.size(context, q.used) + " " + stringResource(when (q.period) { "daily" -> R.string.allowance_of_day; "weekly" -> R.string.allowance_of_week; else -> R.string.allowance_of_month }, Format.size(context, q.limit))
            } ?: stringResource(R.string.limit_none)
            val over = quota?.takeIf { it.exhausted || it.warning }
            Row(Modifier.fillMaxWidth().padding(top = 8.dp).clickable(onClickLabel = stringResource(R.string.nav_when), role = Role.Button) { go.whenAndHow() }.testTag("network-when")) {
                Text(
                    buildAnnotatedString {
                        append(stringResource(R.string.set_allowance) + ": ")
                        withStyle(SpanStyle(color = when { over == null -> colors.onSurfaceVariant; over.exhausted -> volt.error; else -> volt.warn })) { append(used) }
                        append(" · ")
                        withStyle(SpanStyle(color = volt.accentText)) { append(stringResource(R.string.nav_when)) }
                    },
                    style = Type21.note, color = colors.onSurfaceVariant,
                )
            }
        }
    }
}

/** One connected network: what it is, whether it is metered, and what the running downloads take over it now. */
@Composable
fun NetworkNow(a: Adapter, running: Collection<Download>, inset: Dp = 0.dp) {
    val context = LocalContext.current
    val bps = running.sumOf { d -> d.links.filter { it.id == a.id }.sumOf { it.bps } }
    Row(Modifier.fillMaxWidth().heightIn(min = 48.dp).padding(horizontal = inset).semantics(mergeDescendants = true) {}, verticalAlignment = Alignment.CenterVertically) {
        Icon(when (a.kind) { "wifi" -> Icons.Wifi; "mobile" -> Icons.Signal; "vpn", "tunnel" -> Icons.Shield; else -> Icons.Nodes }, null, Modifier.size(22.dp), tint = colors.onSurfaceVariant)
        Column(Modifier.weight(1f).padding(horizontal = 14.dp)) {
            Text(kindName(a.kind), style = type.bodyLarge)
            if (a.metered) Text(stringResource(R.string.net_metered), style = type.bodySmall, color = colors.onSurfaceVariant)
        }
        Text(if (bps > 0) Format.rate(context, bps) else "–", style = type.titleSmall.tabular, color = if (bps > 0) colors.onSurface else volt.textTertiary)
    }
}

/** How much of the mobile data allowance is used, and until when. */
@Composable
fun AllowanceBar(q: Quota, modifier: Modifier = Modifier) {
    val context = LocalContext.current
    Column(modifier.fillMaxWidth().padding(vertical = 6.dp).semantics(mergeDescendants = true) {}) {
        val used = if (q.limit > 0) (q.used.toFloat() / q.limit).coerceIn(0f, 1f) else 0f
        Box(Modifier.fillMaxWidth().height(6.dp).background(volt.track, RoundedCornerShape(2.dp))) {
            Box(Modifier.fillMaxWidth(used).fillMaxHeight().background(if (q.exhausted) volt.errorMark else if (q.warning) volt.warnMark else volt.held, RoundedCornerShape(2.dp)))
        }
        Text(
            stringResource(R.string.allowance_used, Format.size(context, q.used), Format.size(context, q.limit)) + " · " + stringResource(R.string.allowance_resets, Format.date(context, q.resetsAt)),
            Modifier.padding(top = 6.dp), style = type.bodySmall.tabular, color = colors.onSurfaceVariant,
        )
        if (q.exhausted || q.warning) Text(stringResource(if (q.exhausted) R.string.allowance_reached else R.string.allowance_near), style = type.bodySmall, color = if (q.exhausted) volt.error else volt.warn)
    }
}

/**
 * Statistics of the downloads in the list (removed ones are not counted, and this says so): how many finished and
 * failed, what was taken in all, over which network and of which kind. From the engine's records, nothing estimated.
 */
@Composable
fun StatsScreen(go: Go, bottom: Dp) {
    val context = LocalContext.current
    val all by Engine.downloads.collectAsStateWithLifecycle()
    val adapters by Engine.adapters.collectAsStateWithLifecycle()
    val list = all.values
    val completed = list.filter { it.state == State.Completed }
    // The list itself does not carry what each network brought; each download's record does.
    val links by produceState<List<Link>>(emptyList(), all.keys, completed.size) {
        value = all.keys.flatMap { id -> runCatching { (Engine.call("get", "id" to id) as? JSONObject)?.let { Read.details(it, null).links } }.getOrNull().orEmpty() }
    }
    Column(Modifier.fillMaxSize()) {
        PageHead(stringResource(R.string.statistics), go::back)
        Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = 16.dp).padding(bottom = bottom + 24.dp).lineLength().testTag("stats")) {
            Num(Format.size(context, list.sumOf { it.done }), 44.0, 48.0)
            Text(stringResource(R.string.statistics_taken), style = type.bodyMedium, color = colors.onSurfaceVariant)
            Text(stringResource(R.string.statistics_scope), Modifier.padding(top = 4.dp), style = type.bodySmall, color = volt.textTertiary)

            Heading(R.string.nav_downloads)
            Fact(stringResource(R.string.state_completed), Format.count(context, completed.size))
            Fact(stringResource(R.string.filter_active), Format.count(context, list.count { it.state.active }))
            Fact(stringResource(R.string.filter_waiting), Format.count(context, list.count { it.state == State.Queued }))
            Fact(stringResource(R.string.state_paused), Format.count(context, list.count { it.state == State.Paused }))
            Fact(stringResource(R.string.state_failed), Format.count(context, list.count { it.state == State.Failed || it.state == State.Cancelled }))

            val kinds = adapters.associate { it.id to it.kind }
            val unnamed = stringResource(R.string.net_other)
            val byNet = links.groupBy { l -> kinds[l.id]?.let { kindNameOf(context, it) } ?: l.name.ifEmpty { unnamed } }.mapValues { (_, l) -> l.sumOf { it.bytes } }.filterValues { it > 0 }
            if (byNet.isNotEmpty()) {
                Heading(R.string.detail_networks)
                for ((name, bytes) in byNet.entries.sortedByDescending { it.value }) Fact(name, Format.size(context, bytes))
            }

            val byKind = completed.groupBy { Kind.of(it) }.mapValues { (_, l) -> l.size to l.sumOf { it.total ?: it.done } }
            if (byKind.isNotEmpty()) {
                Heading(R.string.statistics_kinds)
                for ((kind, v) in byKind.entries.sortedByDescending { it.value.second }) {
                    Fact(stringResource(kind.label), pluralStringResource(R.plurals.statistics_files, v.first, Format.count(context, v.first)) + " · " + Format.size(context, v.second))
                }
            }
        }
    }
}

// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import android.content.Context
import androidx.compose.foundation.clickable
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
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.collapse
import androidx.compose.ui.semantics.expand
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextDirection
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.voltget.android.R
import com.voltget.android.core.Details
import com.voltget.android.core.Download
import com.voltget.android.core.Engine
import com.voltget.android.core.State
import com.voltget.android.core.Storage
import com.voltget.android.core.objects
import com.voltget.android.core.text
import com.voltget.android.work.Power
import kotlinx.coroutines.delay
import org.json.JSONArray
import org.json.JSONObject

/**
 * Properties (round 2.1, r21-05): all there is to know about one download, in sections that open and close. Every byte
 * and speeds with two decimals stand here; the list and the inspector use three figures (Q4). Beside the list on a wide
 * window, else a page of its own.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun DetailsScreen(id: Long, go: Go, bottom: Dp) {
    val context = LocalContext.current
    val all by Engine.downloads.collectAsStateWithLifecycle()
    val adapters by Engine.adapters.collectAsStateWithLifecycle()
    val queues by Engine.queues.collectAsStateWithLifecycle()
    val rest by Power.rest.collectAsStateWithLifecycle()
    var menu by remember { mutableStateOf(false) }
    var ask by remember { mutableStateOf<String?>(null) }
    var turn by remember(id) { mutableIntStateOf(0) }

    val d: Download = all[id] ?: run {
        LaunchedEffect(Unit) { if (Engine.status.value == Engine.Status.Ready) go.back() }
        return
    }
    val x = detailsOf(d, turn)
    val done = d.state == State.Completed

    Column(Modifier.fillMaxSize()) {
        PageHead(stringResource(R.string.properties), go::back) {
            Box {
                Act(Icons.More, stringResource(R.string.more), Modifier.testTag("details-more"), size = 20.dp) { menu = true }
                Menu(menu, { menu = false }) {
                    val item: @Composable (Int, () -> Unit) -> Unit = { label, act -> DropdownMenuItem({ Text(stringResource(label), Modifier.padding(vertical = 8.dp), style = type.bodyLarge) }, { menu = false; act() }) }
                    DropdownMenuItem({ Text(stringResource(actionOf(d).second), Modifier.padding(vertical = 8.dp), style = type.bodyLarge) }, { menu = false; go.primary(d) }, Modifier.testTag("detail-action"))
                    if (d.recording) item(R.string.stop_keep) { go.keepRecording(d) }
                    if (done) {
                        item(R.string.share) { Storage.share(context, d.path) }
                        item(R.string.save_copy) { go.saveCopy(d) }
                    }
                    item(R.string.open_folder) { go.openFolder(d) }
                    if (d.torrent == null || d.url.startsWith("magnet:")) item(R.string.copy_link) { go.copyLink(d) }
                    if (!done && !d.media && d.torrent == null) item(R.string.refresh_title) { go.refresh(d) }
                    if (!d.state.ended) {
                        item(R.string.limit) { ask = "limit" }
                        item(R.string.priority) { ask = "priority" }
                        if (queues.size > 1) item(R.string.move_to_queue) { ask = "queue" }
                        if (adapters.count { it.usable && it.kind != "loopback" } > 1) item(R.string.detail_networks) { ask = "networks" }
                    }
                    if (d.torrent != null) {
                        if (d.state.active) item(R.string.torrent_reannounce) { go.call("torrent_reannounce", "id" to d.id) }
                        item(R.string.torrent_recheck) { go.call("torrent_recheck", "id" to d.id) }
                    }
                    if (d.state.ended) item(R.string.download_again) { go.call("download_again", "id" to d.id) }
                    if (done) item(R.string.remove_from_list) { go.remove(d) }
                    item(if (done) R.string.delete_file else R.string.remove_from_list) { ask = "delete" }
                }
            }
        }
        Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(bottom = bottom + 24.dp).lineLength().testTag("properties")) {
            Column(Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, bottom = 10.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                SelectionContainer { Text(d.name.ifEmpty { d.url }, style = Type21.head.copy(textDirection = TextDirection.ContentOrLtr, textAlign = startOfScreen())) }
                // With large letters the state goes to a line of its own, whole.
                FlowRow {
                    val facts = listOfNotNull((d.total ?: d.done.takeIf { it > 0 })?.let { Format.size(context, it) }, d.fraction?.takeIf { !done }?.let { Format.percent(context, it) })
                    if (facts.isNotEmpty()) Text(facts.joinToString(" · ") + " · ", style = Type21.small, color = colors.onSurfaceVariant, maxLines = 1)
                    Text(if (needsPerson(d)) context.shortState(d) else context.stateText(d), Modifier.testTag("detail-state"), style = Type21.small, color = if (d.state == State.Failed) volt.error else colors.onSurfaceVariant)
                }
                // The engine's own words, for whoever wants to know more than the sentence says.
                if (d.state == State.Failed && d.error != null) Text(d.error.message, Modifier.padding(top = 2.dp), style = Type21.note.copy(textDirection = TextDirection.Ltr), color = volt.textTertiary)
            }
            // What only the person can settle has its way back here too; everything else is in the menu and the inspector.
            if (needsPerson(d)) Repair(d, go)
            if (d.hold != null) Column(Modifier.padding(start = 16.dp, end = 16.dp, bottom = 12.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(stringResource(R.string.insecure_explained), style = Type21.text, color = volt.warn)
                Btn(stringResource(R.string.insecure_allow), icon = Icons.Alert) { go.primary(d) }
            }
            // Its end is the person's to choose, and what stopping does is said beside it: a pause and a removal do something else.
            if (d.recording) Column(Modifier.padding(start = 16.dp, end = 16.dp, bottom = 12.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(stringResource(R.string.stop_keep_explained), style = Type21.text, color = colors.onSurfaceVariant)
                Btn(stringResource(R.string.stop_keep), Modifier.testTag("detail-stop-keep"), Icons.Stop) { go.keepRecording(d) }
            }
            val waits = d.state == State.Queued && d.waiting != null && d.hold == null
            if (waits || d.torrent?.phase == "seeding" || (rest != Power.Rest.None && d.underWay)) FlowRow(Modifier.padding(horizontal = 6.dp)) {
                if (rest != Power.Rest.None && d.underWay) Plain(stringResource(R.string.rest_anyway), color = volt.accentText) { Power.allow(context) }
                if (d.waiting == "credentials") Plain(stringResource(R.string.login_title), color = volt.accentText) { ask = "login" }
                if (d.waiting in setOf("queue_full", "queue_stopped", "global_limit", "scheduled")) Plain(stringResource(R.string.start_now), color = volt.accentText) { go.withStorage { go.call("start", "id" to d.id) } }
                if (d.torrent?.phase == "seeding") Plain(stringResource(R.string.seed_stop)) { go.call("torrent_stop_seeding", "id" to d.id) }
            }

            // Read before it is chosen: a composable call behind ?: is a group on one path only, and Compose then gives this
            // section the slots of the next one when the download ends (a crash, round rd3f).
            val completed = stringResource(R.string.state_completed)
            Section(R.string.section_transfer, if (done) completed else d.fraction?.let { Format.percent(context, it) }) { Transfer(d, x) }
            Section(R.string.section_checks, line = true) { Checks(d, x) }

            val nets = d.links.ifEmpty { x?.links.orEmpty() }.filter { it.bytes > 0 || it.bps > 0 }
            if (nets.isNotEmpty()) Section(R.string.detail_networks, stringResource(R.string.volt_boost).takeIf { nets.count { it.bytes > 0 } > 1 }, line = true) {
                for (l in nets) {
                    val kind = adapters.firstOrNull { it.id == l.id }?.kind
                    Fact(kind?.let { kindName(it) } ?: l.name, Format.size(context, l.bytes) + if (d.state.active) " · " + Format.exactRate(context, l.bps) else "", Format.bytes(context, l.bytes))
                }
            }

            if (d.torrent != null) {
                if (d.state.active) Section(R.string.kind_torrent, line = true) { TorrentParts(d) }
                else if (d.torrent.uploaded > 0) Section(R.string.kind_torrent, line = true) { Fact(stringResource(R.string.detail_uploaded), Format.size(context, d.torrent.uploaded)) }
            }
            if (x != null && x.files.size > 1) Section(R.string.add_files, Format.count(context, x.files.size), line = true) { Files(d, x, go) { turn++ } }

            Section(R.string.section_general, stringResource(Kind.of(d).label), line = true, opened = false) {
                Fact(stringResource(R.string.add_folder), Format.ltr(Storage.shown(d.path.substringBeforeLast('/'))))
                x?.contentType?.let { Fact(stringResource(R.string.detail_type), Format.ltr(it)) }
                if (queues.size > 1) queues.firstOrNull { it.id == d.queue }?.let { Fact(stringResource(R.string.queue), queueName(it)) }
                if (!d.state.ended) {
                    Fact(stringResource(R.string.priority), priorities().firstOrNull { it.first == d.priority }?.second ?: d.priority)
                    Fact(stringResource(R.string.limit), d.limitBps?.let { Format.rate(context, it) } ?: stringResource(R.string.limit_none))
                }
            }
            Section(R.string.detail_source, host(d.source ?: d.url).takeIf { it.isNotEmpty() }?.let(Format::ltr), line = true, opened = false) {
                Fact(stringResource(R.string.add_link), Format.ltr(d.url))
                d.source?.takeIf { it != d.url }?.let { Fact(stringResource(R.string.detail_source), Format.ltr(it)) }
            }
            if (d.createdAt > 0) Section(R.string.browser_history, stringResource(R.string.started_at, Format.clockOf(context, d.createdAt)), line = true, opened = false) {
                Fact(stringResource(R.string.detail_added), Format.date(context, d.createdAt))
                x?.completedAt?.takeIf { done }?.let { Fact(stringResource(R.string.state_completed), Format.date(context, it)) }
            }
        }
    }

    when (ask) {
        "delete" -> Ask(
            stringResource(if (done) R.string.delete_question else R.string.remove_from_list),
            stringResource(if (done) R.string.delete_explained else R.string.delete_unfinished, d.name),
            stringResource(if (done) R.string.delete_file else R.string.remove_from_list), danger = true, onDismiss = { ask = null },
        ) { go.call("remove", "id" to d.id, "deleteFile" to true) }
        "limit" -> LimitDialog(stringResource(R.string.limit), d.limitBps, { ask = null }) { go.call("set_limit", "id" to d.id, "bps" to it) }
        "priority" -> Choose(stringResource(R.string.priority), priorities(), d.priority, { ask = null }) { go.call("set_priority", "id" to d.id, "priority" to it) }
        "queue" -> Choose(stringResource(R.string.move_to_queue), queues.map { it.id to queueName(it) }, d.queue, { ask = null }) { go.call("set_download_queue", "id" to d.id, "queue" to it) }
        "networks" -> Choose(
            stringResource(R.string.detail_networks), listOf<Pair<Int?, String>>(null to stringResource(R.string.networks_all)) + adapters.filter { it.usable && it.kind != "loopback" }.map { it.id to kindName(it.kind) + " · " + it.name },
            -1, { ask = null },
        ) { one -> go.call("set_download_interfaces", "id" to d.id, "policy" to JSONObject().put("allowed", JSONArray(listOfNotNull(one))).put("exclude_metered", false)) }
        "login" -> LoginDialog({ ask = null }) { u, p -> go.login(d, u, p) }
    }
}

private const val MAX_FILES = 500

/** The bytes, whole; the speeds; whether a pause can go on. The 120 slices are the engine's own map of the file. */
@Composable
private fun Transfer(d: Download, x: Details?) {
    val context = LocalContext.current
    val done = d.state == State.Completed
    if (!done) BlockBar(d, Modifier.fillMaxWidth().padding(bottom = 7.dp), blocks = 120, height = 14.dp, width = null, ranges = true)
    val total = d.total
    if (done) Fact(stringResource(R.string.detail_size), Format.size(context, total ?: d.done), Format.bytes(context, total ?: d.done))
    else Fact(
        stringResource(R.string.prop_downloaded), total?.let { stringResource(R.string.size_of, Format.size(context, d.done), Format.size(context, it)) } ?: Format.size(context, d.done),
        total?.let { Format.bytesOf(context, d.done, it) } ?: Format.bytes(context, d.done),
    )
    val average = x?.let { averageOf(it, d) }
    val peak = x?.peakBps?.takeIf { it > 0 }
    // Read before they are chosen, as above.
    val top = peak?.let { Format.exactRate(context, it) }
    // The unit once where both have the same: "average 12.06 · peak 16.21 MB/s".
    val mean = average?.let { Format.exactRate(context, it) }?.let { r -> splitFigure(r).let { (figure, unit) -> if (top != null && unit == splitFigure(top).second) figure else r } }?.let { stringResource(R.string.prop_average, it) }
    val most = top?.let { stringResource(R.string.prop_peak, it) }
    val both = listOfNotNull(mean, most).joinToString(" · ").ifEmpty { null }
    if (d.state == State.Downloading) Fact(stringResource(R.string.speed), stringResource(R.string.prop_now, Format.exactRate(context, d.bps)), both, tag = "detail-speed")
    else if (both != null) Fact(stringResource(R.string.speed), both)
    // Asked of a server that answered.
    if (d.torrent == null && x != null && d.state != State.Queued && !done && (total != null || d.done > 0)) {
        Fact(stringResource(R.string.detail_resume), stringResource(if (x.rangeCapable) R.string.detail_resume_yes else R.string.detail_resume_no))
    }
    if (!done && total != null) (total - d.done).coerceAtLeast(0).let { Fact(stringResource(R.string.prop_remaining), Format.size(context, it), Format.bytes(context, it)) }
    if (d.state == State.Downloading) d.etaSecs?.let { Fact(stringResource(R.string.stat_left), Format.eta(context, it)) }
    if (d.state.active) {
        d.connections?.let { Fact(stringResource(R.string.detail_connections), Format.count(context, it)) }
        val parts = d.segmentsTotal
        if (parts != null && parts > 0) Fact(stringResource(R.string.prop_segments), stringResource(R.string.size_of, Format.count(context, (d.segmentsDone ?: 0).toInt()), Format.count(context, parts.toInt())))
    }
}

/**
 * Three states that are not the same thing (owner, Q5): the bytes are here; VoltGet's own comparisons held; the file has
 * the checksum that was named for it, which is shown only if there is one, and says who named it. Nothing is called
 * verified or safe, and a file that nothing was compared with is said to be just that.
 */
@Composable
private fun Checks(d: Download, x: Details?) {
    val context = LocalContext.current
    val done = d.state == State.Completed
    Check(
        if (d.done > 0) true else null,
        stringResource(R.string.prop_downloaded) + ": " + if (done) Format.size(context, d.total ?: d.done) else d.total?.let { stringResource(R.string.size_of, Format.size(context, d.done), Format.size(context, it)) } ?: Format.size(context, d.done),
        stringResource(if (done && x?.unconfirmed == null) R.string.check_bytes_all else R.string.check_bytes),
    )
    if (x == null) return
    if (done && x.unconfirmed != null) Check(false, stringResource(R.string.check_unconfirmed), Format.ltr(x.unconfirmed))
    if (!done) Check(null, stringResource(R.string.check_local), stringResource(R.string.check_pending))
    else when (val proof = proofOf(x)) {
        null -> {}
        Proof.OnePiece -> Check(null, stringResource(R.string.check_unverified), stringResource(R.string.check_size_only), icon = Icons.Info)
        Proof.Unrecorded -> Check(null, stringResource(R.string.check_unverified), stringResource(R.string.check_no_record), icon = Icons.Info)
        else -> Check(proof != Proof.Unproven, stringResource(R.string.check_local), stringResource(proofName(proof)) + if (proof == Proof.Version) ". " + stringResource(R.string.check_tag_note) else "")
    }
    sumOf(x)?.let { s ->
        Check(
            s.matched, sumName(context, s),
            stringResource(when (s.matched) { true -> R.string.check_yours_same; false -> R.string.check_yours_other; null -> if (done) R.string.check_no_record else R.string.check_pending }),
            Format.ltr(s.value), bad = s.matched == false, icon = Icons.Info.takeIf { s.matched == null && done },
        )
    }
    if (done) x.sha256?.let { Fact("SHA-256", Format.ltr(it)) }
}

/** [icon] instead of the clock where nothing is awaited any more. */
@Composable
private fun Check(held: Boolean?, title: String, note: String, sum: String? = null, bad: Boolean = false, icon: ImageVector? = null) = Row(Modifier.fillMaxWidth().padding(bottom = 10.dp).semantics(mergeDescendants = true) {}, horizontalArrangement = Arrangement.spacedBy(10.dp)) {
    Box(Modifier.width(22.dp).padding(top = 1.dp)) {
        Icon(
            icon ?: when (held) { true -> Icons.Check; false -> Icons.Alert; null -> Icons.Clock }, null, Modifier.size(17.dp),
            tint = when { bad -> volt.error; held == true -> volt.ok; held == false -> volt.warn; else -> colors.onSurfaceVariant },
        )
    }
    Column(verticalArrangement = Arrangement.spacedBy(3.dp)) {
        Text(title, style = r21(14.0, 19.0, 600))
        Text(note, style = r21(13.5, 19.0), color = if (bad) volt.error else colors.onSurfaceVariant)
        if (sum != null) SelectionContainer { Text(sum, style = Type21.note.copy(fontFamily = FontFamily.Monospace), color = colors.onSurfaceVariant) }
    }
}

/** The checks in a line, for the inspector. */
fun checksShort(context: Context, d: Download, x: Details): String? = when {
    d.state == State.Completed -> {
        val proof = proofOf(x)
        val sum = sumOf(x)?.takeIf { it.matched == true }
        listOfNotNull(
            context.getString(R.string.check_unconfirmed).takeIf { x.unconfirmed != null }, context.getString(R.string.check_unverified).takeIf { proof == Proof.OnePiece }, proof?.let { context.getString(proofName(it)) },
            sum?.let { when (it.giver) { Giver.You -> context.getString(R.string.check_yours_short); Giver.Site -> context.getString(R.string.check_site_short, it.algorithm); Giver.Unknown -> null } },
        ).joinToString(" · ").ifEmpty { null }
    }
    d.done == 0L -> null
    // What is true while it runs: the bytes are here, and what will be compared at the end.
    else -> listOfNotNull(
        context.getString(R.string.check_so_far), context.getString(R.string.check_local).replaceFirstChar { it.lowercase(context.resources.configuration.locales[0]) }.takeIf { x.consistency != null && x.consistency != "unverified" },
        sumOf(x)?.let { context.getString(R.string.check_sum_later, it.algorithm) },
    ).joinToString(" · ")
}

/** How the torrent is doing, and what its trackers say. Read while it is looked at. */
@Composable
private fun TorrentParts(d: Download) {
    val context = LocalContext.current
    var health by remember(d.id) { mutableStateOf<JSONObject?>(null) }
    var trackers by remember(d.id) { mutableStateOf<List<JSONObject>>(emptyList()) }
    LaunchedEffect(d.id) {
        while (true) {
            health = runCatching { Engine.call("torrent_health", "id" to d.id) as? JSONObject }.getOrNull()
            trackers = runCatching { (Engine.call("torrent_trackers", "id" to d.id) as? JSONArray).objects() }.getOrDefault(emptyList())
            delay(3000)
        }
    }
    d.torrent?.let { t ->
        Fact(stringResource(R.string.detail_peers), Format.count(context, t.peers))
        health?.let { h ->
            Fact(stringResource(R.string.torrent_seeds), Format.count(context, h.optInt("seeds_connected")))
            Fact(
                stringResource(R.string.torrent_health),
                stringResource(when (h.optString("verdict")) { "complete" -> R.string.state_completed; "available" -> R.string.health_available; "partial" -> R.string.health_partial; else -> R.string.health_stalled }),
            )
        }
        Fact(stringResource(R.string.detail_uploaded), Format.size(context, t.uploaded) + if (t.uploadBps > 0) " · " + Format.exactRate(context, t.uploadBps) else "")
    }
    if (trackers.isNotEmpty()) {
        Overline(stringResource(R.string.torrent_trackers), Modifier.padding(top = 12.dp, bottom = 2.dp))
        for (t in trackers.take(50)) {
            val state = stringResource(when (t.optString("state")) { "working" -> R.string.tracker_working; "failing" -> R.string.tracker_failing; "contacting" -> R.string.tracker_contacting; else -> R.string.tracker_not_yet })
            Column(Modifier.padding(vertical = 6.dp)) {
                Text(t.optString("url"), style = type.bodyMedium.copy(textDirection = TextDirection.Ltr), maxLines = 1, overflow = TextOverflow.Ellipsis)
                Text(listOfNotNull(state, t.text("message")?.take(120)).joinToString(" · "), style = type.bodySmall, color = if (t.optString("state") == "failing") volt.warn else colors.onSurfaceVariant)
            }
        }
    }
}

/** A torrent's files: which are taken, and which first. */
@Composable
private fun Files(d: Download, x: Details, go: Go, onChanged: () -> Unit) {
    val chosen = x.files.filter { it.selected }.map { it.index }.toSet()
    for (f in x.files.take(MAX_FILES)) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Box(Modifier.weight(1f)) {
                FileRow(f.path, f.length, f.selected) { on ->
                    val next = if (on) chosen + f.index else chosen - f.index
                    if (next.isNotEmpty()) go.call("torrent_files", "id" to d.id, "files" to JSONArray(next.sorted())) { onChanged() }
                }
            }
            // One tap, one step: normal, first, last. Every file's level is sent; the engine takes them whole.
            if (f.selected && d.state != State.Completed) {
                val (icon, said) = when (f.priority) {
                    "high", "max" -> Icons.Up to R.string.priority_high
                    "low" -> Icons.Lower to R.string.priority_low
                    else -> Icons.Level to R.string.priority_normal
                }
                Act(icon, stringResource(R.string.priority) + ": " + stringResource(said), tint = if (f.priority == "normal") colors.onSurfaceVariant else volt.accentText) {
                    val next = when (f.priority) { "high", "max" -> "low"; "low" -> "normal"; else -> "high" }
                    val levels = x.files.sortedBy { it.index }.map { if (it.index == f.index) next else if (it.selected) it.priority else "skip" }
                    go.call("torrent_file_priorities", "id" to d.id, "priorities" to JSONArray(levels)) { onChanged() }
                }
            }
        }
    }
}

/** Whose checksum it is, and of which kind. */
private fun sumName(context: Context, s: Sum) = when (s.giver) {
    Giver.You -> context.getString(R.string.check_yours)
    Giver.Site -> context.getString(R.string.check_site, s.algorithm)
    Giver.Unknown -> s.algorithm
}

private fun proofName(proof: Proof) = when (proof) {
    Proof.Checksum -> R.string.check_digest_verified
    Proof.ServerSum -> R.string.check_server_sum
    Proof.Version -> R.string.check_validator_consistent
    Proof.Samples -> R.string.check_sample_consistent
    Proof.OnePiece -> R.string.check_one_response
    Proof.Unproven, Proof.Unrecorded -> R.string.check_unverified
}

/** A part of a page that opens and closes; closed, [summary] still says the main thing. [line]: a hairline over it. */
@Composable
fun Section(label: Int, summary: String? = null, line: Boolean = false, opened: Boolean = true, content: @Composable ColumnScope.() -> Unit) {
    var open by rememberSaveable { mutableStateOf(opened) }
    if (line) HorizontalDivider(color = volt.subtle)
    Row(
        Modifier.fillMaxWidth().clickable(role = Role.Button) { open = !open }.heightIn(min = 48.dp).padding(start = 16.dp, end = 12.dp)
            .semantics { if (open) collapse { open = false; true } else expand { open = true; true } },
        horizontalArrangement = Arrangement.spacedBy(12.dp), verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(stringResource(label), Modifier.weight(1f).semantics { heading() }, style = Type21.name)
        if (summary != null) Text(summary, Modifier.widthIn(max = 200.dp), style = r21(13.0, 18.0, 500), color = colors.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis)
        Icon(if (open) Icons.Collapse else Icons.Expand, null, Modifier.size(18.dp))
    }
    if (open) Column(Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, bottom = 9.dp), content = content)
}

@Composable
internal fun Heading(label: Int) {
    HorizontalDivider(Modifier.padding(top = 16.dp), color = volt.subtle)
    Overline(stringResource(label), Modifier.padding(top = 14.dp, bottom = 4.dp))
}

/** A name and its value beside it, or under it where letters are large; [more] is the same said exactly. It can be copied. */
@Composable
internal fun Fact(name: String, value: String, more: String? = null, tag: String = "") = SelectionContainer { Kv(name, value, more, tag, column = 96.dp) }

@Composable
fun LoginDialog(onDismiss: () -> Unit, title: String = stringResource(R.string.login_title), onSave: (String, String) -> Unit) {
    var user by remember { mutableStateOf("") }
    var password by remember { mutableStateOf("") }
    AlertDialog(
        onDismiss,
        modifier = Modifier.ids(),
        containerColor = colors.surfaceContainerHigh,
        title = { Text(title, style = type.titleLarge) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Field(user, { user = it }, stringResource(R.string.add_user), "login-user")
                Field(password, { password = it }, stringResource(R.string.add_password), "login-password", secret = true)
            }
        },
        dismissButton = { Plain(stringResource(R.string.cancel), onClick = onDismiss) },
        confirmButton = { Plain(stringResource(R.string.save), Modifier.testTag("login-save"), enabled = user.isNotBlank(), color = volt.accentText) { onSave(user, password); onDismiss() } },
    )
}

/** A limit in KB/s, or none. */
@Composable
fun LimitDialog(title: String, bps: Long?, onDismiss: () -> Unit, onSave: (Long?) -> Unit) {
    var text by remember { mutableStateOf(bps?.let { (it / 1000).toString() } ?: "") }
    AlertDialog(
        onDismiss,
        modifier = Modifier.ids(),
        containerColor = colors.surfaceContainerHigh,
        title = { Text(title, style = type.titleLarge) },
        text = {
            Field(text, { t -> text = t.filter { it in '0'..'9' }.take(8) }, stringResource(R.string.limit_custom), "limit", keyboard = KeyboardOptions(keyboardType = KeyboardType.Number))
        },
        dismissButton = { Plain(stringResource(R.string.limit_none)) { onDismiss(); onSave(null) } },
        confirmButton = { Plain(stringResource(R.string.save), enabled = (text.toLongOrNull() ?: 0) > 0, color = volt.accentText) { onDismiss(); onSave(text.toLong() * 1000) } },
    )
}

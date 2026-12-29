// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings
import android.text.format.DateFormat
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.Orientation
import androidx.compose.foundation.gestures.draggable
import androidx.compose.foundation.gestures.rememberDraggableState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TimeInput
import androidx.compose.material3.TimeInputDefaults
import androidx.compose.material3.rememberTimePickerState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextDirection
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.zIndex
import androidx.lifecycle.compose.LifecycleResumeEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.voltget.android.R
import com.voltget.android.core.Download
import com.voltget.android.core.Engine
import com.voltget.android.core.MAIN_QUEUE
import com.voltget.android.core.Queue
import com.voltget.android.core.Rule
import com.voltget.android.work.Alarms
import java.text.DateFormatSymbols
import java.util.Calendar
import java.util.Locale
import org.json.JSONArray
import org.json.JSONObject

/** The main queue has no name of its own in the engine's record; the others are named by the person. */
@Composable
fun queueName(q: Queue) = if (q.id == MAIN_QUEUE) stringResource(R.string.queue_main) else q.name

/** Queues, and at what time each starts and stops: a page of its own from the list's menu, and a part of When and how. */
@Composable
fun QueuesScreen(go: Go, bottom: Dp) {
    val queues by Engine.queues.collectAsStateWithLifecycle()
    Column(Modifier.fillMaxSize()) {
        PageHead(stringResource(R.string.queues_title), go::back) { QueueMenu(queues.firstOrNull { it.id == go.queueShown } ?: queues.firstOrNull(), go) }
        Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(bottom = bottom + 24.dp).lineLength().testTag("queues")) { QueueParts(go) }
    }
}

/** One queue at a time (v10): which one, start or stop it, how many run at once, its order, and its times. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun QueueParts(go: Go) {
    val context = LocalContext.current
    val locale = LocalConfiguration.current.locales[0]
    val queues by Engine.queues.collectAsStateWithLifecycle()
    val rules by Engine.schedule.collectAsStateWithLifecycle()
    val q = queues.firstOrNull { it.id == go.queueShown } ?: queues.firstOrNull() ?: return
    var adding by remember { mutableStateOf(false) }
    /** The queues there were before the person made one: the new one is shown. */
    var before by remember { mutableStateOf<Set<Long>?>(null) }
    var choosing by remember { mutableStateOf(false) }
    var active by remember { mutableStateOf(false) }
    var editing by remember { mutableStateOf<Rule?>(null) }
    var newRule by remember { mutableStateOf<String?>(null) }
    var exact by remember { mutableStateOf(Alarms.exact(context)) }
    LifecycleResumeEffect(Unit) {
        exact = Alarms.exact(context)
        onPauseOrDispose { }
    }
    LaunchedEffect(queues) {
        before?.let { had -> queues.firstOrNull { it.id !in had }?.let { go.queueShown = it.id; before = null } }
    }
    Column(Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, top = 8.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        val shape = RoundedCornerShape(6.dp)
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(
                Modifier.weight(1f).clip(shape).background(volt.input).border(1.dp, colors.outline, shape).clickable(role = Role.DropdownList) { choosing = true }.testTag("queue-pick").heightIn(min = 44.dp).padding(horizontal = 12.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Text(queueName(q), Modifier.weight(1f), style = r21(15.0, 20.0), maxLines = 1, overflow = TextOverflow.Ellipsis)
                Icon(Icons.Expand, null, Modifier.size(18.dp))
            }
            Box(Modifier.size(44.dp).clip(shape).border(1.dp, colors.outline, shape).clickable(role = Role.Button) { adding = true }.testTag("queue-add"), contentAlignment = Alignment.Center) { Icon(Icons.Add, stringResource(R.string.queue_new), Modifier.size(20.dp)) }
        }
        // One under the other where a word of either does not fit into half the width.
        Halves(8.dp) {
            Btn(stringResource(if (q.running) R.string.queue_stop else R.string.queue_start), Modifier.testTag("queue-run-${q.id}"), if (q.running) Icons.PauseFilled else Icons.Play, yellow = !q.running) {
                if (q.running) go.call("stop_queue", "queue" to q.id) else go.withStorage { go.call("start_queue", "queue" to q.id) }
            }
            Btn(stringResource(R.string.queue_at_once, q.maxActive), Modifier.testTag("queue-at-once"), Icons.Layers) { active = true }
        }
    }
    Order(q, go)

    Row(Modifier.padding(start = 16.dp, end = 16.dp, top = 18.dp, bottom = 10.dp), horizontalArrangement = Arrangement.spacedBy(10.dp), verticalAlignment = Alignment.CenterVertically) {
        Icon(Icons.Calendar, null, Modifier.size(21.dp))
        Text(stringResource(R.string.schedule), Modifier.semantics { heading() }, style = r21(18.0, 24.0, 650, -.01))
    }
    val mine = rules.filter { it.queue == q.id }
    val start = mine.firstOrNull { it.action == "start_queue" }
    val stop = mine.firstOrNull { it.action == "stop_queue" }
    val unset = stringResource(R.string.off)
    Column(Modifier.padding(horizontal = 16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
            Pick(stringResource(R.string.word_start), start?.takeIf { it.enabled }?.let { clock(context, it.minute) } ?: unset, "rule-start", Modifier.weight(1f), whole = true) { if (start != null) editing = start else newRule = "start_queue" }
            Pick(stringResource(R.string.word_stop), stop?.takeIf { it.enabled }?.let { clock(context, it.minute) } ?: unset, "rule-stop", Modifier.weight(1f), whole = true) { if (stop != null) editing = stop else newRule = "stop_queue" }
        }
        val both = listOfNotNull(start, stop)
        val once = both.any { it.date != null }
        if (both.isNotEmpty()) Column {
            Text(stringResource(if (once) R.string.schedule_once else R.string.days), style = r21(12.5, 16.0, 600), color = colors.onSurfaceVariant)
            // The same days for both times; a day can be told apart by its whole name.
            if (!once) FlowRow(Modifier.offset(x = (-3).dp)) {
                val days = both.first().days
                dayNames(locale).forEachIndexed { i, day ->
                    val on = days.getOrElse(i) { true }
                    Box(
                        Modifier.size(42.dp, 48.dp).toggleable(on, interactionSource = null, indication = null, role = Role.Checkbox) { now ->
                            val next = days.mapIndexed { n, d -> if (n == i) now else d }
                            if (next.any { it }) for (x in both) go.call("update_schedule_rule", "rule_id" to x.id, "rule" to input(x.queue, x.action, next, x.minute, x.enabled, false))
                        }.semantics { contentDescription = day }, contentAlignment = Alignment.Center,
                    ) {
                        Box(Modifier.size(36.dp, 34.dp).background(if (on) colors.onSurface else Color.Transparent, RoundedCornerShape(4.dp)).border(1.dp, if (on) colors.onSurface else colors.outline, RoundedCornerShape(4.dp)), contentAlignment = Alignment.Center) {
                            Text(letterOf(locale, i), Modifier.clearAndSetSemantics {}, style = r21(13.0, 18.0, 700), color = if (on) colors.background else colors.onSurfaceVariant)
                        }
                    }
                }
            }
        }
        if (!exact) Row(Modifier.fillMaxWidth().border(1.dp, colors.outlineVariant, RoundedCornerShape(6.dp)).clickable(role = Role.Button) { askExact(context) }.padding(12.dp), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
            Icon(Icons.Clock, null, Modifier.size(16.dp), tint = colors.onSurfaceVariant)
            Text(
                buildAnnotatedString {
                    append(stringResource(R.string.schedule_inexact) + " ")
                    withStyle(SpanStyle(color = volt.accentText, fontWeight = FontWeight(700))) { append(stringResource(R.string.schedule_allow)) }
                },
                style = r21(13.0, 19.0), color = colors.onSurfaceVariant,
            )
        }
    }
    // Every time that is set, of every queue: a queue may have more than two.
    if (rules.isNotEmpty()) SectionTitle(stringResource(R.string.schedule_all))
    for (x in rules) RuleRow(x, queues, go) { editing = x }
    Plain(stringResource(R.string.schedule_add), Modifier.padding(horizontal = 6.dp).testTag("rule-add"), color = volt.accentText) { newRule = "start_queue" }

    if (adding) NameDialog(stringResource(R.string.queue_new), "", { adding = false }) { before = queues.map { o -> o.id }.toSet(); go.call("create_queue", "name" to it, "maxActive" to 1) }
    if (choosing) Choose(stringResource(R.string.queue), queues.map { it.id to queueName(it) }, q.id, { choosing = false }) { go.queueShown = it }
    if (active) AtOnce(q, go) { active = false }
    newRule?.let { RuleDialog(null, queues, go, it, q.id) { newRule = null } }
    editing?.let { RuleDialog(it, queues, go) { editing = null } }
}

@Composable
private fun AtOnce(q: Queue, go: Go, onDismiss: () -> Unit) {
    val context = LocalContext.current
    Choose(stringResource(R.string.set_at_once), listOf(1, 2, 3, 5, 8, 12).map { it to Format.count(context, it) }, q.maxActive, onDismiss) { go.call("set_queue_max_active", "queue" to q.id, "maxActive" to it) }
}

/** What waits in the queue, in its order. It is drawn by the handle; the row's menu does the same for who cannot draw. */
@Composable
private fun Order(q: Queue, go: Go) {
    val context = LocalContext.current
    val all by Engine.downloads.collectAsStateWithLifecycle()
    val list = q.order.mapNotNull(all::get).filter { !it.state.ended }.take(100)
    if (list.isEmpty()) return Text(stringResource(R.string.queue_empty), Modifier.padding(start = 16.dp, end = 16.dp, top = 14.dp), style = r21(13.0, 19.0), color = colors.onSurfaceVariant)
    var held by remember { mutableStateOf<Long?>(null) }
    var by by remember { mutableFloatStateOf(0f) }
    val tall = with(LocalDensity.current) { 56.dp.toPx() }
    // To the place of the one that is there now, in the engine's own order.
    fun move(d: Download, to: Int) { list.getOrNull(to)?.let { other -> go.call("move_download", "id" to d.id, "index" to q.order.indexOf(other.id)) } }
    Column(Modifier.padding(top = 8.dp)) {
        list.forEachIndexed { i, d ->
            key(d.id) {
                var menu by remember { mutableStateOf(false) }
                Column(Modifier.zIndex(if (held == d.id) 1f else 0f).graphicsLayer { translationY = if (held == d.id) by else 0f }.background(if (held == d.id) volt.selected else colors.background).padding(start = 16.dp).testTag("order-${d.id}")) {
                    Row(Modifier.fillMaxWidth().height(55.dp), verticalAlignment = Alignment.CenterVertically) {
                        Box(
                            Modifier.size(28.dp, 48.dp).offset(x = (-5).dp).draggable(
                                rememberDraggableState { by += it }, Orientation.Vertical, startDragImmediately = true, onDragStarted = { held = d.id; by = 0f },
                                onDragStopped = {
                                    val to = (i + Math.round(by / tall)).coerceIn(list.indices)
                                    held = null
                                    by = 0f
                                    if (to != i) move(d, to)
                                },
                            ),
                            contentAlignment = Alignment.Center,
                        ) { Icon(Icons.Grip, null, Modifier.size(18.dp), tint = volt.textTertiary) }
                        Box(Modifier.size(30.dp, 28.dp).border(1.dp, colors.outline, RoundedCornerShape(4.dp)), contentAlignment = Alignment.Center) { Text(Format.count(context, i + 1), style = r21(13.0, 18.0, 600), color = colors.onSurfaceVariant) }
                        Column(Modifier.weight(1f).padding(start = 10.dp)) {
                            Text(d.name.ifEmpty { d.url }, style = Type21.name.copy(textDirection = TextDirection.Content, textAlign = startOfScreen()), maxLines = 1, overflow = TextOverflow.MiddleEllipsis)
                            Text(listOfNotNull(d.total?.let { Format.size(context, it) }, stringResource(when (d.priority) { "high" -> R.string.priority_high; "low" -> R.string.priority_low; else -> R.string.priority_normal })).joinToString(" · "), style = r21(12.0, 16.0), color = colors.onSurfaceVariant, maxLines = 1)
                        }
                        Box {
                            Act(Icons.More, stringResource(R.string.more), Modifier.testTag("order-more-${d.id}"), size = 18.dp) { menu = true }
                            Menu(menu, { menu = false }) {
                                val item: @Composable (Int, Boolean, () -> Unit) -> Unit = { label, can, act -> DropdownMenuItem({ Text(stringResource(label), style = r21(15.0, 20.0)) }, { menu = false; act() }, enabled = can) }
                                item(R.string.move_up, i > 0) { move(d, i - 1) }
                                item(R.string.move_down, i < list.lastIndex) { move(d, i + 1) }
                                HorizontalDivider(color = volt.subtle)
                                item(R.string.priority_high, d.priority != "high") { go.call("set_priority", "id" to d.id, "priority" to "high") }
                                item(R.string.priority_normal, d.priority != "normal") { go.call("set_priority", "id" to d.id, "priority" to "normal") }
                                item(R.string.priority_low, d.priority != "low") { go.call("set_priority", "id" to d.id, "priority" to "low") }
                                HorizontalDivider(color = volt.subtle)
                                item(R.string.properties, true) { go.details(d.id) }
                            }
                        }
                    }
                    HorizontalDivider(Modifier.padding(end = 16.dp), color = volt.subtle)
                }
            }
        }
    }
}

private fun askExact(context: Context) {
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) runCatching { context.startActivity(Intent(Settings.ACTION_REQUEST_SCHEDULE_EXACT_ALARM, Uri.fromParts("package", context.packageName, null))) }
}

/** What else a queue has: how many at once, its speed limit, its name, and its end. The main queue keeps its name and stays. */
@Composable
fun QueueMenu(q: Queue?, go: Go) {
    if (q == null) return
    var menu by remember { mutableStateOf(false) }
    var ask by remember { mutableStateOf<String?>(null) }
    Box {
        Act(Icons.More, stringResource(R.string.more), Modifier.testTag("queue-more-${q.id}"), size = 20.dp) { menu = true }
        Menu(menu, { menu = false }) {
            val item: @Composable (Int, () -> Unit) -> Unit = { label, act -> DropdownMenuItem({ Text(stringResource(label), Modifier.padding(vertical = 8.dp), style = r21(15.0, 20.0)) }, { menu = false; act() }) }
            item(R.string.set_at_once) { ask = "active" }
            item(R.string.limit) { ask = "limit" }
            if (q.id != MAIN_QUEUE) {
                item(R.string.rename) { ask = "name" }
                item(R.string.delete) { ask = "delete" }
            }
        }
    }
    when (ask) {
        "active" -> AtOnce(q, go) { ask = null }
        "limit" -> LimitDialog(stringResource(R.string.limit), q.limitBps, { ask = null }) { go.call("set_queue_limit", "queue" to q.id, "bps" to it) }
        "name" -> NameDialog(stringResource(R.string.rename), q.name, { ask = null }) { go.call("rename_queue", "queue" to q.id, "name" to it) }
        "delete" -> Ask(stringResource(R.string.queue_delete_question), stringResource(R.string.queue_delete_explained), stringResource(R.string.delete), danger = true, onDismiss = { ask = null }) { go.queueShown = MAIN_QUEUE; go.call("delete_queue", "queue" to q.id) }
    }
}

/** Monday first, as the engine counts them, in the person's language. */
private fun dayNames(locale: Locale): List<String> = DateFormatSymbols(locale).shortWeekdays.let { d -> listOf(Calendar.MONDAY, Calendar.TUESDAY, Calendar.WEDNESDAY, Calendar.THURSDAY, Calendar.FRIDAY, Calendar.SATURDAY, Calendar.SUNDAY).map { d[it] } }

/** The day's one letter, as calendars write it. */
private fun letterOf(locale: Locale, day: Int): String {
    val c = Calendar.getInstance(locale).apply { set(2026, Calendar.JUNE, 1 + day) }
    return android.icu.text.SimpleDateFormat("ccccc", locale).format(c.time)
}

internal fun clock(context: Context, minute: Int): String {
    val c = Calendar.getInstance().apply { set(Calendar.HOUR_OF_DAY, minute / 60); set(Calendar.MINUTE, minute % 60) }
    return DateFormat.getTimeFormat(context).format(c.time)
}

/** The day [minute] comes next: today, or tomorrow when it has passed. The engine takes the date as `2026-12-31`. */
private fun nextDate(minute: Int): String {
    val now = Calendar.getInstance()
    if (now.get(Calendar.HOUR_OF_DAY) * 60 + now.get(Calendar.MINUTE) >= minute) now.add(Calendar.DAY_OF_YEAR, 1)
    return String.format(Locale.ROOT, "%04d-%02d-%02d", now.get(Calendar.YEAR), now.get(Calendar.MONTH) + 1, now.get(Calendar.DAY_OF_MONTH))
}

private fun input(queue: Long, action: String, days: List<Boolean>, minute: Int, enabled: Boolean, once: Boolean) = JSONObject()
    .put("queue", queue).put("action", action).put("days", JSONArray(days)).put("minute", minute).put("enabled", enabled)
    .put("date", if (once) nextDate(minute) else JSONObject.NULL)

@Composable
private fun RuleRow(r: Rule, queues: List<Queue>, go: Go, onEdit: () -> Unit) {
    val context = LocalContext.current
    val locale = LocalConfiguration.current.locales[0]
    val queue = queues.firstOrNull { it.id == r.queue }
    val action = stringResource(actionName(r.action))
    val on = stringResource(R.string.schedule_on, clock(context, r.minute))
    Row(Modifier.fillMaxWidth().clickable(onClick = onEdit).testTag("rule-${r.id}").heightIn(min = 64.dp).padding(start = 16.dp, end = 16.dp, top = 8.dp, bottom = 8.dp), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f).padding(end = 12.dp)) {
            Text(clock(context, r.minute) + " · " + action, style = type.bodyLarge)
            val days = when {
                r.date != null -> stringResource(R.string.schedule_once)
                r.days.all { it } -> stringResource(R.string.schedule_every_day)
                else -> dayNames(locale).filterIndexed { i, _ -> r.days[i] }.joinToString(" ")
            }
            Text(listOfNotNull(days, queue?.let { queueName(it) }?.takeIf { queues.size > 1 }).joinToString(" · "), style = type.bodySmall, color = colors.onSurfaceVariant)
        }
        Box(
            Modifier.size(48.dp).toggleable(r.enabled, interactionSource = null, indication = null, role = Role.Switch) { go.call("update_schedule_rule", "rule_id" to r.id, "rule" to input(r.queue, r.action, r.days, r.minute, it, r.date != null)) }.semantics { contentDescription = on },
            contentAlignment = Alignment.Center,
        ) { Toggle(r.enabled) }
    }
}

private fun actionName(action: String) = when (action) {
    "start_queue" -> R.string.queue_start
    "stop_queue" -> R.string.queue_stop
    "pause_queue" -> R.string.pause_all
    else -> R.string.resume_all
}

@OptIn(ExperimentalMaterial3Api::class, ExperimentalLayoutApi::class)
@Composable
private fun RuleDialog(was: Rule?, queues: List<Queue>, go: Go, does: String = "start_queue", of: Long = MAIN_QUEUE, onDismiss: () -> Unit) {
    val context = LocalContext.current
    val locale = LocalConfiguration.current.locales[0]
    val time = rememberTimePickerState((was?.minute ?: 60) / 60, (was?.minute ?: 60) % 60, DateFormat.is24HourFormat(context))
    var queue by remember { mutableStateOf(was?.queue ?: of) }
    var action by remember { mutableStateOf(was?.action ?: does) }
    var days by remember { mutableStateOf(was?.days?.takeIf { d -> d.any { it } } ?: List(7) { true }) }
    var once by remember { mutableStateOf(was?.date != null) }
    AlertDialog(
        onDismiss,
        modifier = Modifier.ids(),
        containerColor = volt.raised,
        title = { Text(stringResource(if (was == null) R.string.schedule_add else R.string.schedule), style = type.titleLarge) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) { for (a in listOf("start_queue", "stop_queue")) Chip(stringResource(actionName(a)), action == a) { action = a } }
                TimeInput(
                    time,
                    colors = TimeInputDefaults.colors(
                        periodSelectorSelectedContainerColor = colors.primary, periodSelectorSelectedContentColor = colors.onPrimary, periodSelectorContentColor = colors.onSurface,
                    ),
                )
                if (!once) {
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                        dayNames(locale).forEachIndexed { i, name -> Chip(name, days[i]) { days = days.mapIndexed { n, d -> if (n == i) !d else d } } }
                    }
                }
                SwitchRow(stringResource(R.string.schedule_once), null, once, "rule-once", inset = 0.dp) { once = it }
                if (queues.size > 1) FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) { for (q in queues) Chip(queueName(q), queue == q.id) { queue = q.id } }
            }
        },
        dismissButton = {
            Row {
                if (was != null) Plain(stringResource(R.string.delete), color = volt.error) { onDismiss(); go.call("remove_schedule_rule", "rule_id" to was.id) }
                Plain(stringResource(R.string.cancel), onClick = onDismiss)
            }
        },
        confirmButton = {
            Plain(stringResource(R.string.save), Modifier.testTag("rule-save"), enabled = once || days.any { it }, color = volt.accentText) {
                onDismiss()
                val rule = input(queue, action, days, time.hour * 60 + time.minute, true, once)
                if (was == null) go.call("add_schedule_rule", "rule" to rule) else go.call("update_schedule_rule", "rule_id" to was.id, "rule" to rule)
            }
        },
    )
}

@Composable
fun NameDialog(title: String, was: String, onDismiss: () -> Unit, onSave: (String) -> Unit) {
    var name by remember { mutableStateOf(was) }
    AlertDialog(
        onDismiss, modifier = Modifier.ids(), containerColor = volt.raised,
        title = { Text(title, style = type.titleLarge) },
        text = { Field(name, { name = it.take(64) }, stringResource(R.string.queue_name), "name") },
        dismissButton = { Plain(stringResource(R.string.cancel), onClick = onDismiss) },
        confirmButton = { Plain(stringResource(R.string.save), Modifier.testTag("name-save"), enabled = name.isNotBlank(), color = volt.accentText) { onDismiss(); onSave(name.trim()) } },
    )
}

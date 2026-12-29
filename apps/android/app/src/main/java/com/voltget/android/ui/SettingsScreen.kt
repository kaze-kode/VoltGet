// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.Settings as SystemSettings
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.SegmentedButton
import androidx.compose.material3.SegmentedButtonDefaults
import androidx.compose.material3.SingleChoiceSegmentedButtonRow
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.intl.LocaleList
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextDirection
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.voltget.android.BuildConfig
import com.voltget.android.R
import com.voltget.android.core.Engine
import com.voltget.android.core.EngineException
import com.voltget.android.core.Prefs
import com.voltget.android.core.Proxy
import com.voltget.android.core.Quota
import com.voltget.android.core.Settings
import com.voltget.android.core.Storage
import com.voltget.android.core.Update
import com.voltget.android.share.Rules
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject

/** The time of day a schedule rule names, as this phone writes it. */
@Composable
private fun rulesInWords(): String {
    val context = LocalContext.current
    val s by Engine.settings.collectAsStateWithLifecycle()
    val rules by Engine.schedule.collectAsStateWithLifecycle()
    val queues by Engine.queues.collectAsStateWithLifecycle()
    val prefs = remember { Prefs.of(context) }
    val changed by prefs.changes.collectAsStateWithLifecycle()
    val both = remember(changed) { prefs.bothNetworks }
    val next = rules.filter { it.enabled && it.action == "start_queue" }.minByOrNull { it.nextRun ?: Long.MAX_VALUE }
    val queue = next?.let { n -> queues.firstOrNull { it.id == n.queue } }
    val none = stringResource(R.string.limit_none).replaceFirstChar { it.lowercase(LocalConfiguration.current.locales[0]) }
    return listOfNotNull(
        stringResource(if (both) R.string.nets_both else if (s.excludeMetered) R.string.set_wifi_only else R.string.nets_one),
        s.limitBps?.let { Format.rate(context, it) } ?: none,
        queue?.let { queueName(it) + " " + clock(context, next.minute) },
        s.maxActive?.let { stringResource(R.string.n_at_once, Format.count(context, it)) },
    ).joinToString(" · ")
}

/** Both networks in one download, or one at a time: the same switch in Settings and in When and how. */
private fun useBoth(on: Boolean, prefs: Prefs, go: Go) {
    prefs.bothNetworks = on
    Engine.networksChanged()
    go.call("set_metered", "policy" to if (on) "always" else "ask") { if (on) policy(false) }
}

/**
 * When and how (v10, v11): the one place for when and over what downloads run. Schedule: the queues, their order and
 * their times. Network: what is connected now, the rules for it, and the mobile data allowance, which also has a part of
 * its own with everything about it.
 */
@Composable
fun WhenScreen(go: Go, bottom: Dp) {
    var part by rememberSaveable { mutableIntStateOf(1) }
    val queues by Engine.queues.collectAsStateWithLifecycle()
    Column(Modifier.fillMaxSize()) {
        PageHead(stringResource(R.string.nav_when)) { if (part == 0) QueueMenu(queues.firstOrNull { it.id == go.queueShown } ?: queues.firstOrNull(), go) }
        Row(Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()).padding(start = 16.dp, end = 16.dp, top = 8.dp), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            Chip(stringResource(R.string.schedule), part == 0) { part = 0 }
            Chip(stringResource(R.string.set_network), part == 1) { part = 1 }
            Chip(stringResource(R.string.allowance), part == 2) { part = 2 }
        }
        Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(bottom = bottom + 24.dp).lineLength().testTag("settings")) {
            when (part) {
                0 -> QueueParts(go)
                1 -> { NetworkRules(go); Allowance(go, whole = false) }
                else -> Allowance(go, whole = true)
            }
        }
    }
}

@Composable
private fun NetworkRules(go: Go) {
    val context = LocalContext.current
    val s by Engine.settings.collectAsStateWithLifecycle()
    val adapters by Engine.adapters.collectAsStateWithLifecycle()
    val all by Engine.downloads.collectAsStateWithLifecycle()
    val prefs = remember { Prefs.of(context) }
    val changed by prefs.changes.collectAsStateWithLifecycle()
    val both = remember(changed) { prefs.bothNetworks }
    var limiting by remember { mutableStateOf(false) }
    SectionTitle(stringResource(R.string.networks_now))
    val usable = adapters.filter { it.usable && it.kind != "loopback" }
    val used = all.values.flatMap { it.links }.filter { it.bps > 0 }.map { it.id }.toSet()
    if (usable.isEmpty()) Text(stringResource(R.string.no_network), Modifier.padding(horizontal = 16.dp, vertical = 8.dp), style = r21(14.0, 19.0), color = colors.onSurfaceVariant)
    for (a in usable) Column(Modifier.padding(horizontal = 16.dp).semantics(mergeDescendants = true) {}) {
        Row(Modifier.fillMaxWidth().heightIn(min = 34.dp), horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
            Icon(when (a.kind) { "wifi" -> Icons.Wifi; "mobile" -> Icons.Signal; "vpn", "tunnel" -> Icons.Shield; else -> Icons.Nodes }, null, Modifier.size(17.dp), tint = colors.onSurfaceVariant)
            Text(kindName(a.kind) + if (a.metered && a.kind != "mobile") " · " + stringResource(R.string.net_metered) else "", Modifier.weight(1f), style = r21(14.0, 19.0), color = colors.onSurfaceVariant)
            // Said from the running downloads' own connections, not from what is allowed.
            Text(stringResource(if (a.id !in used) R.string.net_unused else if (used.size > 1) R.string.net_used_together else R.string.net_used), style = r21(14.0, 19.0), color = if (a.id in used) volt.ok else volt.textTertiary)
        }
    }
    SectionTitle(stringResource(R.string.rules))
    Rule21(stringResource(R.string.set_both), stringResource(R.string.set_both_explained), both, "set-both") { useBoth(it, prefs, go) }
    Rule21(stringResource(R.string.set_wifi_only), stringResource(R.string.set_wifi_only_explained), s.excludeMetered, "set-wifi-only") { on ->
        if (on) prefs.bothNetworks = false
        Engine.networksChanged()
        go.call("set_metered", "policy" to if (on) "never" else "ask") { policy(on) }
    }
    Rule21(stringResource(R.string.set_charging), null, remember(changed) { prefs.onlyCharging }, "set-charging") { prefs.onlyCharging = it }
    Rule21(stringResource(R.string.set_not_low), null, remember(changed) { prefs.notWhenLow }, "set-not-low") { prefs.notWhenLow = it }
    Column(Modifier.clickable(role = Role.Button) { limiting = true }.testTag("set-limit").padding(horizontal = 16.dp)) {
        Row(Modifier.fillMaxWidth().heightIn(min = 48.dp), verticalAlignment = Alignment.CenterVertically) {
            Text(stringResource(R.string.limit), Modifier.weight(1f).padding(end = 12.dp), style = r21(15.0, 20.0))
            Text(s.limitBps?.let { Format.rate(context, it) } ?: stringResource(R.string.limit_none), style = r21(15.0, 20.0, 700))
        }
        HorizontalDivider(color = volt.subtle)
    }
    if (limiting) LimitDialog(stringResource(R.string.limit), s.limitBps, { limiting = false }) { go.call("set_global_limit", "bps" to it) }
}

/** A rule with its switch, a hairline under it (v11). */
@Composable
private fun Rule21(title: String, explained: String?, on: Boolean, tag: String, onChange: (Boolean) -> Unit) = Column(Modifier.toggleable(on, role = Role.Switch, onValueChange = onChange).testTag(tag).padding(horizontal = 16.dp)) {
    Row(Modifier.fillMaxWidth().heightIn(min = 48.dp).padding(vertical = 8.dp), horizontalArrangement = Arrangement.spacedBy(14.dp), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text(title, style = r21(15.0, 21.0))
            if (explained != null) Text(explained, style = r21(12.0, 17.0), color = colors.onSurfaceVariant)
        }
        Toggle(on)
    }
    HorizontalDivider(color = volt.subtle)
}

/** The mobile data allowance: what is used in large letters, of how much, with the mark where VoltGet warns. */
@Composable
private fun Allowance(go: Go, whole: Boolean) {
    val context = LocalContext.current
    var turn by remember { mutableIntStateOf(0) }
    var asking by remember { mutableStateOf(false) }
    val quota by produceState<Quota?>(null, turn) { Engine.ready(); value = allowance() }
    val q = quota
    Column(Modifier.fillMaxWidth().clickable(role = Role.Button) { asking = true }.testTag("set-allowance").padding(start = 16.dp, end = 16.dp, top = 18.dp, bottom = 12.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Overline(stringResource(R.string.set_allowance), Modifier.weight(1f))
            if (q != null) Text(stringResource(R.string.allowance_resets, Format.date(context, q.resetsAt)), style = r21(12.0, 16.0), color = colors.onSurfaceVariant)
        }
        Row(Modifier.padding(top = 6.dp)) {
            Text(if (q != null) Format.size(context, q.used) else stringResource(R.string.limit_none), Modifier.alignByBaseline().weight(1f), style = r21(20.0, 26.0, 650, -.02))
            if (q != null) Text(stringResource(when (q.period) { "daily" -> R.string.allowance_of_day; "weekly" -> R.string.allowance_of_week; else -> R.string.allowance_of_month }, Format.size(context, q.limit)), Modifier.alignByBaseline(), style = r21(13.0, 18.0), color = colors.onSurfaceVariant)
        }
        if (q != null) AllowanceBlocks(q)
        val warns = q?.warnPercent
        Text(
            (if (warns != null) stringResource(R.string.allowance_warns, Format.percent(context, warns / 100f)) else stringResource(R.string.allowance_explained)) + " " + stringResource(R.string.allowance_own_count),
            Modifier.padding(top = 6.dp), style = r21(12.0, 17.0), color = colors.onSurfaceVariant,
        )
    }
    if (whole) Column(Modifier.padding(horizontal = 16.dp), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        if (q != null) Text(stringResource(R.string.allowance_explained), style = r21(13.0, 19.0), color = colors.onSurfaceVariant)
        Btn(stringResource(R.string.allowance_change), Modifier.testTag("allowance-change"), Icons.Signal) { asking = true }
    }
    if (asking) AllowanceDialog(q, go, { asking = false }) { turn++ }
}

/** Thirty blocks, and an orange mark where VoltGet warns. */
@Composable
private fun AllowanceBlocks(q: Quota) {
    val v = volt
    val used = if (q.limit > 0) (q.used.toFloat() / q.limit).coerceIn(0f, 1f) else 0f
    val rtl = LocalLayoutDirection.current == LayoutDirection.Rtl
    Canvas(Modifier.fillMaxWidth().padding(top = 4.dp).height(18.dp)) {
        val gap = 2.dp.toPx()
        val w = (size.width - gap * 29) / 30
        val color = if (q.exhausted) v.errorMark else if (q.warning) v.warnMark else v.held
        for (i in 0 until 30) {
            val x = i * (w + gap)
            drawRoundRect(if (i < Math.ceil(used * 30.0)) color else v.track, Offset(if (rtl) size.width - x - w else x, 3.dp.toPx()), Size(w, 12.dp.toPx()), CornerRadius(1.5.dp.toPx()))
        }
        q.warnPercent?.let { p ->
            val x = size.width * p / 100f
            drawRect(v.warnMark, Offset((if (rtl) size.width - x else x) - 1.dp.toPx(), 0f), Size(2.dp.toPx(), size.height))
        }
    }
}

/**
 * Settings (r21-09): When and how first, with its rules in words, then the settings in groups. Every row says what it is
 * set to, so that nothing has to be opened to be read. What the approved drawing has no row for stands in a last group.
 */
@Composable
fun SettingsScreen(go: Go, bottom: Dp) {
    val context = LocalContext.current
    val s by Engine.settings.collectAsStateWithLifecycle()
    val defaultDir by Engine.defaultDir.collectAsStateWithLifecycle()
    val prefs = remember { Prefs.of(context) }
    val changed by prefs.changes.collectAsStateWithLifecycle()
    var ask by remember { mutableStateOf<String?>(null) }
    val none = stringResource(R.string.limit_none)
    val on = stringResource(R.string.on)
    val off = stringResource(R.string.off)
    val themes = listOf("system" to stringResource(R.string.theme_system), "light" to stringResource(R.string.theme_light), "dark" to stringResource(R.string.theme_dark))

    Column(Modifier.fillMaxSize()) {
        PageHead(stringResource(R.string.nav_settings))
        Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(bottom = bottom + 24.dp).lineLength().testTag("settings")) {
            Row(
                Modifier.fillMaxWidth().background(volt.selected).clickable(role = Role.Button) { go.whenAndHow() }.testTag("set-when").heightIn(min = 56.dp).padding(start = 16.dp, end = 14.dp, top = 6.dp, bottom = 6.dp),
                horizontalArrangement = Arrangement.spacedBy(14.dp), verticalAlignment = Alignment.CenterVertically,
            ) {
                Icon(Icons.Settings, null, Modifier.size(22.dp), tint = colors.onSurfaceVariant)
                Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(1.dp)) {
                    Text(stringResource(R.string.nav_when), style = Type21.setting)
                    Text(rulesInWords(), style = Type21.small, color = colors.onSurfaceVariant)
                }
                Icon(Icons.Chevron, null, Modifier.size(18.dp))
            }
            Spacer(Modifier.height(4.dp))

            SectionTitle(stringResource(R.string.set_downloads))
            ValueRow(stringResource(R.string.add_folder), Format.ltr(Storage.shown(s.downloadDir ?: defaultDir)), "set-folder", Icons.Folder) { ask = "folder" }
            ValueRow(stringResource(R.string.set_category), if (s.categoryFolders) stringResource(R.string.by_type) else off, "set-category", Icons.FolderTree) { ask = "category" }
            ValueRow(stringResource(R.string.set_at_once), s.maxActive?.let { Format.count(context, it) } ?: none, "set-at-once", Icons.Layers) { ask = "active" }

            SectionTitle(stringResource(R.string.volt_boost))
            SwitchRow(stringResource(R.string.set_both), stringResource(R.string.set_both_faster), remember(changed) { prefs.bothNetworks }, "set-both", icon = Icons.Bolt) { useBoth(it, prefs, go) }

            SectionTitle(stringResource(R.string.set_network))
            ValueRow(
                stringResource(R.string.set_connections),
                if (s.singleConnection) stringResource(R.string.set_connections_one) else s.maxConnections?.let { stringResource(R.string.set_connections_max, it) } ?: stringResource(R.string.auto),
                "set-connections", Icons.Nodes,
            ) { ask = "connections" }
            ValueRow(stringResource(R.string.set_proxy), s.proxy?.let { Format.ltr("${it.host}:${it.port}") } ?: stringResource(R.string.set_proxy_none), "set-proxy", Icons.Server) { ask = "proxy" }
            ValueRow(stringResource(R.string.set_retry), if (s.retry) on else off, "set-retry", Icons.Retry) { ask = "retry" }

            SectionTitle(stringResource(R.string.set_app))
            ValueRow(stringResource(R.string.nav_browser), stringResource(if (remember(changed) { prefs.blockAds }) R.string.ads_on else R.string.ads_off), "set-browser", Icons.Browser) { go.open("browser") }
            ValueRow(stringResource(R.string.set_notifications), stringResource(R.string.set_notifications_what), "set-notifications", Icons.Bell) {
                runCatching { context.startActivity(Intent(SystemSettings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(SystemSettings.EXTRA_APP_PACKAGE, context.packageName)) }
            }
            ValueRow(stringResource(R.string.set_theme), stringResource(when (remember(changed) { prefs.theme }) { "light" -> R.string.theme_light; "dark" -> R.string.theme_dark; else -> R.string.theme_system }), "set-theme", Icons.Theme) { ask = "theme" }
            // Before Android 13 an app follows the system's language.
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
                val locale = LocalConfiguration.current.locales[0]
                ValueRow(stringResource(R.string.set_language), locale.getDisplayLanguage(locale), "set-language", Icons.Language) {
                    runCatching { context.startActivity(Intent(SystemSettings.ACTION_APP_LOCALE_SETTINGS, Uri.fromParts("package", context.packageName, null))) }
                }
            }
            val update by Engine.update.collectAsStateWithLifecycle()
            update?.let { u ->
                val news = u.state == Update.State.Available || u.state == Update.State.Ready
                ValueRow(stringResource(R.string.updates), if (news) title(context, u) else stringResource(MODES.first { it.first == u.mode }.second), "set-updates", Icons.Down) { go.open("updates") }
            }
            ValueRow(stringResource(R.string.set_about), stringResource(R.string.set_about_what), "set-about", Icons.Info) { go.open("about") }

            SectionTitle(stringResource(R.string.more))
            val mode = Rules.Mode.of(remember(changed) { prefs.shareMode })
            ValueRow(stringResource(R.string.sharing), stringResource(when (mode) { Rules.Mode.Ask -> R.string.share_ask; Rules.Mode.Queue -> R.string.share_queue; Rules.Mode.Now -> R.string.share_now }), "set-sharing", Icons.Share) { go.open("sharing") }
            ValueRow(stringResource(R.string.set_seeding), stringResource(if (s.seeding == "stop") R.string.seed_stop else R.string.seed_ratio), "set-seeding", Icons.Magnet) { ask = "seeding" }
            ValueRow(stringResource(R.string.set_upload_limit), s.uploadLimitBps?.let { Format.rate(context, it) } ?: none, "set-upload", Icons.Gauge) { ask = "upload" }
            SwitchRow(stringResource(R.string.set_http3), null, s.http3, "set-http3", icon = Icons.Bolt) { go.call("set_http3", "on" to it) }
        }
    }

    when (ask) {
        "folder" -> {
            val current = s.downloadDir ?: defaultDir
            val choices = (Storage.choices().map { it.path } + current).distinct()
            Choose(stringResource(R.string.add_folder), choices.map { it to Format.ltr(Storage.shown(it)) }, current, { ask = null }) { go.call("set_download_dir", "dir" to it.takeIf { c -> c != defaultDir }) }
        }
        "category" -> Choose(stringResource(R.string.set_category), listOf(true to stringResource(R.string.by_type), false to off), s.categoryFolders, { ask = null }, stringResource(R.string.set_category_explained)) { go.call("set_category_folders", "on" to it) }
        "active" -> Choose(stringResource(R.string.set_at_once), listOf(1, 2, 3, 5, 8).map<Int, Pair<Int?, String>> { it to Format.count(context, it) } + (null to none), s.maxActive, { ask = null }) { go.call("set_max_active", "max" to it) }
        "connections" -> {
            val options = listOf(0 to stringResource(R.string.set_connections_auto, 64)) + listOf(32, 16, 8, 4).map { it to stringResource(R.string.set_connections_max, it) } + (1 to stringResource(R.string.set_connections_one))
            Choose(stringResource(R.string.set_connections), options, if (s.singleConnection) 1 else s.maxConnections ?: 0, { ask = null }) { n ->
                go.call("set_acceleration", "mode" to if (n == 1) "single_connection" else "automatic") { if (n != 1) Engine.call("set_connection_ceiling", "max" to n.takeIf { it > 0 }) }
            }
        }
        "proxy" -> ProxyDialog(s, { ask = null }, go)
        "retry" -> Choose(stringResource(R.string.set_retry), listOf(true to on, false to off), s.retry, { ask = null }, stringResource(R.string.set_retry_explained)) {
            go.call("set_retry", "policy" to JSONObject().put("enabled", it).put("max_attempts", 10).put("indefinite", false))
        }
        "upload" -> LimitDialog(stringResource(R.string.set_upload_limit), s.uploadLimitBps, { ask = null }) { go.call("set_global_upload_limit", "bps" to it) }
        "seeding" -> Choose(stringResource(R.string.set_seeding), listOf("stop" to stringResource(R.string.seed_stop), "ratio" to stringResource(R.string.seed_ratio)), s.seeding, { ask = null }) {
            go.call("set_seeding", "policy" to JSONObject().put("mode", it).put("ratio", 1.0))
        }
        "theme" -> Choose(stringResource(R.string.set_theme), themes, prefs.theme, { ask = null }) { prefs.theme = it }
    }
}

/** Settings, Browser: ads, the search engine, and the sign-ins downloads use. */
@Composable
fun BrowserSettings(go: Go, bottom: Dp) {
    val context = LocalContext.current
    val prefs = remember { Prefs.of(context) }
    val changed by prefs.changes.collectAsStateWithLifecycle()
    var engine by remember { mutableStateOf(false) }
    Column(Modifier.fillMaxSize()) {
        PageHead(stringResource(R.string.nav_browser), go::back)
        Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(bottom = bottom + 24.dp).lineLength()) {
            SwitchRow(stringResource(R.string.browser_block_ads), null, remember(changed) { prefs.blockAds }, "set-block-ads", icon = Icons.Shield) { prefs.blockAds = it }
            ValueRow(stringResource(R.string.set_search), Search.of(remember(changed) { prefs.search }).label, "set-search", Icons.Search) { engine = true }
            ValueRow(stringResource(R.string.logins), loginCount(), "set-logins", Icons.Key, go = true, explained = stringResource(R.string.set_logins)) { go.open("logins") }
        }
    }
    if (engine) Choose(stringResource(R.string.set_search), Search.entries.map { it to it.label }, Search.of(prefs.search), { engine = false }) { prefs.search = it.name }
}

/**
 * Settings, About VoltGet: which version this is, who made it, to whose memory, and what it is made of. The dedication
 * stands in English and in Arabic whatever the app's language is: the owner's words, never translated, the same as on
 * Windows and Linux.
 */
@Composable
fun AboutScreen(go: Go, bottom: Dp) {
    Column(Modifier.fillMaxSize()) {
        PageHead(stringResource(R.string.set_about), go::back)
        Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(bottom = bottom + 24.dp).lineLength()) {
            Column(Modifier.fillMaxWidth().padding(start = 24.dp, end = 24.dp, top = 20.dp, bottom = 28.dp), horizontalAlignment = Alignment.CenterHorizontally) {
                Text(stringResource(R.string.app_name), Modifier.semantics { heading() }, style = r21(24.0, 30.0, 650, -.02), textAlign = TextAlign.Center)
                Text(Format.ltr(stringResource(R.string.release_name, BuildConfig.VERSION_NAME)), Modifier.padding(top = 4.dp).testTag("set-version"), style = Type21.value, color = colors.onSurfaceVariant, textAlign = TextAlign.Center)
                Text(stringResource(R.string.about_by, Format.ltr(stringResource(R.string.publisher))), Modifier.padding(top = 2.dp).testTag("about-by"), style = Type21.value, color = colors.onSurfaceVariant, textAlign = TextAlign.Center)
                Own(stringResource(R.string.publisher_tagline), "en", Type21.value.copy(color = colors.onSurfaceVariant), Modifier.padding(top = 2.dp))
                HorizontalDivider(Modifier.padding(vertical = 24.dp).width(48.dp), color = volt.strong)
                Column(Modifier.widthIn(max = 460.dp).testTag("about-memory"), Arrangement.spacedBy(14.dp), Alignment.CenterHorizontally) {
                    Own(stringResource(R.string.about_memory), "en", r21(16.0, 22.0, 650), Modifier.semantics { heading() })
                    Own(stringResource(R.string.about_memory_en), "en", r21(14.5, 23.0))
                    Own(stringResource(R.string.about_memory_ar), "ar", r21(17.0, 32.0))
                }
            }
            HorizontalDivider(color = volt.subtle)
            Text(stringResource(R.string.about_licence), Modifier.fillMaxWidth().padding(start = 24.dp, end = 24.dp, top = 16.dp, bottom = 4.dp).testTag("about-licence"), style = Type21.value, color = colors.onSurfaceVariant, textAlign = TextAlign.Center)
            ValueRow(stringResource(R.string.set_licences), "", "set-licences", Icons.Doc, go = true, explained = stringResource(R.string.set_licences_explained)) { go.licences() }
        }
    }
}

/** Text in a language of its own, whatever the app's is: its direction, its letters, and the voice that reads it out. */
@Composable
private fun Own(text: String, language: String, style: TextStyle, modifier: Modifier = Modifier) = Text(
    buildAnnotatedString { withStyle(SpanStyle(localeList = LocaleList(language))) { append(text) } }, modifier,
    style = style.copy(textDirection = if (language == "ar") TextDirection.Rtl else TextDirection.Ltr, textAlign = TextAlign.Center),
)

/** Whether a download may touch a metered network at all. */
private suspend fun policy(excludeMetered: Boolean) {
    Engine.call("set_interfaces", "policy" to JSONObject().put("allowed", JSONArray()).put("exclude_metered", excludeMetered))
}

@OptIn(androidx.compose.material3.ExperimentalMaterial3Api::class)
@Composable
private fun ProxyDialog(s: Settings, onDismiss: () -> Unit, go: Go) {
    val resources = LocalResources.current
    val scope = rememberCoroutineScope()
    val was: Proxy? = s.proxy
    var kind by remember { mutableStateOf(was?.kind ?: "http") }
    var host by remember { mutableStateOf(was?.host ?: "") }
    var port by remember { mutableStateOf(was?.port?.toString() ?: "") }
    var user by remember { mutableStateOf(was?.username ?: "") }
    var password by remember { mutableStateOf("") }
    var result by remember { mutableStateOf<String?>(null) }
    val good = host.isNotBlank() && (port.toIntOrNull() ?: 0) in 1..65535

    fun input() = JSONObject().put("kind", kind).put("host", host.trim()).put("port", port.toInt())
        .put("username", user.trim().ifEmpty { JSONObject.NULL })
        // Not given: the engine keeps the stored one while the rest is unchanged.
        .put("password", password.ifEmpty { JSONObject.NULL })

    AlertDialog(
        onDismiss,
        modifier = Modifier.ids(),
        containerColor = colors.surfaceContainerHigh,
        title = { Text(stringResource(R.string.set_proxy), style = type.titleLarge) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                val kinds = listOf("http" to "HTTP", "https" to "HTTPS", "socks5" to "SOCKS5")
                SingleChoiceSegmentedButtonRow {
                    kinds.forEachIndexed { i, (value, label) ->
                        SegmentedButton(
                            kind == value, { kind = value }, SegmentedButtonDefaults.itemShape(i, kinds.size), icon = {},
                            colors = SegmentedButtonDefaults.colors(activeContainerColor = colors.primary, activeContentColor = colors.onPrimary, inactiveContainerColor = colors.surfaceContainerHigh),
                        ) { Text(label, style = type.labelLarge, maxLines = 1) }
                    }
                }
                // Said before it is saved: with most proxies, torrents still show the device's own address.
                val carried = Proxy.carriesTorrents(kind)
                Row(Modifier.testTag("proxy-torrents"), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Icon(if (carried) Icons.Info else Icons.Alert, null, Modifier.padding(top = 1.dp).size(16.dp), tint = if (carried) colors.onSurfaceVariant else volt.warn)
                    Text(stringResource(if (carried) R.string.proxy_torrents_through else R.string.proxy_torrents_direct), Modifier.weight(1f), style = type.bodySmall, color = colors.onSurface)
                }
                Field(host, { host = it }, stringResource(R.string.proxy_host), "proxy-host")
                Field(port, { p -> port = p.filter { it in '0'..'9' }.take(5) }, stringResource(R.string.proxy_port), "proxy-port", keyboard = KeyboardOptions(keyboardType = KeyboardType.Number))
                Field(user, { user = it }, stringResource(R.string.add_user), "proxy-user")
                Field(password, { password = it }, stringResource(R.string.add_password), "proxy-password", secret = true)
                result?.let { Text(it, style = type.bodySmall, color = colors.onSurfaceVariant) }
                Plain(stringResource(R.string.proxy_test), enabled = good, color = volt.accentText) {
                    scope.launch {
                        result = "…"
                        result = try {
                            val r = Engine.call("test_proxy", "proxy" to input()) as JSONObject
                            if (r.optBoolean("ok")) resources.getString(R.string.proxy_works, r.optLong("millis")) else resources.getString(R.string.proxy_fails, r.optString("message"))
                        } catch (e: EngineException) {
                            resources.getString(R.string.proxy_fails, e.message)
                        }
                    }
                }
            }
        },
        dismissButton = {
            Row {
                if (was != null) Plain(stringResource(R.string.proxy_off)) { onDismiss(); go.call("set_proxy", "proxy" to null) }
                Plain(stringResource(R.string.cancel), onClick = onDismiss)
            }
        },
        confirmButton = { Plain(stringResource(R.string.save), enabled = good, color = volt.accentText) { onDismiss(); go.call("set_proxy", "proxy" to input()) } },
    )
}

/** What VoltGet is made of. The text is written by packaging/android/notices.py and is in the app itself. */
@Composable
fun LicencesScreen(go: Go, bottom: Dp) {
    val context = LocalContext.current
    val lines by produceState(emptyList<String>()) {
        value = withContext(Dispatchers.IO) { runCatching { context.assets.open("notices.txt").bufferedReader().use { it.readLines() } }.getOrDefault(emptyList()) }
    }
    Column(Modifier.fillMaxSize()) {
        PageHead(stringResource(R.string.set_licences), go::back)
        LazyColumn(
            Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Horizontal)).padding(horizontal = 16.dp).testTag("licences"),
            contentPadding = PaddingValues(bottom = bottom + 24.dp),
        ) {
            items(lines) { Text(it, style = type.bodySmall.copy(fontFamily = FontFamily.Monospace, fontSize = type.labelSmall.fontSize, textDirection = TextDirection.Ltr)) }
        }
    }
}

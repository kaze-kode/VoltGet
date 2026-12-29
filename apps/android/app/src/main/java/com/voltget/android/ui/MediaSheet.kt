// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import com.voltget.android.R
import com.voltget.android.core.Engine
import com.voltget.android.core.EngineException
import com.voltget.android.core.objects
import com.voltget.android.core.text
import java.util.Locale
import kotlinx.coroutines.launch
import org.json.JSONArray
import org.json.JSONObject

private class Offered(val title: String, val note: String, val size: String?, val address: String, val best: Boolean, val joined: Boolean, val tag: String, val take: () -> Unit)

/**
 * What the page plays, docked under it like the inspector (r21-08). Closed it is one line; drawn up, every video and
 * sound with its size, the suggested one chosen and named on the button. A stream is read by the engine when the person
 * opens the inspector, and it offers only what Android's own muxer can make on this device
 * ([com.voltget.android.core.MediaTool]). A file goes to the add page like any other link. [room]: the most it may take.
 */
@Composable
fun MediaInspector(state: BrowserState, go: Go, room: Dp) {
    val tab = state.tab
    val open = state.choosing
    // Another page, or another tab: what is offered is of that one.
    DisposableEffect(tab.id, tab.url) { onDispose { state.choosing = false } }
    Surface(Modifier.fillMaxWidth().testTag("media-inspector"), color = volt.raised, contentColor = colors.onSurface) {
        Column(Modifier.heightIn(max = room)) {
            HorizontalDivider(color = if (volt.accentText == colors.primary) volt.strong else colors.outlineVariant)
            // As it was when it was opened: the page goes on loading over it.
            val media = remember(open, if (open) 0 else tab.media.size) { tab.media }
            var offers by remember(media) { mutableStateOf<List<Offered>?>(null) }
            Column(Modifier.fillMaxWidth().clickable(onClickLabel = stringResource(if (open) R.string.show_less else R.string.show_more), role = Role.Button) { state.choosing = !open }.testTag("media")) {
                Box(Modifier.fillMaxWidth().height(18.dp), contentAlignment = Alignment.Center) { Box(Modifier.size(32.dp, 4.dp).background(colors.outline.copy(alpha = 0.7f), CircleShape)) }
                Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 4.dp, bottom = 8.dp), horizontalArrangement = Arrangement.spacedBy(12.dp), verticalAlignment = Alignment.CenterVertically) {
                    Icon(Icons.Media, null, Modifier.size(26.dp), tint = colors.onSurfaceVariant)
                    Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Text(stringResource(R.string.media_title), Modifier.semantics { heading() }, style = Type21.head)
                        val count = offers?.size ?: media.size
                        val joined = offers.orEmpty().any { it.joined }
                        Text(pluralStringResource(R.plurals.media_count, count, Format.count(LocalContext.current, count)) + if (joined) " · " + stringResource(R.string.media_joined) else "", style = Type21.small, color = colors.onSurfaceVariant)
                    }
                    Box(Modifier.size(48.dp), contentAlignment = Alignment.Center) { Icon(if (open) Icons.Close else Icons.Collapse, null, Modifier.size(if (open) 20.dp else 22.dp)) }
                }
            }
            if (open) Choices(state, go, media, offers) { offers = it }
        }
    }
}

@Composable
private fun ColumnScope.Choices(state: BrowserState, go: Go, media: List<Media>, offers: List<Offered>?, onOffers: (List<Offered>) -> Unit) {
    val context = LocalContext.current
    val resources = LocalResources.current
    val scope = rememberCoroutineScope()
    var problem by remember { mutableStateOf<String?>(null) }
    var busy by remember { mutableStateOf(false) }
    var chosen by remember { mutableIntStateOf(0) }

    fun take(analysis: String, id: String) {
        if (busy) return
        busy = true
        go.withStorage({ busy = false }) {
            scope.launch {
                try {
                    Engine.call("media_create", "analysisId" to analysis, "choice" to JSONObject().put("option_id", id).put("start", true))
                    state.choosing = false
                    go.say(R.string.media_started)
                } catch (e: EngineException) {
                    problem = context.refusal(e)
                    busy = false
                }
            }
        }
    }

    LaunchedEffect(Unit) {
        val streams = media.filter { it.stream }
        val out = ArrayList<Offered>()
        if (streams.isNotEmpty()) try {
            Engine.ready()
            val request = state.pageContext().put("candidates", JSONArray(streams.map { state.pageOf(it) }))
            val a = Engine.call("media_analyze", "request" to request) as JSONObject
            val analysis = a.getString("analysis_id")
            val sound = resources.getString(R.string.media_sound_only)
            val found = listOf("video", "audio").flatMap { key -> a.optJSONArray(key)?.objects().orEmpty().map { c -> Triple(key, c, titleOf(c.getString("label"), c.text("language"), Locale.getDefault(), resources.getString(R.string.media_video), sound, resources.getString(R.string.media_live)).split(" · ")) } }
            // The codecs and the language only where two choices would otherwise read the same.
            val alike = found.groupingBy { (key, c, label) -> Triple(key, label.first(), c.text("container")) }.eachCount()
            for ((key, c, label) in found) {
                val id = c.getString("id")
                val file = c.text("container")?.uppercase(Locale.ROOT)
                val joined = key == "video" && c.text("processing") == "merge"
                val more = alike.getValue(Triple(key, label.first(), c.text("container"))) > 1
                val note = if (key == "video") listOf(resources.getString(if (!joined) R.string.media_both else if (out.isEmpty()) R.string.media_joined else R.string.media_joined_short)) + if (more) label.drop(1) else emptyList()
                // "AAC 128 kbps, as the site sends it": nothing is turned into anything else.
                else listOfNotNull(label.drop(1).firstOrNull()?.let { resources.getString(R.string.media_as_sent, it) }) + if (more) label.drop(2) else emptyList()
                val bytes = size(c.opt("size"))
                out += Offered(
                    listOfNotNull(label.first(), file).joinToString(" · "), note.joinToString(" · "), bytes?.let { (n, exact) -> (if (exact) "" else "≈ ") + Format.size(context, n) },
                    streams.first().url, c.optBoolean("recommended"), joined, "media-choice-${out.size}",
                ) { take(analysis, id) }
            }
            if (out.isEmpty()) problem = resources.getString(
                when (a.optString("state")) {
                    "protected" -> R.string.media_protected
                    "unavailable", "error" -> R.string.media_unread
                    else -> R.string.media_not_here
                },
            )
        } catch (e: EngineException) {
            problem = context.refusal(e)
        }
        media.filter { !it.stream }.forEachIndexed { n, m ->
            out += Offered(m.name, resources.getString(if (m.kind == "audio") R.string.media_audio else R.string.media_video), null, m.url, false, false, "media-file-$n") { state.choosing = false; state.takeLink(m.url) }
        }
        chosen = out.indexOfFirst { it.best }.coerceAtLeast(0)
        onOffers(out)
    }

    Column(Modifier.weight(1f, fill = false).verticalScroll(rememberScrollState())) {
        if (offers == null) Row(Modifier.padding(horizontal = 16.dp, vertical = 14.dp).semantics { liveRegion = LiveRegionMode.Polite }, Arrangement.spacedBy(12.dp), Alignment.CenterVertically) {
            CircularProgressIndicator(Modifier.size(18.dp), color = volt.accentText, strokeWidth = 2.dp)
            Text(stringResource(R.string.media_reading), style = Type21.text)
        }
        problem?.let { Text(it, Modifier.padding(start = 16.dp, end = 16.dp, top = 4.dp, bottom = 12.dp).semantics { liveRegion = LiveRegionMode.Polite }, style = Type21.text, color = colors.onSurfaceVariant) }
        Column(Modifier.selectableGroup()) { offers.orEmpty().forEachIndexed { i, o -> Choice(o, i == chosen, !busy) { chosen = i } } }
    }
    offers?.getOrNull(chosen)?.let { o ->
        Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, top = 10.dp, bottom = 12.dp), Arrangement.spacedBy(8.dp), Alignment.CenterVertically) {
            Primary(
                stringResource(R.string.download_this, listOfNotNull(o.title.substringBefore(" · "), o.size).joinToString(" · ").let { if (it.length > 40) it.take(39) + "…" else it }),
                Modifier.weight(1f).testTag("media-download"), !busy, Icons.Down, o.take,
            )
            Act(Icons.Copy, stringResource(R.string.copy_link), Modifier.testTag("media-copy"), size = 18.dp) { copyText(context, o.address); go.copied() }
        }
    }
}

/** The engine names a choice in English and with the language's tag: the same in the words of this phone. */
internal fun titleOf(label: String, language: String?, locale: Locale, video: String, audio: String, live: String): String {
    val spoken = language?.let { tag -> Locale.forLanguageTag(tag).getDisplayLanguage(locale).takeIf { it.isNotBlank() && it != tag } ?: tag }
    return label.split(" · ").map { p ->
        when {
            p == "Video" -> video
            p == "Record live" -> live
            p.startsWith("Original audio") -> audio
            p == language && spoken != null -> spoken
            else -> p
        }
    }.filter { it != "Original file" }.joinToString(" · ")
}

@Composable
private fun Choice(o: Offered, on: Boolean, enabled: Boolean, onClick: () -> Unit) {
    Row(
        Modifier.fillMaxWidth().selectable(on, enabled, Role.RadioButton, onClick = onClick).background(if (on) volt.selected else Color.Transparent).testTag(o.tag).heightIn(min = 56.dp).padding(horizontal = 16.dp, vertical = 4.dp),
        Arrangement.spacedBy(12.dp), Alignment.CenterVertically,
    ) {
        Dot(on)
        Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(1.dp)) {
            Text(o.title, style = Type21.name, maxLines = 1, overflow = TextOverflow.MiddleEllipsis)
            Text(o.note, style = r21(12.5, 17.0), color = colors.onSurfaceVariant, maxLines = 2, overflow = TextOverflow.Ellipsis)
        }
        if (o.size != null) Text(Format.ltr(o.size), style = r21(14.0, 18.0, 500), color = colors.onSurfaceVariant, maxLines = 1)
    }
}

/** The engine's `Size`: `{"exact": n}`, `{"estimated": n}` or `"unknown"`, however it spells the case; and whether it is exact. */
private fun size(v: Any?): Pair<Long, Boolean>? = (v as? JSONObject)?.let { o -> o.keys().asSequence().firstNotNullOfOrNull { k -> o.optLong(k).takeIf { it > 0 }?.let { it to k.equals("exact", true) } } }

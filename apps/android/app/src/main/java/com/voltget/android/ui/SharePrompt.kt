// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.voltget.android.R
import com.voltget.android.core.Prefs
import com.voltget.android.share.Rules

/** While a share's server is asked, at the foot of the screen, over the app that shared. */
@Composable
fun Checking() {
    Box(Modifier.fillMaxSize().navigationBarsPadding().padding(16.dp), contentAlignment = Alignment.BottomCenter) {
        Surface(Modifier.testTag("share-checking").semantics { liveRegion = LiveRegionMode.Polite }, shape = RoundedCornerShape(12.dp), color = volt.raised, contentColor = colors.onSurface, shadowElevation = 3.dp) {
            Row(Modifier.padding(horizontal = 16.dp, vertical = 14.dp), verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                CircularProgressIndicator(Modifier.size(18.dp), color = volt.accentText, strokeWidth = 2.dp)
                Text(stringResource(R.string.add_checking), style = type.bodyMedium)
            }
        }
    }
}

/**
 * A shared address answered with a web page. What the person meant is most likely on it (a video, a file behind a
 * button), and the browser finds that; the page itself is downloaded only when the person says so.
 */
@Composable
fun WebPagePrompt(pages: List<String>, onOpen: (String) -> Unit, onAnyway: () -> Unit, onSkip: () -> Unit) {
    val one = pages.size == 1
    ShareSheet(onSkip, Modifier.testTag("web-page")) { wide ->
        val ends = if (wide) 20.dp else 16.dp
        Text(
            if (one) stringResource(R.string.web_page_title) else pluralStringResource(R.plurals.web_pages_title, pages.size, pages.size),
            Modifier.padding(start = ends, end = ends, top = if (wide) 12.dp else 2.dp, bottom = 8.dp).semantics { heading() }, style = r21(if (wide) 19.0 else 18.0, 24.0, 650, -.01),
        )
        Column(Modifier.weight(1f, fill = false).verticalScroll(rememberScrollState())) {
            // Each one opens in the browser on its own.
            for (page in pages.take(SHOWN)) LinkRow(Icons.Browser, 24.dp, Format.ltr(page.substringAfter("://")), stringResource(R.string.web_page_says), ends, go = if (one) null else ({ onOpen(page) }))
            if (pages.size > SHOWN) Text("…", Modifier.padding(start = ends + 36.dp), style = type.bodySmall, color = colors.onSurfaceVariant)
        }
        Column(Modifier.fillMaxWidth().padding(horizontal = ends, vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            if (one) Primary(stringResource(R.string.web_page_open), Modifier.fillMaxWidth().testTag("web-page-open"), icon = Icons.Browser) { onOpen(pages.first()) }
            Text(stringResource(R.string.web_page_finds), Modifier.fillMaxWidth(), style = Type21.note, color = colors.onSurfaceVariant, textAlign = TextAlign.Center)
            Outlined(stringResource(if (one) R.string.web_page_anyway else R.string.web_pages_anyway), Modifier.fillMaxWidth().testTag("web-page-anyway"), icon = Icons.Page) { onAnyway() }
            Text(stringResource(R.string.web_page_always), style = r21(12.0, 17.0), color = volt.textTertiary)
        }
    }
}

/** [text] with [name] in bold where it is quoted, as it is drawn. */
private fun named(text: String, name: String) = buildAnnotatedString {
    val at = text.indexOf(name)
    if (at < 0) { append(text); return@buildAnnotatedString }
    val marks = "\"“”„«»‘’‚「」"
    val end = at + name.length
    val quoted = at > 0 && end < text.length && text[at - 1] in marks && text[end] in marks
    append(text.substring(0, if (quoted) at - 1 else at))
    withStyle(SpanStyle(fontWeight = FontWeight.Bold)) { append(name) }
    append(text.substring(if (quoted) end + 1 else end))
}

/** Settings, Sharing (r21-share-03): what happens to a link another app shares, with what each choice does said under it. */
@Composable
fun SharingScreen(go: Go, bottom: Dp) {
    val context = LocalContext.current
    val prefs = remember { Prefs.of(context) }
    val changed by prefs.changes.collectAsStateWithLifecycle()
    val mode = Rules.Mode.of(remember(changed) { prefs.shareMode })
    val small = r21(13.0, 19.0)
    Column(Modifier.fillMaxSize()) {
        PageHead(stringResource(R.string.sharing), go::back)
        Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(bottom = bottom + 24.dp).lineLength().testTag("sharing")) {
            Text(stringResource(R.string.sharing_explained), Modifier.padding(start = 16.dp, end = 16.dp, bottom = 8.dp), style = small, color = colors.onSurfaceVariant)
            Column(Modifier.selectableGroup().testTag("set-share")) {
                for (m in Rules.Mode.entries) Row(
                    Modifier.fillMaxWidth().selectable(m == mode, role = Role.RadioButton) { prefs.shareMode = m.key }.testTag("set-share-${m.key}").padding(start = 16.dp, end = 14.dp, top = 12.dp, bottom = 12.dp),
                    Arrangement.spacedBy(14.dp),
                ) {
                    Dot(m == mode)
                    Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(1.dp)) {
                        Text(stringResource(when (m) { Rules.Mode.Ask -> R.string.share_ask; Rules.Mode.Queue -> R.string.share_queue; Rules.Mode.Now -> R.string.share_now }), style = Type21.setting)
                        Text(stringResource(when (m) { Rules.Mode.Ask -> R.string.share_ask_explained; Rules.Mode.Queue -> R.string.share_queue_explained; Rules.Mode.Now -> R.string.share_now_explained }), style = Type21.small, color = colors.onSurfaceVariant)
                        if (m == Rules.Mode.Ask) Text(stringResource(R.string.by_default), style = r21(12.0, 18.0), color = volt.textTertiary)
                    }
                }
            }
            Column(Modifier.padding(start = 16.dp, end = 16.dp, top = 10.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Row(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                    Icon(Icons.Warned, null, Modifier.padding(top = 1.dp).size(17.dp), tint = volt.warn)
                    Text(named(stringResource(R.string.set_share_explained), stringResource(R.string.share_now)), Modifier.weight(1f), style = small)
                }
                Text(stringResource(R.string.share_rules), style = r21(12.0, 18.0), color = colors.onSurfaceVariant)
            }
            SwitchRow(stringResource(R.string.set_review_torrents), stringResource(R.string.set_review_torrents_explained) + "\n" + stringResource(R.string.off_by_default), remember(changed) { prefs.reviewTorrents }, "set-review-torrents") { prefs.reviewTorrents = it }
        }
    }
}

private const val SHOWN = 3

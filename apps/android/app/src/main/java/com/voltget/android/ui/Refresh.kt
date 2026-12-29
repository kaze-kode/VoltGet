// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalResources
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import com.voltget.android.R
import com.voltget.android.core.Download
import com.voltget.android.core.Engine
import com.voltget.android.core.EngineException
import kotlinx.coroutines.launch
import org.json.JSONObject

/** A download whose address has run out, and the new one the browser found for it. */
data class Refreshing(val download: Download, val found: Draft? = null) {
    val name get() = download.name
}

/**
 * A new address for a download that has begun: links of many sites live for minutes. The engine asks the new one whether
 * it is the same file; only then does the download go on from where it was.
 */
@Composable
fun RefreshDialog(r: Refreshing, go: Go, onDismiss: () -> Unit) {
    val context = LocalContext.current
    val resources = LocalResources.current
    val scope = rememberCoroutineScope()
    val d = r.download
    var text by remember(r) { mutableStateOf(r.found?.text.orEmpty()) }
    /** `same`, `unproven`, `different`, or nothing yet. */
    var verdict by remember(r) { mutableStateOf<String?>(null) }
    var problem by remember(r) { mutableStateOf<String?>(null) }
    var busy by remember(r) { mutableStateOf(false) }
    var page by remember(r) { mutableStateOf<String?>(null) }
    val link = Links.find(text).singleOrNull()?.takeIf { !it.startsWith("magnet:", true) }

    fun check() {
        val url = link ?: return
        busy = true
        problem = null
        scope.launch {
            try {
                // What came with the address goes with that address only.
                val with = r.found?.takeIf { it.text.trim() == text.trim() }
                val asked = JSONObject().putOpt("cookie", with?.cookie).putOpt("referrer", with?.referer).putOpt("user_agent", with?.userAgent)
                val answer = Engine.call("check_refresh", "id" to d.id, "url" to url, "context" to asked) as JSONObject
                verdict = answer.optString("compatibility").let { if (it.startsWith("same")) "same" else it }
                if (verdict == "different") problem = resources.getString(R.string.refresh_different)
            } catch (e: EngineException) {
                problem = context.refusal(e)
            } finally {
                busy = false
            }
        }
    }
    fun leave() {
        onDismiss()
        go.call("cancel_refresh", "id" to d.id)
    }
    LaunchedEffect(r) {
        page = runCatching { Engine.call("refresh_page", "id" to d.id) as? String }.getOrNull()
        if (r.found != null) check()
    }

    AlertDialog(
        ::leave,
        modifier = Modifier.ids(),
        containerColor = colors.surfaceContainerHigh,
        title = { Text(stringResource(R.string.refresh_title), style = type.titleLarge) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text(stringResource(R.string.refresh_explained), style = type.bodyMedium, color = colors.onSurfaceVariant)
                Field(text, { text = it; verdict = null; problem = null }, stringResource(R.string.add_link), "refresh-link", lines = 3, trailing = {
                    if (text.isEmpty()) Act(Icons.Paste, stringResource(R.string.paste_link), tint = colors.onSurfaceVariant) { clipboardText(context)?.let { text = Links.find(it).firstOrNull() ?: it.trim() } }
                })
                page?.let { p ->
                    Plain(stringResource(R.string.refresh_browser), color = volt.accentText) {
                        onDismiss()
                        go.refreshing = Refreshing(d)
                        go.browse(p)
                    }
                }
                val said = when {
                    busy -> stringResource(R.string.add_checking)
                    problem != null -> problem
                    verdict == "same" -> stringResource(R.string.refresh_same)
                    verdict != null -> stringResource(R.string.refresh_unproven)
                    else -> null
                }
                if (said != null) Text(said, Modifier.testTag("refresh-verdict").semantics { liveRegion = LiveRegionMode.Polite }, style = type.bodyMedium, color = if (problem != null) volt.error else if (verdict == "same") volt.ok else colors.onSurface)
            }
        },
        dismissButton = { Row { Plain(stringResource(R.string.cancel), onClick = ::leave) } },
        confirmButton = {
            val usable = verdict != null && verdict != "different"
            if (!usable) Plain(stringResource(R.string.refresh_check), Modifier.testTag("refresh-check"), enabled = link != null && !busy, color = volt.accentText) { check() }
            else Plain(stringResource(if (verdict == "same") R.string.resume else R.string.refresh_restart), Modifier.testTag("refresh-apply"), color = volt.accentText) {
                onDismiss()
                go.withStorage { go.call("apply_refresh", "id" to d.id, "restart" to (verdict != "same")) }
            }
        },
    )
}

// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import android.content.Context
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.LifecycleResumeEffect
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.voltget.android.R
import com.voltget.android.core.Engine
import com.voltget.android.core.EngineException
import com.voltget.android.core.Update
import com.voltget.android.work.Updates
import java.time.Instant
import java.time.OffsetDateTime
import kotlinx.coroutines.launch
import org.json.JSONObject

/** Settings, Updates: what there is, what to do about it, and how much VoltGet does by itself. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun UpdatesScreen(go: Go, bottom: Dp) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val update by Engine.update.collectAsStateWithLifecycle()
    var busy by remember { mutableStateOf(false) }
    var allowed by remember { mutableStateOf(Updates.allowed(context)) }
    // Back from Android's page about it.
    LifecycleResumeEffect(Unit) { allowed = Updates.allowed(context); onPauseOrDispose { } }
    val u = update
    LaunchedEffect(u?.state) { if (u?.state == Update.State.Ready) busy = working() }

    Column(Modifier.fillMaxSize()) {
        PageHead(stringResource(R.string.updates), go::back)
        Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(bottom = bottom + 24.dp).lineLength().testTag("updates")) {
            if (u == null || !Updates.offered(context)) {
                Text(stringResource(R.string.update_store), Modifier.padding(16.dp), style = r21(14.0, 20.0))
                return@Column
            }
            Column(Modifier.padding(horizontal = 16.dp, vertical = 12.dp).semantics { liveRegion = LiveRegionMode.Polite }, verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(title(context, u), Modifier.testTag("update-title"), style = r21(18.0, 24.0, 650))
                text(context, u)?.let { Text(it, style = r21(14.0, 20.0), color = if (u.security) volt.error else colors.onSurfaceVariant) }
                if (u.state == Update.State.Downloading) {
                    val of = u.total?.takeIf { it > 0 }
                    LinearProgressIndicator({ if (of != null) (u.received.toFloat() / of).coerceIn(0f, 1f) else 0f }, Modifier.fillMaxWidth(), color = colors.primary, trackColor = volt.track)
                    Text(if (of != null) stringResource(R.string.update_progress, Format.size(context, u.received), Format.size(context, of)) else Format.size(context, u.received), style = r21(13.0, 18.0), color = colors.onSurfaceVariant)
                }
                if (u.state == Update.State.Available) {
                    u.size?.let { Kv(stringResource(R.string.update_size), Format.size(context, it), tag = "update-size") }
                    u.published?.let(::unix)?.let { Kv(stringResource(R.string.update_published), Format.date(context, it)) }
                }
                if (u.notes.isNotEmpty() && (u.state == Update.State.Available || u.state == Update.State.Ready)) {
                    Overline(stringResource(R.string.update_notes), Modifier.padding(top = 6.dp))
                    Text(u.notes, Modifier.testTag("update-notes"), style = r21(14.0, 20.0))
                }
                if (u.state == Update.State.Ready && !allowed) Text(stringResource(R.string.update_permission), style = r21(14.0, 20.0))
                if (u.state == Update.State.Ready && busy && !u.waiting) Text(stringResource(R.string.update_busy), style = r21(14.0, 20.0))
                FlowRow(Modifier.padding(top = 6.dp), horizontalArrangement = Arrangement.spacedBy(8.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    val run: (suspend () -> Unit) -> Unit = { what -> scope.launch { try { what() } catch (e: EngineException) { go.say(context.refusal(e)) } } }
                    when (u.state) {
                        Update.State.Available -> {
                            Primary(stringResource(R.string.update_now), Modifier.testTag("update-now")) { run { Updates.now() } }
                            Outlined(stringResource(R.string.update_remind), Modifier.testTag("update-later")) { run { Engine.call("update_later"); go.back() } }
                        }
                        Update.State.Downloading -> Outlined(stringResource(R.string.update_cancel), Modifier.testTag("update-cancel")) { run { Engine.call("update_cancel") } }
                        Update.State.Ready -> {
                            if (!allowed) Primary(stringResource(R.string.update_allow), Modifier.testTag("update-allow")) { Updates.askPermission(context) }
                            else {
                                Primary(stringResource(R.string.update_install_now), Modifier.testTag("update-install")) { run { Updates.install(context) } }
                                if (busy && !u.waiting) Outlined(stringResource(R.string.update_install_idle)) { run { Engine.call("update_wait", "on" to true) } }
                            }
                            Outlined(stringResource(R.string.update_remind), Modifier.testTag("update-later")) { run { Engine.call("update_later"); go.back() } }
                        }
                        Update.State.Failed -> if (u.version != null && !u.security) Primary(stringResource(R.string.update_try_again), Modifier.testTag("update-again")) { run { Updates.now() } }
                        else -> Unit
                    }
                    if (u.configured && u.state in setOf(Update.State.Idle, Update.State.UpToDate, Update.State.Failed)) Outlined(stringResource(R.string.update_check), Modifier.testTag("update-check")) { run { Engine.call("update_check") } }
                }
            }
            Column(Modifier.padding(horizontal = 16.dp, vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Kv(stringResource(R.string.update_current), Format.ltr(u.current))
                Kv(stringResource(R.string.update_last_checked), u.lastChecked?.let { Format.date(context, it) } ?: stringResource(R.string.update_never))
            }
            SectionTitle(stringResource(R.string.updates))
            Column(Modifier.selectableGroup()) {
                for ((mode, label) in MODES) Row(
                    Modifier.fillMaxWidth().selectable(u.mode == mode, role = Role.RadioButton) { go.call("update_mode", "mode" to mode) }.testTag("update-mode-$mode").heightIn(min = 52.dp).padding(horizontal = 16.dp, vertical = 6.dp),
                    horizontalArrangement = Arrangement.spacedBy(14.dp), verticalAlignment = Alignment.CenterVertically,
                ) {
                    Dot(u.mode == mode)
                    Text(stringResource(label), style = r21(15.0, 21.0))
                }
            }
            Text(stringResource(R.string.update_mode_help) + "\n" + stringResource(R.string.update_metered), Modifier.padding(horizontal = 16.dp, vertical = 8.dp), style = r21(12.0, 17.0), color = colors.onSurfaceVariant)
        }
    }
}

internal val MODES = listOf(
    Update.AUTOMATIC to R.string.update_mode_automatic, Update.DOWNLOAD to R.string.update_mode_download,
    Update.NOTIFY to R.string.update_mode_notify, Update.MANUAL to R.string.update_mode_manual,
)

/** Whether something runs that an installation would pause. */
private suspend fun working() = runCatching { (Engine.call("active_work") as? JSONObject)?.let { o -> o.keys().asSequence().any { o.optLong(it) != 0L } } }.getOrNull() ?: false

/** `2026-10-01T12:00:00Z`, or the day alone. */
internal fun unix(published: String): Long? =
    runCatching { OffsetDateTime.parse(published).toEpochSecond() }.recoverCatching { Instant.parse(published.take(10) + "T12:00:00Z").epochSecond }.getOrNull()

internal fun title(context: Context, u: Update): String {
    val v = Format.ltr(u.version.orEmpty())
    return when (u.state) {
        Update.State.Idle -> if (u.configured) context.getString(R.string.app_name) + " " + Format.ltr(u.current) else context.getString(R.string.update_not_configured)
        Update.State.Checking -> context.getString(R.string.update_checking)
        Update.State.UpToDate -> context.getString(R.string.update_up_to_date)
        Update.State.Available -> context.getString(R.string.update_available, v)
        Update.State.Downloading -> context.getString(R.string.update_downloading)
        Update.State.Verifying -> context.getString(R.string.update_verifying)
        Update.State.Ready, Update.State.Installing -> context.getString(R.string.update_ready, v)
        Update.State.Failed -> context.getString(if (u.security) R.string.update_rejected else if (u.version != null) R.string.update_failed_download else R.string.update_unable)
    }
}

private fun text(context: Context, u: Update): String? = when (u.state) {
    Update.State.Ready -> listOfNotNull(
        u.fault?.let { context.getString(fault(it)) },
        context.getString(if (u.waiting) R.string.update_waiting else R.string.update_ready_text),
    ).joinToString("\n")
    Update.State.Installing -> context.getString(R.string.update_ready_text)
    Update.State.Failed -> context.getString(fault(u.fault))
    else -> null
}

/** What went wrong, in the person's words. */
internal fun fault(code: String?): Int = when (code) {
    "not_configured" -> R.string.update_not_configured
    "offline" -> R.string.update_fault_offline
    "timeout" -> R.string.update_fault_timeout
    "server_error" -> R.string.update_fault_server
    "rate_limited" -> R.string.update_fault_busy
    "not_found" -> R.string.update_fault_missing
    "malformed_manifest", "manifest_too_large", "stale_manifest", "no_windows_asset", "insecure_url", "untrusted_host" -> R.string.update_fault_malformed
    "signature_missing", "signature_invalid", "version_mismatch", "hash_mismatch", "not_an_installer" -> R.string.update_rejected_text
    "size_mismatch", "package_too_large" -> R.string.update_fault_size
    "disk_full" -> R.string.update_fault_disk
    "install_failed" -> R.string.update_fault_install
    else -> R.string.update_fault_generic
}

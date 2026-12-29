// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.style.TextDirection
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import com.voltget.android.R
import com.voltget.android.core.Engine
import com.voltget.android.core.Quota
import com.voltget.android.core.Read
import com.voltget.android.core.objects
import org.json.JSONArray
import org.json.JSONObject

/** The one allowance the app shows: over every network Android calls metered. */
suspend fun allowance(): Quota? = runCatching { (Engine.call("quotas") as? JSONArray).objects().map(Read::quota).firstOrNull { it.scope == "metered" } }.getOrNull()

private const val GB = 1_000_000_000L

/** How much may go over mobile data in a day, a week or a month; downloads then wait for another network. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
fun AllowanceDialog(was: Quota?, go: Go, onDismiss: () -> Unit, onChanged: () -> Unit) {
    val context = LocalContext.current
    var amount by remember { mutableStateOf(was?.let { amountOf(it.limit) } ?: "") }
    var period by remember { mutableStateOf(was?.period ?: "monthly") }
    var day by remember { mutableStateOf((was?.resetDay ?: 1).toString()) }
    // A comma is the decimal point of half the world, and some write it with digits of their own.
    val bytes = bytesOf(amount)
    val from = day.toIntOrNull()?.takeIf { it in 1..28 }
    val good = bytes != null && (period != "monthly" || from != null)
    AlertDialog(
        onDismiss,
        modifier = Modifier.ids(),
        containerColor = colors.surfaceContainerHigh,
        title = { Text(stringResource(R.string.set_allowance), style = type.titleLarge) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text(stringResource(R.string.allowance_explained) + " " + stringResource(R.string.allowance_own_count), style = type.bodyMedium, color = colors.onSurfaceVariant)
                if (was != null) {
                    Text(stringResource(R.string.allowance_used, Format.size(context, was.used), Format.size(context, was.limit)) + " · " + stringResource(R.string.allowance_resets, Format.date(context, was.resetsAt)), style = type.bodyMedium.tabular)
                    if (was.exhausted) Plain(stringResource(R.string.allowance_more), color = volt.accentText) { onDismiss(); go.call("allow_quota_overrun", "quota_id" to was.id) { onChanged() } }
                }
                Field(amount, { amount = it.take(8) }, stringResource(R.string.allowance_amount), "allowance", keyboard = KeyboardOptions(keyboardType = KeyboardType.Decimal))
                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    for ((value, label) in listOf("daily" to R.string.allowance_day, "weekly" to R.string.allowance_week, "monthly" to R.string.allowance_month)) Chip(stringResource(label), period == value) { period = value }
                }
                if (period == "monthly") Field(day, { d -> day = d.filter(Char::isDigit).take(2) }, stringResource(R.string.allowance_reset_day), "allowance-day", error = if (from == null) "1–28" else null, keyboard = KeyboardOptions(keyboardType = KeyboardType.Number))
            }
        },
        dismissButton = {
            Row {
                if (was != null) Plain(stringResource(R.string.proxy_off)) { onDismiss(); go.call("remove_quota", "quota_id" to was.id) { onChanged() } }
                Plain(stringResource(R.string.cancel), onClick = onDismiss)
            }
        },
        confirmButton = {
            Plain(stringResource(R.string.save), Modifier.testTag("allowance-save"), enabled = good, color = volt.accentText) {
                onDismiss()
                val quota = JSONObject().put("scope", JSONObject().put("kind", "metered")).put("period", JSONObject().put("kind", period).apply { if (period == "monthly") put("reset_day", from) })
                    .put("limit_bytes", bytes).put("enabled", true).put("action", "hold").put("warn_percent", 80)
                if (was == null) go.call("add_quota", "quota" to quota) { onChanged() } else go.call("update_quota", "quota_id" to was.id, "quota" to quota) { onChanged() }
            }
        },
    )
}

internal fun bytesOf(amount: String): Long? {
    val plain = amount.trim().map { c -> if (c == ',' || c == '٫') '.' else if (c.isDigit()) Character.digit(c, 10).digitToChar() else c }.joinToString("")
    return plain.toDoubleOrNull()?.takeIf { it.isFinite() && it >= 0.01 && it <= 100_000 }?.let { (it * GB).toLong() }
}

internal fun amountOf(bytes: Long): String = (bytes.toDouble() / GB).let { if (it == Math.floor(it)) it.toLong().toString() else it.toString() }

/** Names and passwords kept for sites, sealed by the engine with the device's own key. A password is never shown again. */
@Composable
fun LoginsScreen(go: Go, bottom: Dp) {
    var list by remember { mutableStateOf<List<Pair<String, String>>?>(null) }
    var turn by remember { mutableIntStateOf(0) }
    var adding by remember { mutableStateOf(false) }
    LaunchedEffect(turn) {
        list = runCatching { (Engine.call("site_logins") as? JSONArray).objects().map { it.optString("origin") to it.optString("username") } }.getOrDefault(emptyList())
    }
    Column(Modifier.fillMaxSize()) {
        PageHead(stringResource(R.string.logins), go::back) { Act(Icons.Add, stringResource(R.string.login_add), Modifier.testTag("login-add")) { adding = true } }
        val have = list ?: return@Column
        if (have.isEmpty()) return@Column Message(null, null, stringResource(R.string.logins_none))
        LazyColumn(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Horizontal)), contentPadding = PaddingValues(bottom = bottom + 24.dp)) {
            items(have) { (origin, user) ->
                Row(Modifier.fillMaxWidth().heightIn(min = 60.dp).padding(start = 16.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                    Column(Modifier.weight(1f)) {
                        Text(origin, style = type.bodyLarge.copy(textDirection = TextDirection.Ltr))
                        Text(user, style = type.bodySmall, color = colors.onSurfaceVariant)
                    }
                    Act(Icons.Delete, stringResource(R.string.delete), tint = colors.onSurfaceVariant) { go.call("remove_site_login", "origin" to origin) { turn++ } }
                }
            }
        }
    }
    if (adding) {
        var site by remember { mutableStateOf("") }
        var user by remember { mutableStateOf("") }
        var password by remember { mutableStateOf("") }
        AlertDialog(
            { adding = false },
            modifier = Modifier.ids(),
            containerColor = colors.surfaceContainerHigh,
            title = { Text(stringResource(R.string.login_add), style = type.titleLarge) },
            text = {
                Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(stringResource(R.string.logins_explained), style = type.bodyMedium, color = colors.onSurfaceVariant)
                    Field(site, { site = it }, stringResource(R.string.login_site), "login-site", hint = "https://")
                    Field(user, { user = it }, stringResource(R.string.add_user), "login-user")
                    Field(password, { password = it }, stringResource(R.string.add_password), "login-password", secret = true)
                }
            },
            dismissButton = { Plain(stringResource(R.string.cancel)) { adding = false } },
            confirmButton = {
                Plain(stringResource(R.string.save), Modifier.testTag("login-save"), enabled = site.isNotBlank() && user.isNotBlank(), color = volt.accentText) {
                    adding = false
                    val address = site.trim().let { if ("://" in it) it else "https://$it" }
                    go.call("set_site_login", "url" to address, "username" to user, "password" to password) { turn++ }
                }
            },
        )
    }
}

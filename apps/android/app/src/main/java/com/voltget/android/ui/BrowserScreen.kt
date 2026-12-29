// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import android.app.Activity
import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.view.ViewGroup
import androidx.activity.compose.BackHandler
import androidx.activity.compose.LocalActivity
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.MutableState
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.focus.focusTarget
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.text.style.TextDirection
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.voltget.android.R
import com.voltget.android.core.Engine
import com.voltget.android.core.Page
import com.voltget.android.core.Prefs
import org.json.JSONArray

@Composable
fun BrowserScreen(state: BrowserState, bottom: Dp, low: Boolean) {
    val context = LocalContext.current
    // Focus goes to the page, not nowhere: with a keyboard Android gives a lost focus back to the first field, the address.
    val page = remember { FocusRequester() }
    val tab = state.tab
    val edit = remember(tab) { mutableStateOf<TextFieldValue?>(null) }
    var editing by edit
    var tabs by remember { mutableStateOf(false) }

    val files = rememberLauncherForActivityResult(ActivityResultContracts.StartActivityForResult()) { r ->
        val data = r.data?.takeIf { r.resultCode == Activity.RESULT_OK }
        val clip = data?.clipData
        state.picked(if (clip != null) Array(clip.itemCount) { clip.getItemAt(it).uri } else data?.data?.let { arrayOf(it) })
    }
    DisposableEffect(state) {
        state.pickFiles = { intent ->
            try {
                files.launch(intent)
                true
            } catch (_: ActivityNotFoundException) {
                false
            }
        }
        onDispose {
            state.pickFiles = null
            // Of the tab shown now: the effect itself is as old as the screen.
            state.tab.view?.onPause()
        }
    }
    SideEffect { state.typing = editing != null }
    BackHandler(state.canBack || editing != null) { if (editing != null) page.requestFocus() else state.back() }

    Column(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Top)).padding(bottom = bottom)) {
        val onGo: (String) -> Unit = {
            page.requestFocus()
            state.load(it)
        }
        // Before any page the address stands under the place's name (v08); over a page it is a line of 52 dp (r21-08).
        // The browser's menu is the brand bar's; in a low window, where that bar is away, it is here.
        if (tab.url.isEmpty() && !low) {
            PageHead(stringResource(R.string.nav_browser)) { TabsButton(state.tabs.size) { tabs = true } }
            Address(tab, edit, Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, top = 8.dp, bottom = 8.dp), home = true, onGo)
        } else Row(Modifier.fillMaxWidth().heightIn(min = 52.dp).padding(start = 12.dp, end = 4.dp), horizontalArrangement = Arrangement.spacedBy(4.dp), verticalAlignment = Alignment.CenterVertically) {
            Address(tab, edit, Modifier.weight(1f).padding(end = if (editing == null) 0.dp else 8.dp), home = false, onGo)
            if (editing == null) {
                TabsButton(state.tabs.size) { tabs = true }
                if (low) BrowserMenu(state)
            }
        }
        state.go.refreshing?.let { r ->
            Row(Modifier.fillMaxWidth().background(colors.primaryContainer).padding(start = 16.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                Text(stringResource(R.string.refresh_in_browser, r.name), Modifier.weight(1f).padding(vertical = 10.dp), style = type.bodySmall, color = colors.onPrimaryContainer)
                Plain(stringResource(R.string.cancel), color = colors.onPrimaryContainer) { state.go.refreshing = null }
            }
        }
        Box(Modifier.fillMaxSize().focusRequester(page).focusTarget()) {
            val typed = editing?.text.orEmpty()
            when {
                tab.url.isEmpty() -> Start(state)
                else -> key(tab.id, tab.view == null && tab.kept == null) {
                    // Clipped: a WebView paints its background over its neighbours otherwise, the address among them.
                    AndroidView({ state.attach(tab, it).also { v -> (v.parent as? ViewGroup)?.removeView(v) } }, Modifier.fillMaxSize().clipToBounds().testTag("page"))
                }
            }
            if (editing != null && typed != tab.url) Suggestions(state, typed) {
                page.requestFocus()
                state.load(it)
            }
            if (tab.progress < 100 && tab.url.isNotEmpty()) LinearProgressIndicator({ tab.progress / 100f }, Modifier.fillMaxWidth(), color = colors.primary, trackColor = volt.track)
        }
    }

    if (tabs) TabsSheet(state) { tabs = false }
    state.held?.let { HeldSheet(it, state) }
    state.signIn?.let { s ->
        LoginDialog({ state.answerSignIn(null, null) }, stringResource(R.string.browser_sign_in, Format.ltr(s.host))) { u, p -> state.answerSignIn(u, p) }
    }
}

/**
 * The field works on [edit] itself, not on what it was when the field was drawn: a keyboard may put in a word and press
 * Go before the next drawing, and the page would be the one of the text before.
 */
@Composable
private fun Address(tab: Tab, edit: MutableState<TextFieldValue?>, modifier: Modifier, home: Boolean, onGo: (String) -> Unit) {
    val editing = edit.value
    val shape = RoundedCornerShape(6.dp)
    val framed = home || editing != null
    Row(
        modifier.heightIn(min = if (home) 44.dp else 40.dp).background(if (framed) volt.input else volt.panel, shape)
            .then(if (framed) Modifier.border(if (editing != null) 2.dp else 1.dp, if (editing != null) colors.onSurface else colors.outline, shape) else Modifier).padding(start = 12.dp),
        horizontalArrangement = Arrangement.spacedBy(if (home) 10.dp else 8.dp), verticalAlignment = Alignment.CenterVertically,
    ) {
        if (tab.private) Icon(Icons.Private, stringResource(R.string.browser_private), Modifier.size(16.dp), tint = volt.accentText)
        if (home) Icon(Icons.Search, null, Modifier.size(18.dp))
        else if (editing == null && tab.url.isNotEmpty()) {
            val secure = tab.url.startsWith("https:")
            Icon(if (secure) Icons.Lock else Icons.Alert, stringResource(if (secure) R.string.browser_secure else R.string.browser_insecure), Modifier.size(15.dp), tint = if (secure) colors.onSurface else volt.warn)
        }
        val hint = stringResource(R.string.browser_hint)
        val style = r21(if (home) 15.0 else 14.0, 20.0)
        Box(Modifier.weight(1f), contentAlignment = Alignment.CenterStart) {
            val value = editing ?: TextFieldValue(shownAddress(tab.url))
            if (value.text.isEmpty()) OneLine(hint, style = style.copy(color = volt.textTertiary), least = 11.sp)
            BasicTextField(
                value, { if (edit.value != null) edit.value = it },
                // The whole height answers to a finger, not the letters alone.
                Modifier.fillMaxWidth().testTag("address").semantics { contentDescription = hint }.onFocusChanged {
                    edit.value = if (it.isFocused) edit.value ?: TextFieldValue(tab.url, TextRange(0, tab.url.length)) else null
                },
                singleLine = true,
                textStyle = style.copy(color = colors.onSurface, textDirection = TextDirection.ContentOrLtr),
                cursorBrush = SolidColor(colors.onSurface),
                keyboardOptions = KeyboardOptions(KeyboardCapitalization.None, autoCorrectEnabled = false, keyboardType = KeyboardType.Uri, imeAction = ImeAction.Go),
                keyboardActions = KeyboardActions(onGo = { onGo(edit.value?.text.orEmpty()) }),
                decorationBox = { Box(Modifier.heightIn(min = 40.dp), contentAlignment = Alignment.CenterStart) { it() } },
            )
        }
        if (editing != null && editing.text.isNotEmpty()) Box(Modifier.size(44.dp, 40.dp).clickable(role = Role.Button) { edit.value = TextFieldValue("") }, contentAlignment = Alignment.Center) {
            Icon(Icons.Close, stringResource(R.string.clear_text), Modifier.size(16.dp), tint = colors.onSurfaceVariant)
        } else Spacer(Modifier.size(4.dp))
    }
}

/**
 * An address as the bar shows it: the site and the path. A name and password written before the site are left out, so
 * that nothing stands in the site's place, and the path stays as it is encoded.
 */
internal fun shownAddress(url: String): String {
    if (url.isEmpty()) return ""
    val site = host(url)
    val path = if (site == url) "" else runCatching { java.net.URI(url).let { u -> (if (u.port > 0) ":${u.port}" else "") + u.rawPath.orEmpty() } }.getOrDefault("")
    return site + path.trimEnd('/')
}

@Composable
private fun TabsButton(count: Int, onClick: () -> Unit) {
    val said = pluralStringResource(R.plurals.browser_tabs_open, count, count)
    IconButton(onClick, Modifier.size(44.dp, 48.dp).testTag("tabs").semantics { contentDescription = said }) { Icon(Icons.Tabs, null, Modifier.size(20.dp)) }
}

/** What can be done with the page and the browser: in the brand bar while the browser is shown. */
@Composable
fun BrowserMenu(state: BrowserState) {
    val context = LocalContext.current
    val prefs = remember { Prefs.of(context) }
    val changed by prefs.changes.collectAsStateWithLifecycle()
    val marks by state.data.bookmarks.collectAsStateWithLifecycle()
    val tab = state.tab
    val page = tab.url.isNotEmpty()
    var open by remember { mutableStateOf(false) }
    Box {
        Act(Icons.More, stringResource(R.string.more), Modifier.testTag("browser-more"), size = 20.dp) { open = true }
        Menu(open, { open = false }) {
            val item: @Composable (Int, Boolean, Boolean?, () -> Unit) -> Unit = { label, on, checked, act ->
                DropdownMenuItem(
                    { Text(stringResource(label), Modifier.padding(vertical = 4.dp), style = r21(15.0, 20.0)) }, { open = false; act() }, enabled = on,
                    trailingIcon = if (checked == true) { { Icon(Icons.Check, null, Modifier.size(18.dp), tint = volt.accentText) } } else null,
                    modifier = if (checked != null) Modifier.semantics { selected = checked } else Modifier,
                )
            }
            if (page) {
                item(R.string.back, tab.canBack, null) { state.back() }
                item(R.string.browser_forward, tab.canForward, null) { tab.view?.goForward() }
                if (tab.progress < 100) item(R.string.browser_stop, true, null) { tab.view?.stopLoading() } else item(R.string.browser_reload, true, null) { tab.view?.reload() }
                HorizontalDivider(color = volt.subtle)
            }
            item(R.string.browser_new_tab, true, null) { state.open() }
            if (state.canPrivate) item(R.string.browser_private_tab, true, null) { state.open(private = true) }
            HorizontalDivider(color = volt.subtle)
            val marked = marks.any { it.url == tab.url }
            item(if (marked) R.string.browser_bookmark_remove else R.string.browser_bookmark_add, page, null) { state.data.mark(Page(tab.url, tab.title)) }
            item(R.string.browser_bookmarks, true, null) { state.go.open("bookmarks") }
            item(R.string.browser_history, true, null) { state.go.open("history") }
            HorizontalDivider(color = volt.subtle)
            if (page) {
                item(R.string.share, true, null) { context.startActivity(Intent.createChooser(Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, tab.url), null)) }
                item(R.string.browser_desktop, true, tab.desktop) { state.setDesktop(!tab.desktop) }
            }
            val block = remember(changed) { prefs.blockAds }
            item(R.string.browser_block_ads, true, block) { prefs.blockAds = !block; tab.view?.reload() }
            item(R.string.browser_clear, true, null) { state.clear() }
        }
    }
}

/** Before any page (v08): what is open, what the person keeps and where they were, then how pages are shown. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun Start(state: BrowserState) {
    val context = LocalContext.current
    val marks by state.data.bookmarks.collectAsStateWithLifecycle()
    val history by state.data.history.collectAsStateWithLifecycle()
    if (state.tab.private) return Message(null, stringResource(R.string.browser_private), stringResource(R.string.browser_private_explained))
    val prefs = remember { Prefs.of(context) }
    val changed by prefs.changes.collectAsStateWithLifecycle()
    val recent = remember(history) { history.distinctBy { host(it.url) }.take(12) }
    val open = state.tabs.filter { it.url.isNotEmpty() }
    var part by rememberSaveable { mutableIntStateOf(if (open.isNotEmpty()) 0 else if (marks.isNotEmpty() || recent.isEmpty()) 1 else 2) }
    var engine by remember { mutableStateOf(false) }
    LazyColumn(Modifier.fillMaxSize().testTag("start"), contentPadding = PaddingValues(bottom = 24.dp)) {
        item {
            FlowRow(Modifier.padding(horizontal = 16.dp, vertical = 4.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Chip(stringResource(R.string.browser_tabs), part == 0, count = Format.count(context, open.size)) { part = 0 }
                Chip(stringResource(R.string.browser_bookmarks), part == 1, count = Format.count(context, marks.size)) { part = 1 }
                Chip(stringResource(R.string.browser_history), part == 2) { part = 2 }
            }
        }
        when (part) {
            0 -> if (open.isEmpty()) item { Hint(R.string.browser_start) } else items(open, key = { it.id }) { t ->
                PageRow(Page(t.url, t.title), if (t.private) Icons.Private else Icons.Browser, { Act(Icons.Close, stringResource(R.string.close), tint = colors.onSurfaceVariant) { state.close(t) } }) { state.show(t) }
            }
            1 -> if (marks.isEmpty()) item { Hint(R.string.browser_no_bookmarks) } else {
                items(marks.take(12)) { PageRow(it, Icons.Browser) { state.load(it.url) } }
                if (marks.size > 12) item { All { state.go.open("bookmarks") } }
            }
            else -> if (recent.isEmpty()) item { Hint(R.string.browser_no_history) } else {
                items(recent) { PageRow(it, Icons.Clock) { state.load(it.url) } }
                item { All { state.go.open("history") } }
            }
        }
        item { SectionTitle(stringResource(R.string.browser_here)) }
        item {
            val search = Search.of(remember(changed) { prefs.search }).label
            val logins = loginCount()
            val measure = rememberTextMeasurer()
            // The switches and the values share one column, as wide as the widest of them.
            val wide = with(LocalDensity.current) { maxOf(40.dp, listOf(search, logins).maxOf { measure.measure(it, Type21.text, maxLines = 1).size.width }.toDp() + 1.dp) }.coerceAtMost(180.dp)
            val ads = remember(changed) { prefs.blockAds }
            Column(Modifier.padding(horizontal = 16.dp).padding(top = 4.dp)) {
                Kept(stringResource(R.string.browser_block_ads), wide, Modifier.toggleable(ads, role = Role.Switch) { prefs.blockAds = it }.testTag("start-block-ads")) { Toggle(ads) }
                Kept(stringResource(R.string.browser_desktop), wide, Modifier.toggleable(state.tab.desktop, role = Role.Switch) { state.setDesktop(it) }.testTag("start-desktop")) { Toggle(state.tab.desktop) }
                Kept(stringResource(R.string.set_search), wide, Modifier.clickable(role = Role.Button) { engine = true }.testTag("start-search")) { Text(search, style = Type21.text, maxLines = 1, overflow = TextOverflow.Ellipsis) }
                Kept(stringResource(R.string.logins), wide, Modifier.clickable(role = Role.Button) { state.go.open("logins") }.testTag("start-logins")) { Text(logins, style = Type21.text, maxLines = 1, overflow = TextOverflow.Ellipsis) }
            }
        }
    }
    if (engine) Choose(stringResource(R.string.set_search), Search.entries.map { it to it.label }, Search.of(prefs.search), { engine = false }) { prefs.search = it.name }
}

/** One line of "On this device" (v08): its name, its value beside it, a hairline under both. */
@Composable
private fun Kept(name: String, wide: Dp, modifier: Modifier, value: @Composable () -> Unit) = Column(modifier) {
    Row(Modifier.fillMaxWidth().heightIn(min = 47.dp), horizontalArrangement = Arrangement.spacedBy(12.dp), verticalAlignment = Alignment.CenterVertically) {
        Text(name, Modifier.weight(1f), style = Type21.text, color = colors.onSurfaceVariant)
        Box(Modifier.width(wide)) { value() }
    }
    HorizontalDivider(color = volt.subtle)
}

/** For how many sites a sign-in is kept. */
@Composable
internal fun loginCount(): String {
    val count by produceState(0) { value = runCatching { (Engine.call("site_logins") as? JSONArray)?.length() }.getOrNull() ?: 0 }
    return if (count == 0) stringResource(R.string.set_proxy_none) else pluralStringResource(R.plurals.sites_count, count, Format.count(LocalContext.current, count))
}

@Composable
private fun Hint(text: Int) = Text(stringResource(text), Modifier.padding(horizontal = 16.dp, vertical = 16.dp), style = type.bodyMedium, color = colors.onSurfaceVariant)

@Composable
private fun All(onClick: () -> Unit) = Plain(stringResource(R.string.filter_all), Modifier.padding(horizontal = 4.dp), color = volt.accentText, onClick = onClick)

@Composable
private fun Suggestions(state: BrowserState, typed: String, onGo: (String) -> Unit) {
    val found = remember(typed) { state.data.suggest(typed) }
    if (found.isEmpty()) return
    Surface(Modifier.fillMaxWidth(), color = volt.raised, contentColor = colors.onSurface, shadowElevation = 4.dp) {
        Column { for (p in found) PageRow(p, Icons.Clock) { onGo(p.url) } }
    }
}

@Composable
fun PageRow(p: Page, icon: ImageVector, trailing: (@Composable () -> Unit)? = null, onClick: () -> Unit) {
    Column {
        Row(Modifier.fillMaxWidth().clickable(onClick = onClick).heightIn(min = 59.dp).padding(start = 16.dp, end = if (trailing == null) 16.dp else 0.dp, top = 6.dp, bottom = 6.dp), verticalAlignment = Alignment.CenterVertically) {
            Icon(icon, null, Modifier.padding(end = 14.dp).size(20.dp), tint = colors.onSurfaceVariant)
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(1.dp)) {
                Text(p.label, style = Type21.setting, maxLines = 1, overflow = TextOverflow.Ellipsis)
                Text(host(p.url), style = Type21.small.copy(textDirection = TextDirection.Ltr, textAlign = startOfScreen()), color = colors.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis)
            }
            trailing?.invoke()
        }
        HorizontalDivider(color = volt.subtle)
    }
}

/** Bookmarks or history, whole. */
@Composable
fun PagesScreen(state: BrowserState, history: Boolean, bottom: Dp) {
    val list by (if (history) state.data.history else state.data.bookmarks).collectAsStateWithLifecycle()
    Column(Modifier.fillMaxSize()) {
        PageHead(stringResource(if (history) R.string.browser_history else R.string.browser_bookmarks), state.go::back)
        if (list.isEmpty()) return@Column Message(null, null, stringResource(if (history) R.string.browser_no_history else R.string.browser_no_bookmarks))
        LazyColumn(
            Modifier.fillMaxSize().testTag("pages"),
            contentPadding = PaddingValues(bottom = bottom + 24.dp),
        ) {
            items(list) { p ->
                PageRow(p, if (history) Icons.Clock else Icons.Browser, { Act(Icons.Close, stringResource(R.string.delete), tint = colors.onSurfaceVariant) { if (history) state.data.forget(p) else state.data.mark(p) } }) { state.go.browse(p.url) }
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun TabsSheet(state: BrowserState, onDone: () -> Unit) {
    BottomSheet(onDone) {
        Column(Modifier.fillMaxWidth().navigationBarsPadding()) {
            Row(Modifier.padding(start = 16.dp, end = 8.dp), verticalAlignment = Alignment.CenterVertically) {
                Text(stringResource(R.string.browser_tabs), Modifier.weight(1f).semantics { heading() }, style = r21(18.0, 24.0, 650, -.01))
                Plain(stringResource(R.string.browser_close_all), color = colors.onSurfaceVariant) { state.closeAll(); onDone() }
            }
            LazyColumn(Modifier.weight(1f, fill = false).padding(vertical = 8.dp)) {
                items(state.tabs, key = { it.id }) { t ->
                    val here = t === state.tab
                    Row(
                        Modifier.fillMaxWidth().clickable { state.show(t); onDone() }.background(if (here) volt.selected else Color.Transparent).semantics { selected = here }.heightIn(min = 60.dp).padding(start = 16.dp, end = 8.dp),
                        Arrangement.spacedBy(12.dp), Alignment.CenterVertically,
                    ) {
                        Icon(if (t.private) Icons.Private else Icons.Browser, if (t.private) stringResource(R.string.browser_private) else null, Modifier.size(20.dp), tint = if (t.private) volt.accentText else colors.onSurfaceVariant)
                        Column(Modifier.weight(1f)) {
                            Text(t.label.ifEmpty { stringResource(R.string.browser_new_tab) }, style = type.bodyLarge, maxLines = 1, overflow = TextOverflow.Ellipsis)
                            if (t.url.isNotEmpty()) Text(host(t.url), style = type.bodySmall.copy(textDirection = TextDirection.Ltr), color = colors.onSurfaceVariant, maxLines = 1)
                        }
                        Act(Icons.Close, stringResource(R.string.close), Modifier.testTag("tab-close-${t.id}"), tint = colors.onSurfaceVariant) { state.close(t) }
                    }
                }
            }
            Row(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 12.dp), Arrangement.spacedBy(12.dp)) {
                Primary(stringResource(R.string.browser_new_tab), Modifier.weight(1f).testTag("tab-new"), icon = Icons.Add) { state.open(); onDone() }
                if (state.canPrivate) Outlined(stringResource(R.string.browser_private_tab), Modifier.weight(1f).testTag("tab-private")) { state.open(private = true); onDone() }
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun HeldSheet(h: BrowserState.Held, state: BrowserState) {
    val context = LocalContext.current
    val done = { state.held = null }
    BottomSheet(done) {
        Column(Modifier.fillMaxWidth().navigationBarsPadding().padding(bottom = 12.dp)) {
            Text((h.link ?: h.image).orEmpty(), Modifier.padding(horizontal = 16.dp, vertical = 8.dp).widthIn(max = 600.dp), style = type.bodySmall.copy(textDirection = TextDirection.Ltr), color = colors.onSurfaceVariant, maxLines = 3, overflow = TextOverflow.Ellipsis)
            h.link?.let { link ->
                Choice(Icons.Downloads, R.string.browser_download_link, "held-link") { done(); state.takeLink(link) }
                Choice(Icons.Add, R.string.browser_open_new, "held-tab") { done(); state.open(link, state.tab.private) }
                if (state.canPrivate && !state.tab.private) Choice(Icons.Private, R.string.browser_open_private, "held-private") { done(); state.open(link, true) }
                Choice(Icons.Paste, R.string.copy_link, "held-copy") { done(); copyText(context, link); state.go.copied() }
            }
            h.image?.let { Choice(Icons.Picture, R.string.browser_download_image, "held-image") { done(); state.takeLink(it) } }
        }
    }
}

@Composable
private fun Choice(icon: ImageVector, label: Int, tag: String, onClick: () -> Unit) {
    Row(Modifier.fillMaxWidth().clickable(onClick = onClick).testTag(tag).heightIn(min = 56.dp).padding(horizontal = 16.dp), Arrangement.spacedBy(16.dp), Alignment.CenterVertically) {
        Icon(icon, null, Modifier.size(22.dp), tint = volt.accentText)
        Text(stringResource(label), style = type.bodyLarge)
    }
}

fun copyText(context: Context, text: String) = context.getSystemService(ClipboardManager::class.java).setPrimaryClip(ClipData.newPlainText(null, text))

/** What a page shows over the whole screen, over everything of the app's. */
@Composable
fun FullScreen(state: BrowserState) {
    val view = state.full ?: return
    val window = LocalActivity.current?.window
    DisposableEffect(view) {
        val bars = window?.let { WindowCompat.getInsetsController(it, it.decorView) }
        bars?.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        bars?.hide(WindowInsetsCompat.Type.systemBars())
        onDispose { bars?.show(WindowInsetsCompat.Type.systemBars()) }
    }
    BackHandler { state.leaveFull() }
    key(view) { AndroidView({ view.also { (it.parent as? ViewGroup)?.removeView(it) } }, Modifier.fillMaxSize().background(Color.Black)) }
}

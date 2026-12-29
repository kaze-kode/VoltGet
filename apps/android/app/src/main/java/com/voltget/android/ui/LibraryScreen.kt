// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.Icon
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.voltget.android.R
import com.voltget.android.core.Download
import com.voltget.android.core.Engine
import com.voltget.android.core.State
import com.voltget.android.core.Storage
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/**
 * Library (v16): the finished downloads of the list by what they are, with how many and how large, the latest of them,
 * and the room where they are saved. A tap opens a file; the rest is in its menu.
 */
@Composable
fun LibraryScreen(go: Go, bottom: Dp) {
    val context = LocalContext.current
    val all by Engine.downloads.collectAsStateWithLifecycle()
    val settings by Engine.settings.collectAsStateWithLifecycle()
    val defaultDir by Engine.defaultDir.collectAsStateWithLifecycle()
    val files = remember(all) { all.values.filter { it.state == State.Completed }.sortedByDescending { it.id } }
    var kind by rememberSaveable { mutableStateOf<Kind?>(null) }
    BackHandler(kind != null) { kind = null }
    val folder = settings.downloadDir ?: defaultDir
    val room by produceState<Pair<Long, Long>?>(null, folder, files.size) { value = withContext(Dispatchers.IO) { Storage.room(folder) } }

    Column(Modifier.fillMaxSize()) {
        PageHead(stringResource(kind?.label ?: R.string.nav_library), if (kind != null) { { kind = null } } else null)
        Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            Text(stringResource(if (files.isEmpty()) R.string.empty_finished else R.string.library_explained), Modifier.weight(1f), style = r21(13.0, 18.0), color = colors.onSurfaceVariant)
            Act(Icons.Search, stringResource(R.string.search), Modifier.testTag("library-search"), size = 19.dp) { go.find(Filter.Completed, kind) }
            Act(Icons.Funnel, stringResource(R.string.filter), Modifier.testTag("library-filter"), size = 19.dp) { go.find(Filter.Completed, kind, true) }
        }
        LazyColumn(Modifier.fillMaxSize().testTag("library"), contentPadding = PaddingValues(bottom = bottom + 24.dp)) {
            if (kind == null) {
                val groups = files.groupBy { Kind.of(it) }
                items(Kind.entries.filter { it in groups }, key = { "kind-${it.name}" }) { k ->
                    val mine = groups.getValue(k)
                    Row(
                        Modifier.fillMaxWidth().clickable { kind = k }.testTag("library-${k.name}").heightIn(min = 60.dp).padding(horizontal = 16.dp, vertical = 8.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Icon(k.icon, null, Modifier.size(24.dp), tint = colors.onSurfaceVariant)
                        Column(Modifier.weight(1f).padding(horizontal = 16.dp)) {
                            Text(stringResource(k.label), style = type.titleSmall)
                            Text(
                                pluralStringResource(R.plurals.statistics_files, mine.size, Format.count(context, mine.size)) + " · " + Format.size(context, mine.sumOf { it.total ?: it.done }),
                                style = type.bodySmall.tabular, color = colors.onSurfaceVariant,
                            )
                        }
                        Icon(Icons.Chevron, null, Modifier.size(20.dp), tint = colors.onSurfaceVariant)
                    }
                }
                if (files.isNotEmpty()) item { SectionTitle(stringResource(R.string.browser_recent)) }
                items(files.take(6), key = { it.id }) { LibraryRow(it, go) }
                item { Room(Storage.shown(folder), settings.categoryFolders, room) }
            } else {
                items(files.filter { Kind.of(it) == kind }, key = { it.id }) { LibraryRow(it, go) }
            }
        }
    }
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun LibraryRow(d: Download, go: Go) {
    val context = LocalContext.current
    var menu by remember { mutableStateOf(false) }
    var asking by remember { mutableStateOf(false) }
    Row(
        Modifier.fillMaxWidth().combinedClickable(onClickLabel = stringResource(R.string.open), onLongClickLabel = stringResource(R.string.more), onLongClick = { menu = true }) { go.open(d) }
            .testTag("library-file-${d.id}").heightIn(min = 60.dp).padding(start = 16.dp, end = 4.dp, top = 6.dp, bottom = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(Kind.of(d).icon, null, Modifier.size(24.dp), tint = colors.onSurfaceVariant)
        Column(Modifier.weight(1f).padding(horizontal = 16.dp)) {
            FileName(d.name.ifEmpty { d.url }, type.titleSmall)
            Text(
                listOfNotNull(Format.size(context, d.total ?: d.done), d.createdAt.takeIf { it > 0 }?.let { Format.day(context, it) }).joinToString(" · "),
                style = type.bodySmall.tabular, color = colors.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis,
            )
        }
        Box {
            Act(Icons.More, stringResource(R.string.more), Modifier.testTag("library-more-${d.id}"), tint = colors.onSurfaceVariant) { menu = true }
            Menu(menu, { menu = false }) {
                val item: @Composable (androidx.compose.ui.graphics.vector.ImageVector, Int, () -> Unit) -> Unit = { icon, label, act ->
                    DropdownMenuItem({ Text(stringResource(label), Modifier.padding(vertical = 8.dp), style = type.bodyLarge) }, { menu = false; act() }, leadingIcon = { Icon(icon, null, Modifier.size(20.dp)) })
                }
                item(Icons.Open, R.string.open) { go.open(d) }
                item(Icons.Share, R.string.share) { Storage.share(context, d.path) }
                item(Icons.Copy, R.string.save_copy) { go.saveCopy(d) }
                item(Icons.Folder, R.string.open_folder) { go.openFolder(d) }
                item(Icons.Doc, R.string.properties) { go.details(d.id) }
                item(Icons.Delete, R.string.delete_file) { asking = true }
            }
        }
    }
    if (asking) Ask(
        stringResource(R.string.delete_question), stringResource(R.string.delete_explained, d.name), stringResource(R.string.delete_file), danger = true, onDismiss = { asking = false },
    ) { go.call("remove", "id" to d.id, "deleteFile" to true) }
}

/** Where files are saved, and how much of it is free, as the device says. */
@Composable
private fun Room(folder: String, sorted: Boolean, room: Pair<Long, Long>?) {
    val context = LocalContext.current
    val v = volt
    val rtl = LocalLayoutDirection.current == LayoutDirection.Rtl
    Column(Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 20.dp).semantics(mergeDescendants = true) {}.lineLength()) {
        Text(Format.ltr(folder) + if (sorted) " · " + stringResource(R.string.library_sorted) else "", style = type.bodyMedium, color = colors.onSurfaceVariant)
        if (room == null) return@Column
        val (free, whole) = room
        Canvas(Modifier.fillMaxWidth().padding(top = 8.dp).height(8.dp)) {
            val n = 24
            val gap = 2.dp.toPx()
            val w = (size.width - gap * (n - 1)) / n
            // Grey: how full the storage is belongs to the device, not to a download.
            val used = ((whole - free).toFloat() / whole * n).toInt().coerceIn(0, n)
            for (i in 0 until n) drawRoundRect(if (i < used) v.held else v.track, Offset(if (rtl) size.width - (i + 1) * w - i * gap else i * (w + gap), 0f), Size(w, size.height), CornerRadius(1.dp.toPx()))
        }
        Text(stringResource(R.string.room_free, Format.size(context, free), Format.size(context, whole)), Modifier.padding(top = 6.dp), style = type.bodySmall.tabular, color = colors.onSurfaceVariant)
    }
}

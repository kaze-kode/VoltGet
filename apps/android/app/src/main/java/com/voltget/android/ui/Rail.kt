// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.PlainTooltip
import androidx.compose.material3.Text
import androidx.compose.material3.TooltipBox
import androidx.compose.material3.TooltipDefaults
import androidx.compose.material3.rememberTooltipState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.graphics.vector.addPathNodes
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.role
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import com.voltget.android.R
import kotlinx.coroutines.launch

/** The approved V-bolt, as in the launcher icon (assets/brand/voltget-symbol.svg). Never recoloured but by theme ink. */
val Mark: ImageVector = ImageVector.Builder("mark", 26.4.dp, 22.dp, 712.05f, 589.3f)
    .addGroup(translationX = 7.372f, translationY = -52.137f)
    .addPath(addPathNodes("M0,61L268,506L227,506L349,635L469,506L438,506L637,237L545,237L697,61L508,61L375,328L461,328L342,506L339,381L187,61Z"), fill = SolidColor(Color.Black))
    .clearGroup()
    .build()

/** One place the rail leads to. [count] is shown under the icon; [alarm] colours it as a failure. */
class Stop(val key: String, val icon: ImageVector, val label: String, val count: Int? = null, val alarm: Boolean = false)

/**
 * The brand bar: the mark and the name, Add URL, and the list's menu, on the page's own colour, no line under it. 56 dp; on a
 * tablet 60 dp with search beside Add URL (r21-10); on a phone on its side 48 dp with the total speed (r21-16).
 */
@Composable
fun AppBar(onAdd: () -> Unit, narrow: Boolean, height: Dp, onSearch: (() -> Unit)?, middle: @Composable () -> Unit = {}, menu: @Composable () -> Unit) {
    val tablet = height == 60.dp
    val low = height == 48.dp
    Row(
        Modifier.fillMaxWidth().windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Top + WindowInsetsSides.Horizontal)).height(height).padding(start = if (tablet) 20.dp else 16.dp, end = if (tablet) 8.dp else 4.dp),
        horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically,
    ) {
        val mark = if (tablet) 24.dp else if (low) 20.dp else 22.dp
        Icon(Mark, null, Modifier.size(mark * 1.2f, mark), tint = colors.primary)
        // With very large letters the mark alone says it, so that Add URL and the menu keep their room.
        if (!largeLetters()) Text(stringResource(R.string.app_name), style = r21(if (tablet) 21.0 else if (low) 18.0 else 20.0, 24.0, 650, -.02), maxLines = 1, softWrap = false)
        Box(Modifier.weight(1f).padding(start = if (low) 6.dp else 0.dp)) { middle() }
        if (onSearch != null) Act(Icons.Search, stringResource(R.string.search), Modifier.testTag("search"), size = 21.dp, onClick = onSearch)
        val edge = RoundedCornerShape(6.dp)
        Row(
            Modifier.clip(edge).background(colors.primary).border(1.dp, volt.accentEdge, edge).clickable(role = Role.Button, onClick = onAdd).testTag("add").heightIn(min = 36.dp).padding(horizontal = 13.dp, vertical = 4.dp),
            horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically,
        ) {
            Icon(Icons.Add, null, Modifier.size(17.dp), tint = colors.onPrimary)
            Text(stringResource(if (narrow) R.string.add_short else R.string.add_url), style = r21(14.0, 18.0, 650), color = colors.onPrimary, maxLines = 1, softWrap = false)
        }
        menu()
    }
}

/**
 * The Windows app's left rail, at a phone's width: 64 dp of the panel colour, an icon over a count for each list, then
 * the other places. Every item is 64 x 48 dp at least; the name is said by TalkBack and shown by a long press.
 * [reduced] keeps All, Active and Failed and puts the rest and Settings under More, for a short window (a phone on its
 * side, or a small one).
 */
@OptIn(ExperimentalMaterial3Api::class, ExperimentalFoundationApi::class)
@Composable
fun Rail(lists: List<Stop>, places: List<Stop>, selected: String?, reduced: Boolean, onGo: (String) -> Unit) {
    val few = setOf("All", "Active", "Failed")
    val shown = if (reduced) lists.filter { it.key in few } else lists
    val there = if (reduced) places.filter { it.key != "Settings" } else places
    val hidden = if (reduced) (lists - shown.toSet()) + (places - there.toSet()) else emptyList()
    Column(
        Modifier.fillMaxHeight().width(64.dp).background(volt.panel).verticalScroll(rememberScrollState()).padding(vertical = 4.dp).testTag("rail"),
        horizontalAlignment = Alignment.CenterHorizontally,
    ) {
        for (s in shown) RailItem(s, s.key == selected, onGo)
        Spacer(Modifier.height(12.dp))
        for (s in there) {
            // Where to find files, then how VoltGet behaves.
            if (s.key == "When" && !reduced) Spacer(Modifier.height(12.dp))
            RailItem(s, s.key == selected, onGo)
        }
        if (hidden.isNotEmpty()) {
            var open by remember { mutableStateOf(false) }
            Box {
                RailItem(Stop("more", Icons.More, stringResource(R.string.more)), hidden.any { it.key == selected }, { open = true })
                Menu(open, { open = false }) {
                    for (s in hidden) DropdownMenuItem(
                        { Text(s.label, style = r21(15.0, 20.0)) },
                        { open = false; onGo(s.key) }, Modifier.testTag(navTag(s.key)), leadingIcon = { Icon(s.icon, null, Modifier.size(18.dp), tint = colors.onSurfaceVariant) },
                        trailingIcon = s.count?.let { n -> { Text(Format.count(LocalContext.current, n), style = r21(15.0, 20.0), color = volt.textTertiary) } },
                    )
                }
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class, ExperimentalFoundationApi::class)
@Composable
private fun RailItem(s: Stop, on: Boolean, onGo: (String) -> Unit) {
    val tip = rememberTooltipState()
    val scope = rememberCoroutineScope()
    val said = s.count?.let { "${s.label}, $it" } ?: s.label
    TooltipBox(TooltipDefaults.rememberPlainTooltipPositionProvider(), { PlainTooltip { Text(s.label) } }, tip) {
        Box(
            Modifier.width(64.dp).heightIn(min = 48.dp)
                .combinedClickable(onLongClick = { scope.launch { tip.show() } }) { onGo(s.key) }
                .semantics { role = Role.Tab; selected = on; contentDescription = said }
                .testTag(navTag(s.key)),
            contentAlignment = Alignment.Center,
        ) {
            // The selected place: a 3 dp yellow mark on the screen's edge.
            if (on) Place(30.dp, Modifier.align(Alignment.CenterStart))
            Column(horizontalAlignment = Alignment.CenterHorizontally, verticalArrangement = Arrangement.spacedBy(1.dp)) {
                Icon(s.icon, null, Modifier.size(22.dp), tint = if (on) inkOfPlace() else colors.onSurfaceVariant)
                if (s.count != null) Text(
                    Format.count(LocalContext.current, s.count), style = r21(11.0, 12.0, 600), maxLines = 1, softWrap = false,
                    color = if (s.alarm && s.count > 0) volt.error else if (on) colors.onSurface else volt.textTertiary,
                )
            }
        }
    }
}

/** The yellow mark of the selected place, on the screen's edge: 3 dp, its inner corners round; on the light theme with a hairline. */
@Composable
private fun Place(height: Dp, modifier: Modifier) {
    val shape = RoundedCornerShape(topEnd = 2.dp, bottomEnd = 2.dp)
    Box(modifier.width(3.dp).height(height).background(colors.primary, shape).border(0.5.dp, volt.accentEdge, shape))
}

/** The selected place's icon: yellow on the dark theme, ink on the light one, where yellow cannot be read. */
@Composable
private fun inkOfPlace() = if (volt.accentText == colors.primary) colors.primary else colors.onSurface

/**
 * The tablet's labelled side panel (232 dp, r21-10): the same places as the rail, with their names and counts in a row, and
 * Volt Boost at its foot while it is on.
 */
@Composable
fun SidePanel(lists: List<Stop>, places: List<Stop>, selected: String?, boost: Boolean, onGo: (String) -> Unit, width: Dp = 232.dp) = Column(Modifier.fillMaxHeight().width(width).background(volt.panel).padding(8.dp)) {
    Column(Modifier.weight(1f).verticalScroll(rememberScrollState()).testTag("rail")) {
        @Composable
        fun row(s: Stop) {
            val on = s.key == selected
            Box(Modifier.fillMaxWidth().clip(RoundedCornerShape(6.dp)).background(if (on) volt.selected else Color.Transparent).clickable { onGo(s.key) }.semantics { role = Role.Tab; this.selected = on }.testTag(navTag(s.key))) {
                if (on) Place(28.dp, Modifier.align(Alignment.CenterStart))
                Row(Modifier.fillMaxWidth().heightIn(min = 48.dp).padding(horizontal = 12.dp), horizontalArrangement = Arrangement.spacedBy(12.dp), verticalAlignment = Alignment.CenterVertically) {
                    Icon(s.icon, null, Modifier.size(20.dp), tint = if (on) inkOfPlace() else colors.onSurfaceVariant)
                    Text(if (s.key == "All") stringResource(R.string.all_downloads) else s.label, Modifier.weight(1f), style = Type21.name, maxLines = 1, overflow = TextOverflow.Ellipsis)
                    if (s.count != null) Text(Format.count(LocalContext.current, s.count), style = r21(13.0, 18.0, 500), color = if (s.alarm && s.count > 0) volt.error else volt.textTertiary)
                }
            }
        }
        for (s in lists) row(s)
        Spacer(Modifier.height(12.dp))
        for (s in places) {
            if (s.key == "When") Spacer(Modifier.height(12.dp))
            row(s)
        }
    }
    // Only what is set: both networks may carry a download.
    if (boost) Row(Modifier.padding(horizontal = 12.dp, vertical = 10.dp), horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
        Icon(Icons.Bolt, null, Modifier.size(14.dp), tint = colors.onSurfaceVariant)
        Text(stringResource(R.string.volt_boost) + " · " + kindName("wifi") + " + " + kindName("mobile"), style = Type21.note, color = colors.onSurfaceVariant)
    }
}

/** The all-downloads list keeps the tag the tests and the tour have always used. */
private fun navTag(key: String) = "nav-" + if (key == "All") "Downloads" else key

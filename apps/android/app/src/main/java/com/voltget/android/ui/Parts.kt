// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ColumnScope
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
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
import androidx.compose.foundation.layout.wrapContentWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.TextAutoSize
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.luminance
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.layout.Layout
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.testTagsAsResourceId
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.text.style.Hyphens
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextDirection
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Constraints
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.TextUnit
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.DialogWindowProvider
import androidx.core.view.WindowCompat
import com.voltget.android.R

@Composable
fun Act(icon: ImageVector, label: String, modifier: Modifier = Modifier, enabled: Boolean = true, tint: Color = colors.onSurface, size: Dp = 22.dp, onClick: () -> Unit) {
    IconButton(onClick, modifier.size(48.dp), enabled = enabled) { Icon(icon, label, Modifier.size(size), tint = if (enabled) tint else volt.disabled) }
}

/**
 * A page's top (r21, `.R-ph`): 52 dp, the way back, the name, and what it can do, at the end. The name stands 9 dp under
 * the icons' middle, as in the approved drawings.
 */
@Composable
fun PageHead(title: String, onBack: (() -> Unit)? = null, actions: @Composable RowScope.() -> Unit = {}) {
    Row(
        Modifier
            .fillMaxWidth()
            .windowInsetsPadding(WindowInsets.safeDrawing.only(WindowInsetsSides.Top))
            .heightIn(min = 52.dp)
            .padding(start = if (onBack == null) 16.dp else 0.dp, end = 12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (onBack != null) Act(Icons.Back, stringResource(R.string.back), Modifier.testTag("page-back"), onClick = onBack)
        PageTitle(title, Modifier.weight(1f).padding(start = if (onBack == null) 0.dp else 2.dp))
        actions()
    }
}

@Composable
fun PageTitle(title: String, modifier: Modifier = Modifier) =
    Text(title, modifier.padding(top = 18.dp).semantics { heading() }, style = Type21.page, maxLines = 2, overflow = TextOverflow.Ellipsis)

/** The style of a small title in capitals (`.R-over`). Letters that join, and Hindi's, are never spaced apart. */
@Composable
fun overline(size: Double = 11.0): TextStyle = when (LocalConfiguration.current.locales[0].language) {
    "ar", "fa" -> r21(12.5, 16.0, 600)
    "hi" -> r21(12.0, 16.0, 600)
    else -> r21(size, 14.0, 600, .08)
}

/** A small title over a group. */
@Composable
fun Overline(text: String, modifier: Modifier = Modifier, color: Color = volt.textTertiary, size: Double = 11.0) =
    Text(text.uppercase(LocalConfiguration.current.locales[0]), modifier.semantics { heading(); contentDescription = text }, style = overline(size), color = color)

/** The small capitals over a figure: part of what the figure says, so not a heading. */
@Composable
fun Over(text: String, modifier: Modifier = Modifier, icon: ImageVector? = null, size: Double = 11.0) = Row(modifier, verticalAlignment = Alignment.CenterVertically) {
    if (icon != null) Icon(icon, null, Modifier.padding(end = 6.dp).size(12.dp), tint = volt.textTertiary)
    Text(
        text.uppercase(LocalConfiguration.current.locales[0]), Modifier.semantics { contentDescription = text }, style = overline(size), color = volt.textTertiary,
        maxLines = 1, softWrap = false, autoSize = TextAutoSize.StepBased(7.sp, overline(size).fontSize, 0.5.sp),
    )
}

private val Round6 = androidx.compose.foundation.shape.RoundedCornerShape(6.dp)

/**
 * A button as drawn (`.btn`): 40 dp, or 48 dp across a page's foot. Where it is lower than 48 dp Compose still takes the
 * touches of a 48 dp target around it.
 */
@Composable
fun Btn(
    text: String, modifier: Modifier = Modifier, icon: ImageVector? = null, height: Dp = 40.dp, style: TextStyle = Type21.button, yellow: Boolean = false, edge: Boolean = true,
    color: Color = colors.onSurface, enabled: Boolean = true, onClick: () -> Unit,
) {
    val ink = if (!enabled) volt.disabled else if (yellow) colors.onPrimary else color
    Row(
        modifier.clip(Round6)
            .then(if (yellow) Modifier.background(if (enabled) colors.primary else volt.selected) else Modifier)
            .then(if (!edge) Modifier else Modifier.border(1.dp, if (!enabled) colors.outlineVariant else if (yellow) volt.accentEdge else colors.outline, Round6))
            .clickable(enabled, role = Role.Button, onClick = onClick).heightIn(min = height).padding(horizontal = if (edge) 12.dp else 10.dp, vertical = 4.dp),
        horizontalArrangement = Arrangement.Center, verticalAlignment = Alignment.CenterVertically,
    ) {
        if (icon != null) Icon(icon, null, Modifier.padding(end = 7.dp).size(18.dp), tint = ink)
        Text(text, style = style, color = ink, textAlign = TextAlign.Center, maxLines = 2, overflow = TextOverflow.Ellipsis)
    }
}

@Composable
fun Primary(text: String, modifier: Modifier = Modifier, enabled: Boolean = true, icon: ImageVector? = null, onClick: () -> Unit) =
    Btn(text, modifier, icon, 48.dp, r21(15.0, 20.0, 600), yellow = true, enabled = enabled, onClick = onClick)

@Composable
fun Plain(text: String, modifier: Modifier = Modifier, enabled: Boolean = true, color: Color = colors.onSurface, onClick: () -> Unit) =
    Btn(text, modifier, height = 48.dp, edge = false, color = color, enabled = enabled, onClick = onClick)

/** The second way, beside a yellow one. */
@Composable
fun Outlined(text: String, modifier: Modifier = Modifier, enabled: Boolean = true, icon: ImageVector? = null, onClick: () -> Unit) =
    Btn(text, modifier, icon, 48.dp, r21(15.0, 20.0, 600), enabled = enabled, onClick = onClick)

/** The drawn switch (`.sw`): 40 x 24 dp, the knob dark on yellow when on. What it belongs to says its name and state. */
@Composable
fun Toggle(on: Boolean, modifier: Modifier = Modifier) = Box(
    modifier.size(40.dp, 24.dp).clip(CircleShape).background(if (on) colors.primary else Color.Transparent).border(1.5.dp, if (on) volt.accentEdge else colors.outline, CircleShape).padding(horizontal = 4.5.dp),
    contentAlignment = if (on) Alignment.CenterEnd else Alignment.CenterStart,
) { Box(Modifier.size(if (on) 16.dp else 14.dp).background(if (on) colors.onPrimary else colors.outline, CircleShape)) }

/** The drawn round mark of one of a few (`.rd`): in ink, not yellow. */
@Composable
fun Dot(on: Boolean, modifier: Modifier = Modifier) = Box(modifier.size(20.dp).border(1.5.dp, if (on) colors.onSurface else colors.outline, CircleShape), contentAlignment = Alignment.Center) {
    if (on) Box(Modifier.size(10.dp).background(colors.onSurface, CircleShape))
}

/** The drawn tick of one of several (`.cb`): 18 dp, the tick dark on yellow. What it belongs to says its name and state. */
@Composable
fun Tick(on: Boolean, modifier: Modifier = Modifier) {
    val shape = androidx.compose.foundation.shape.RoundedCornerShape(4.dp)
    Box(modifier.size(20.dp).clip(shape).background(if (on) colors.onSurface else Color.Transparent).border(1.5.dp, if (on) colors.onSurface else colors.outline, shape), contentAlignment = Alignment.Center) {
        if (on) Icon(Icons.Check, null, Modifier.size(14.dp), tint = colors.background)
    }
}

/** A setting turned on or off. */
@Composable
fun SwitchRow(title: String, explained: String?, on: Boolean, tag: String = "", inset: Dp = 16.dp, icon: ImageVector? = null, onChange: (Boolean) -> Unit) {
    Row(
        Modifier.fillMaxWidth().toggleable(on, role = Role.Switch, onValueChange = onChange).testTag(tag).heightIn(min = 56.dp).padding(start = inset, end = minOf(inset, 14.dp), top = 6.dp, bottom = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        if (icon != null) Icon(icon, null, Modifier.padding(end = 14.dp).size(20.dp), tint = colors.onSurfaceVariant)
        Column(Modifier.weight(1f).padding(end = 14.dp), verticalArrangement = Arrangement.spacedBy(1.dp)) {
            Text(title, style = Type21.setting)
            if (explained != null) Text(explained, style = Type21.small, color = colors.onSurfaceVariant)
        }
        Toggle(on)
    }
}

/**
 * A setting and what it is now, at the end of its line (`.R-li`), or under its name when it is too long for that or
 * leaves a word of the name no room: no row needs opening to be read. [explained]: a sentence under the name. [go]: it leads to a page of its own.
 */
@Composable
fun ValueRow(title: String, value: String, tag: String = "", icon: ImageVector? = null, inset: Dp = 16.dp, go: Boolean = false, explained: String? = null, onClick: (() -> Unit)? = null) {
    val measure = rememberTextMeasurer()
    BoxWithConstraints(Modifier.fillMaxWidth().let { if (onClick != null) it.clickable(role = Role.Button, onClick = onClick) else it }.testTag(tag)) {
        val style = Type21.value
        val name = Type21.setting
        val wide = remember(value, maxWidth, measure, style) { measure.measure(value, style, maxLines = 1).size.width }
        val word = remember(title, maxWidth, measure, name) { title.split(' ').maxOf { measure.measure(it, name, maxLines = 1, softWrap = false).size.width } }
        // What the padding, the icon, the gap before the value and the arrow leave for the name beside the value.
        val taken = with(LocalDensity.current) { (inset + minOf(inset, 14.dp) + (if (icon != null) 34.dp else 0.dp) + 14.dp + (if (go) 26.dp else 0.dp)).roundToPx() }
        val under = wide > constraints.maxWidth * 0.46f || word > constraints.maxWidth - taken - wide
        Row(Modifier.fillMaxWidth().heightIn(min = 56.dp).padding(start = inset, end = minOf(inset, 14.dp), top = 6.dp, bottom = 6.dp), verticalAlignment = Alignment.CenterVertically) {
            if (icon != null) Icon(icon, null, Modifier.padding(end = 14.dp).size(20.dp), tint = colors.onSurfaceVariant)
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(1.dp)) {
                Text(title, style = Type21.setting)
                if (under && value.isNotEmpty()) Text(value, style = Type21.small, color = colors.onSurfaceVariant)
                if (explained != null) Text(explained, style = Type21.small, color = colors.onSurfaceVariant)
            }
            if (!under && value.isNotEmpty()) Text(value, Modifier.padding(start = 14.dp), style = style, color = colors.onSurfaceVariant, maxLines = 1)
            if (go) Icon(Icons.Chevron, null, Modifier.padding(start = 8.dp).size(18.dp), tint = colors.onSurface)
        }
    }
}

/**
 * A figure with its unit smaller beside it (`.num`): the unit is a part of the figure's size, in the second colour. A unit
 * in Latin letters stands after its figure also on an Arabic screen.
 */
@Composable
fun Num(text: String, size: Double, line: Double, modifier: Modifier = Modifier, unit: Double = if (size >= 20) .52 else .8, color: Color = colors.onSurface, fit: Boolean = false) {
    val (figure, of) = splitFigure(text)
    val style = r21(size, line, 600, -.02)
    val latin = of.none { it.code >= 0x590 }
    CompositionLocalProvider(LocalLayoutDirection provides if (latin) LayoutDirection.Ltr else LocalLayoutDirection.current) {
        Row(modifier.semantics(mergeDescendants = true) {}) {
            Text(figure, Modifier.alignByBaseline(), style = style, color = color, maxLines = 1, softWrap = false)
            if (of.isNotEmpty()) Text(of, Modifier.padding(start = (size * unit * .22).dp).alignByBaseline(), style = r21(size * unit, line * unit, 500), color = colors.onSurfaceVariant, maxLines = 1, softWrap = false,
                // In a narrow column a long unit ("kB/dtk") is written smaller, whole.
                autoSize = if (fit) TextAutoSize.StepBased(9.sp, (size * unit).sp, 0.25.sp) else null)
        }
    }
}

/** A size or speed as its figure and its unit, to set the figure large: "13.8 MB/s" is "13.8" and "MB/s". */
internal fun splitFigure(text: String): Pair<String, String> {
    val parts = text.filterNot { it in "\u200e\u200f" || it in '\u202a'..'\u202e' || it in '\u2066'..'\u2069' }.trim().split(Regex("[\\s\\u00a0\\u202f]+"), limit = 2)
    if (parts.size < 2) return text to ""
    // In some languages the unit comes first.
    return if (parts[0].any(Char::isDigit)) parts[0] to parts[1] else parts[1] to parts[0]
}

/** Two buttons of half the width, side by side; one under the other where a word of either does not fit into its half. */
@Composable
fun Halves(gap: Dp, modifier: Modifier = Modifier, content: @Composable () -> Unit) = Layout(content, modifier) { all, c ->
    val between = gap.roundToPx()
    val half = (c.maxWidth - between) / 2
    val beside = all.all { it.minIntrinsicWidth(Constraints.Infinity) <= half }
    val size = if (beside) Constraints.fixed(half, all.maxOf { it.minIntrinsicHeight(half) }) else Constraints.fixedWidth(c.maxWidth)
    val put = all.map { it.measure(size) }
    layout(c.maxWidth, if (beside) put.maxOf { it.height } else put.sumOf { it.height } + between * (put.size - 1)) {
        var at = 0
        for (p in put) { if (beside) p.placeRelative(at, 0) else p.placeRelative(0, at); at += between + if (beside) half else p.height }
    }
}

/** A name and what it is, side by side (`.R-kv`). */
@Composable
fun Kv(name: String, value: String, more: String? = null, tag: String = "", column: Dp = 104.dp) {
    val large = largeLetters()
    val words: @Composable (Modifier) -> Unit = { m ->
        Column(m) {
            Text(value, Modifier.testTag(tag), style = Type21.text)
            if (more != null) Text(more, style = Type21.note, color = colors.onSurfaceVariant)
        }
    }
    if (large) Column(Modifier.fillMaxWidth().padding(vertical = 5.dp).semantics(mergeDescendants = true) {}) {
        Text(name, style = Type21.text, color = colors.onSurfaceVariant)
        words(Modifier)
    } else Row(Modifier.fillMaxWidth().padding(vertical = 5.dp).semantics(mergeDescendants = true) {}) {
        // A word longer than the column is divided where its language divides it, not anywhere.
        Text(name, Modifier.width(column).padding(end = 8.dp), style = Type21.text.copy(hyphens = Hyphens.Auto), color = colors.onSurfaceVariant)
        words(Modifier.weight(1f))
    }
}

/** Test tags as ids, on what opens in a window of its own (a sheet, a dialog): the main window's does not reach it. */
@OptIn(androidx.compose.ui.ExperimentalComposeUiApi::class)
fun Modifier.ids() = semantics { testTagsAsResourceId = true }

/** A menu as drawn (v15): corners of 8 dp and a hairline. */
@Composable
fun Menu(open: Boolean, onDone: () -> Unit, modifier: Modifier = Modifier, content: @Composable ColumnScope.() -> Unit) = DropdownMenu(
    open, onDone, modifier.ids(), shape = RoundedCornerShape(8.dp), containerColor = volt.menu, border = BorderStroke(1.dp, volt.strong), content = content,
)

/** What comes up from the bottom edge: corners of 12 dp and the drawn grip, which closes it for who cannot drag. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun BottomSheet(onDismiss: () -> Unit, modifier: Modifier = Modifier, content: @Composable ColumnScope.() -> Unit) {
    val close = stringResource(R.string.close)
    ModalBottomSheet(
        // Dimmed as drawn (`.V-scrim`): the theme's own value, of which Material would take a third in every theme.
        onDismiss, modifier.ids(), scrimColor = colors.scrim, sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true), shape = RoundedCornerShape(topStart = 12.dp, topEnd = 12.dp), containerColor = volt.raised, contentColor = colors.onSurface,
        dragHandle = {
            Box(Modifier.fillMaxWidth().height(18.dp).semantics { contentDescription = close }, contentAlignment = Alignment.Center) {
                Box(Modifier.size(32.dp, 4.dp).background(colors.outline.copy(alpha = 0.7f), CircleShape))
            }
        },
        content = content,
    )
}

@Composable
fun SectionTitle(text: String) = Overline(text, Modifier.padding(start = 16.dp, end = 16.dp, top = 18.dp, bottom = 4.dp))

/** One of a few, chosen at once. */
@Composable
fun <T> Choose(title: String, options: List<Pair<T, String>>, chosen: T, onDismiss: () -> Unit, explained: String? = null, onChoose: (T) -> Unit) {
    AlertDialog(
        onDismiss,
        modifier = Modifier.ids(),
        confirmButton = { Plain(stringResource(R.string.cancel), onClick = onDismiss) },
        title = { Text(title, style = type.titleLarge) },
        containerColor = colors.surfaceContainerHigh,
        text = {
            Column(Modifier.verticalScroll(rememberScrollState())) {
                if (explained != null) Text(explained, Modifier.padding(bottom = 8.dp), style = type.bodyMedium, color = colors.onSurfaceVariant)
                for ((value, label) in options) {
                    Row(
                        Modifier.fillMaxWidth().selectable(value == chosen, role = Role.RadioButton) { onChoose(value); onDismiss() }.heightIn(min = 52.dp),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Dot(value == chosen)
                        Text(label, Modifier.padding(start = 12.dp), style = type.bodyLarge)
                    }
                }
            }
        },
    )
}

@Composable
fun Ask(title: String, text: String, yes: String, danger: Boolean = false, onDismiss: () -> Unit, onYes: () -> Unit) {
    AlertDialog(
        onDismiss,
        modifier = Modifier.ids(),
        title = { Text(title, style = type.titleLarge) },
        text = { Text(text, style = type.bodyMedium) },
        containerColor = colors.surfaceContainerHigh,
        dismissButton = { Plain(stringResource(R.string.cancel), onClick = onDismiss) },
        confirmButton = { Plain(yes, color = if (danger) volt.error else volt.accentText) { onDismiss(); onYes() } },
    )
}

/** One line, in smaller letters where it would not fit: some languages are long, and a person's letters can be large. */
@Composable
fun OneLine(text: String, modifier: Modifier = Modifier, style: TextStyle, least: TextUnit = 8.sp) =
    Text(text, modifier, style = style, maxLines = 1, softWrap = false, autoSize = TextAutoSize.StepBased(least, style.fontSize, 1.sp))

/** Whether letters are so large that two things do not fit beside each other. */
@Composable
fun largeLetters() = LocalDensity.current.fontScale > 1.3f

/**
 * A file's name in two lines at most. One that is too long loses its middle: the end says what it is, and
 * `TextOverflow.MiddleEllipsis` does that for a single line only (more are cut off without a sign).
 */
@Composable
fun FileName(text: String, style: TextStyle, lines: Int = 2) {
    var shown by remember(text, style, lines, LocalConfiguration.current) { mutableStateOf(text) }
    Text(
        shown, if (shown == text) Modifier else Modifier.semantics { contentDescription = text }, style = style.copy(textDirection = TextDirection.Content, textAlign = startOfScreen()), maxLines = lines, overflow = TextOverflow.Ellipsis,
        onTextLayout = { if (it.hasVisualOverflow) shown = shorter(text, minOf(shown.length - 1, it.getLineEnd(it.lineCount - 1, visibleEnd = true))) },
    )
}

/** [text] with its middle left out, [length] letters long, or as short as a start and an end can be. */
internal fun shorter(text: String, length: Int): String {
    val tail = text.takeLast(10).dropWhile(Char::isLowSurrogate)
    val head = text.take((length - tail.length - 1).coerceAtLeast(3)).dropLastWhile(Char::isHighSurrogate)
    return if (head.length + tail.length + 1 >= text.length) text else "$head…$tail"
}

/** Rows with a switch at their end, on a tablet: no wider than the eye can follow from the words to the switch. */
fun Modifier.lineLength() = wrapContentWidth(Alignment.Start).widthIn(max = 720.dp)

/** Where a line starts on this screen, for text that keeps its own direction: a file's name on an Arabic screen. */
@Composable
fun startOfScreen() = if (LocalLayoutDirection.current == LayoutDirection.Rtl) TextAlign.Right else TextAlign.Left

/**
 * A page over the whole window, for filling in (v06): the keyboard never hides its fields, and its one main action
 * stays at the bottom. On a wide window it keeps to a readable width.
 */
@Composable
fun FormPage(title: String, onDismiss: () -> Unit, top: (@Composable () -> Unit)? = null, foot: @Composable ColumnScope.() -> Unit, content: @Composable ColumnScope.() -> Unit) {
    Dialog(onDismiss, DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false)) {
        val view = LocalView.current
        val light = colors.background.luminance() > 0.5f
        SideEffect {
            (view.parent as? DialogWindowProvider)?.window?.let { w ->
                // The page is the app's own: nothing is dimmed behind it, and the clock keeps its contrast.
                w.setDimAmount(0f)
                WindowCompat.getInsetsController(w, view).run { isAppearanceLightStatusBars = light; isAppearanceLightNavigationBars = light }
            }
        }
        Surface(Modifier.fillMaxSize().ids(), color = volt.panel, contentColor = colors.onSurface) {
            Column(Modifier.windowInsetsPadding(WindowInsets.safeDrawing).background(colors.background), horizontalAlignment = Alignment.CenterHorizontally) {
                top?.invoke()
                Column(Modifier.widthIn(max = 600.dp).fillMaxSize()) {
                    Row(Modifier.fillMaxWidth().heightIn(min = 52.dp).padding(end = 12.dp), verticalAlignment = Alignment.CenterVertically) {
                        Act(Icons.Back, stringResource(R.string.close), Modifier.testTag("form-close"), onClick = onDismiss)
                        PageTitle(title, Modifier.weight(1f).padding(start = 2.dp))
                    }
                    Column(Modifier.weight(1f).fillMaxWidth(), content = content)
                    Column(Modifier.fillMaxWidth().padding(start = 16.dp, end = 16.dp, top = 8.dp, bottom = 14.dp), content = foot)
                }
            }
        }
    }
}

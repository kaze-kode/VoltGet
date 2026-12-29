// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import android.os.SystemClock
import android.provider.Settings
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.width
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.CornerRadius
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.PathEffect
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.drawscope.DrawScope
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.graphics.drawscope.clipRect
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.ProgressBarRangeInfo
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.progressBarRangeInfo
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.collectAsStateWithLifecycle
import com.voltget.android.R
import com.voltget.android.core.Download
import com.voltget.android.core.Engine
import com.voltget.android.core.State
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import kotlin.math.max

/*
 * The VoltGet 2050 parts (round 2.1, approved 2026-12-17; Design/android-redesign/r2/DIRECTION-R2.md). Android only.
 * Everything drawn here is the engine's data: no bar, line or number moves unless the engine says bytes moved.
 */

/**
 * The segmented bar: [blocks] blocks, each as full as that part of the file is on disk. With the engine's map the blocks
 * are the map's slices put together, so a file taken in pieces shows its pieces; without one they follow the fraction.
 * A finished file is one continuous yellow bar (owner, Q3) that the row closes with a check, so it never reads as
 * a running one even in grey. Waiting, paused and failed downloads keep their blocks in the held grey.
 */
@Composable
/**
 * [width] `null`: as wide as [modifier] makes it (the inspector's 30 blocks, the 120 slices of Properties). [ranges]: where
 * the bytes lie in the file; else how much of it there is, from the start. The measures are the drawings' (kit.js, K.blocks
 * and K.slices): blocks 2 dp apart, slices 1 dp.
 */
fun BlockBar(d: Download, modifier: Modifier = Modifier, blocks: Int = 13, height: Dp = 10.dp, width: Dp? = 78.dp, ranges: Boolean = false) {
    val v = volt
    val rtl = LocalLayoutDirection.current == LayoutDirection.Rtl
    val fraction = d.fraction
    val said = fraction?.let { stringResource(R.string.progress_described, (it * 100).toInt()) }
    val moving = d.state == State.Downloading && d.bps > 0
    val fill = if (d.state.active || d.state == State.Completed) v.committed else v.held
    val fine = blocks > 60
    Canvas(
        modifier.then(if (width != null) Modifier.width(width) else Modifier).height(height).testTag("block-bar").semantics {
            if (fraction != null) progressBarRangeInfo = ProgressBarRangeInfo(fraction, 0f..1f)
            if (said != null) contentDescription = said
        },
    ) {
        val r = CornerRadius((if (fine) 0.5.dp else 1.5.dp).toPx())
        if (d.state == State.Completed) {
            val half = 0.5.dp.toPx()
            val inner = Size(size.width - 2 * half, size.height - 2 * half)
            drawRoundRect(v.committed, Offset(half, half), inner, r)
            if (v.edge.alpha > 0f) drawRoundRect(v.edge, Offset(half, half), inner, r, Stroke(1.dp.toPx()))
            return@Canvas
        }
        val gap = (if (fine) 1.dp else 2.dp).toPx()
        val w = (size.width - gap * (blocks - 1)) / blocks
        val parts = if (ranges) parts(d, blocks) else filled(d, blocks)
        clipRect {
            for (i in 0 until blocks) {
                val x = if (rtl) size.width - (i + 1) * w - i * gap else i * (w + gap)
                drawRoundRect(v.track, Offset(x, 0f), Size(w, size.height), r)
                val f = parts?.get(i) ?: 0f
                if (f > 0f) {
                    val fw = w * f
                    drawRoundRect(fill, Offset(if (rtl) x + w - fw else x, 0f), Size(fw, size.height), r)
                    if (v.edge.alpha > 0f && fill == v.committed) drawRoundRect(v.edge, Offset(if (rtl) x + w - fw else x, 0f), Size(fw, size.height), r, Stroke((if (fine) 0.45.dp else 0.9.dp).toPx()))
                }
            }
        }
        // Where a connection writes now: the engine marks those slices. Only while bytes really move.
        if (moving && ranges) writing(d, blocks, w, gap, rtl, v.writing)
        else if (moving && fraction != null) {
            val tick = 1.5.dp.toPx()
            val block = (fraction * blocks).toInt().coerceAtMost(blocks - 1)
            val at = (block * (w + gap) + w * (fraction * blocks - block) - tick).coerceIn(0f, (size.width - tick).coerceAtLeast(0f))
            drawRect(v.writing, Offset(if (rtl) size.width - at - tick else at, 0f), Size(tick, size.height))
        }
    }
}

/** How full each of [n] blocks is, 0 to 1, from the map when there is one. `null`: nothing honest to show. */
internal fun parts(d: Download, n: Int): FloatArray? {
    val map = d.map
    if (map != null && map.isNotEmpty()) {
        val out = FloatArray(n)
        val per = map.size.toFloat() / n
        for (i in 0 until n) {
            val from = i * per
            val to = (i + 1) * per
            var sum = 0f
            var k = from.toInt()
            while (k < to && k < map.size) {
                val cover = minOf(to, k + 1f) - maxOf(from, k.toFloat())
                sum += cover * ((map[k].toInt() and 0x7F).coerceAtMost(100) / 100f)
                k++
            }
            out[i] = (sum / per).coerceIn(0f, 1f)
        }
        return out
    }
    return filled(d, n)
}

/** How full each of [n] blocks is when they fill from the start. */
internal fun filled(d: Download, n: Int): FloatArray? {
    val f = d.fraction ?: return null
    return FloatArray(n) { i -> (f * n - i).coerceIn(0f, 1f) }
}

/** Where a mark of [tick] stands inside a block of [w] at [x0]. In a narrow window a block is thinner than the mark: it then starts with the block. */
internal fun within(x: Float, x0: Float, w: Float, tick: Float) = x.coerceIn(x0, x0 + (w - tick).coerceAtLeast(0f))

private fun DrawScope.writing(d: Download, n: Int, w: Float, gap: Float, rtl: Boolean, color: Color) {
    val map = d.map ?: return
    val per = map.size.toFloat() / n
    val tick = 1.5.dp.toPx()
    map.forEachIndexed { k, b ->
        if (b.toInt() and 0x80 == 0) return@forEachIndexed
        val block = (k / per).toInt().coerceAtMost(n - 1)
        val f = parts(d, n)?.get(block) ?: return@forEachIndexed
        val x0 = if (rtl) size.width - (block + 1) * w - block * gap else block * (w + gap)
        val x = if (rtl) x0 + w - w * f else x0 + w * f - tick
        drawRect(color, Offset(within(x, x0, w, tick), 0f), Size(tick, size.height))
    }
}

/** One second of the networks: bytes per second over Wi-Fi, over mobile data, and over anything else. */
data class FlowSample(val wifi: Long, val mobile: Long, val other: Long) {
    val total get() = wifi + mobile + other
    /** What the first band is called: Wi-Fi, unless all of it came over something else (a cable, a VPN). */
    val first get() = if (wifi == 0L && other > 0) "other" else "wifi"
}

/**
 * The last minute of transfer, sampled once a second from the engine's per-network counters
 * (`DownloadProgress.per_interface`), while VoltGet is on screen ([keep], from the root of the window). Kept for all
 * downloads together and for each running download apart, for the inspector. A break in the sampling empties it: the
 * drawing's axis is "the last 60 seconds", so nothing older may stand in for them.
 */
object FlowHistory {
    const val SECONDS = 60

    /** What each kind of network brought since VoltGet was started: the engine's byte counters, added up as they grow. */
    data class Session(val wifi: Long = 0, val mobile: Long = 0, val other: Long = 0)

    private val _all = MutableStateFlow<List<FlowSample>>(emptyList())
    private val _each = MutableStateFlow<Map<Long, List<FlowSample>>>(emptyMap())
    private val _session = MutableStateFlow(Session())
    val all: StateFlow<List<FlowSample>> = _all.asStateFlow()
    val each: StateFlow<Map<Long, List<FlowSample>>> = _each.asStateFlow()
    val session: StateFlow<Session> = _session.asStateFlow()
    private var last = 0L
    /** The counters as last seen, by download and network; `null` until the first look, which only notes them. */
    private var seen: MutableMap<Pair<Long, Int>, Long>? = null

    init {
        Engine.scope.launch {
            _all.subscriptionCount.map { it > 0 }.distinctUntilChanged().collectLatest { watched ->
                while (watched) {
                    sample()
                    delay(1_000)
                }
            }
        }
    }

    /** Sampling goes on while this is collected. */
    suspend fun keep(): Nothing = _all.collect { }

    private fun sample() {
        val at = SystemClock.elapsedRealtime()
        if (at - last > 2_500) { _all.value = emptyList(); _each.value = emptyMap() }
        last = at
        val kinds = Engine.adapters.value.associate { it.id to it.kind }
        count(kinds)
        val running = Engine.downloads.value.values.filter { it.state.active || it.bps > 0 }
        fun of(d: Download): FlowSample {
            if (d.links.isEmpty()) return FlowSample(0, 0, d.bps)
            var wifi = 0L
            var mobile = 0L
            var other = 0L
            for (l in d.links) when (kinds[l.id]) {
                "wifi" -> wifi += l.bps
                "mobile" -> mobile += l.bps
                else -> other += l.bps
            }
            return FlowSample(wifi, mobile, other)
        }
        val now = running.associate { it.id to of(it) }
        val sum = now.values.fold(FlowSample(0, 0, 0)) { a, b -> FlowSample(a.wifi + b.wifi, a.mobile + b.mobile, a.other + b.other) }
        _all.value = (_all.value + sum).takeLast(SECONDS)
        _each.value = now.mapValues { (id, s) -> ((_each.value[id] ?: emptyList()) + s).takeLast(SECONDS) }
    }

    private fun count(kinds: Map<Int, String>) {
        val before = seen
        val next = before ?: HashMap()
        var s = _session.value
        for (d in Engine.downloads.value.values) for (l in d.links) {
            val key = d.id to l.id
            val old = next.put(key, l.bytes) ?: 0
            // A counter that went back began again; what it has now is new.
            val more = if (before == null) 0 else if (l.bytes >= old) l.bytes - old else l.bytes
            if (more > 0) s = when (kinds[l.id]) {
                "wifi" -> s.copy(wifi = s.wifi + more)
                "mobile" -> s.copy(mobile = s.mobile + more)
                else -> s.copy(other = s.other + more)
            }
        }
        seen = next
        _session.value = s
    }
}

/** Android's "Remove animations": Volt Flow is then a still drawing, redrawn once a second with the data. */
@Composable
fun reducedMotion(): Boolean {
    val context = LocalContext.current
    return remember { Settings.Global.getFloat(context.contentResolver, Settings.Global.ANIMATOR_DURATION_SCALE, 1f) == 0f }
}

/**
 * Volt Flow: the last minute of transfer as two fans of hairlines, Wi-Fi above the axis and mobile data below, each as
 * thick as that network's measured speed on one shared scale, pinching near "now" into the trunk, which is the total.
 * One network alone is one band split around the axis. Nothing moving for three seconds: one flat dashed line. It is
 * redrawn when a sample arrives (once a second), never animated on its own. The geometry is the approved drawing's
 * (Design/android-redesign/r2/src/r21.js, `vf`), number for number; only the samples are the engine's. While less than a
 * minute is known the drawing begins where the knowledge does.
 */
@Composable
fun VoltFlow(samples: List<FlowSample>, modifier: Modifier = Modifier, height: Dp = 58.dp, axis: Boolean = false) {
    val v = volt
    val rtl = LocalLayoutDirection.current == LayoutDirection.Rtl
    val smooth = remember(samples) { smooth(samples) }
    val label = stringResource(R.string.flow_described)
    // Time runs from the start side: mirrored in a right-to-left language.
    Canvas(modifier.height(height).graphicsLayer(scaleX = if (rtl) -1f else 1f).testTag("volt-flow").semantics { contentDescription = label }) {
        val u = 1.dp.toPx()
        val w = size.width
        val mid = size.height / 2
        if (samples.size < 2 || samples.takeLast(3).all { it.total == 0L }) {
            drawLine(v.flowIdle, Offset(0f, mid), Offset(w - 8 * u, mid), 1.5f * u, StrokeCap.Butt, PathEffect.dashPathEffect(floatArrayOf(6 * u, 6 * u)))
            drawCircle(v.flowIdle, 2.5f * u, Offset(w - 3 * u, mid))
            return@Canvas
        }
        val lines = if (height >= 100.dp) 12 else if (height >= 60.dp) 9 else 7
        val trunkLength = maxOf(14 * u, w * 0.07f)
        val end = w - trunkLength
        val pinch = end * 0.8f
        val both = smooth.any { it.mobile > 0 } && smooth.any { it.wifi + it.other > 0 }
        val top = max(1f, (if (both) smooth.maxOf { max(it.wifi + it.other, it.mobile) } else smooth.maxOf { it.total }) * 1.04f)
        val half = mid - u
        fun narrow(x: Float): Float {
            if (x <= pinch) return 1f
            val t = ((x - pinch) / (end - pinch)).coerceIn(0f, 1f)
            return 1 - t * t * (3 - 2 * t)
        }
        val first = FlowHistory.SECONDS - smooth.size
        fun band(value: (FlowSample) -> Float, up: Boolean, color: Color) {
            for (k in 1..lines) {
                val points = smooth.mapIndexed { i, s ->
                    val x = (first + i) / (FlowHistory.SECONDS - 1f) * end
                    val y = k / lines.toFloat() * value(s) / top * half * narrow(x)
                    Offset(x, if (up) mid - y else mid + y)
                }
                drawPath(curve(points), color, style = Stroke(0.85f * u))
            }
        }
        if (axis) drawLine(v.grid, Offset(0f, mid), Offset(end, mid), u)
        if (both) {
            band({ (it.wifi + it.other).toFloat() }, true, v.flowPrimary)
            band({ it.mobile.toFloat() }, false, v.flowSecondary)
        } else {
            band({ it.total / 2f }, true, v.flowPrimary)
            band({ it.total / 2f }, false, v.flowPrimary)
        }
        val trunk = if (height >= 100.dp) 3.5f else 2.5f
        drawLine(v.flowTrunk, Offset(end, mid), Offset(w - 5 * u, mid), trunk * u, StrokeCap.Round)
        drawCircle(v.flowTrunk, (trunk + 0.5f) * u, Offset(w - 4 * u, mid))
    }
}

/** A smooth line through [p] (Catmull-Rom, as the drawing's). */
private fun curve(p: List<Offset>) = Path().apply {
    moveTo(p[0].x, p[0].y)
    for (i in 0 until p.size - 1) {
        val a = p.getOrElse(i - 1) { p[i] }
        val b = p[i]
        val c = p[i + 1]
        val e = p.getOrElse(i + 2) { c }
        cubicTo(b.x + (c.x - a.x) / 6, b.y + (c.y - a.y) / 6, c.x - (e.x - b.x) / 6, c.y - (e.y - b.y) / 6, c.x, c.y)
    }
}

/** A three-sample moving average, centred: the drawing follows the trend, not every jolt of one second. */
private fun smooth(s: List<FlowSample>): List<FlowSample> = s.indices.map { i ->
    val w = s.subList(maxOf(0, i - 1), minOf(s.size, i + 2))
    FlowSample(w.sumOf { it.wifi } / w.size, w.sumOf { it.mobile } / w.size, w.sumOf { it.other } / w.size)
}

/** The history of all downloads together, while this is on screen. */
@Composable
fun flowOfAll(): List<FlowSample> = FlowHistory.all.collectAsStateWithLifecycle().value

/** The history of one download, while this is on screen (keeps the sampler running too). */
@Composable
fun flowOf(id: Long): List<FlowSample> {
    FlowHistory.all.collectAsStateWithLifecycle()
    return FlowHistory.each.collectAsStateWithLifecycle().value[id].orEmpty()
}

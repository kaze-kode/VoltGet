// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.app.Instrumentation
import android.graphics.Rect as Place
import android.os.Build
import android.view.View
import android.view.ViewGroup
import android.view.inspector.WindowInspector
import androidx.compose.ui.geometry.Rect
import androidx.compose.ui.node.RootForTest
import androidx.compose.ui.semantics.SemanticsActions
import androidx.compose.ui.semantics.SemanticsNode
import androidx.compose.ui.semantics.SemanticsProperties
import androidx.compose.ui.semantics.getAllSemanticsNodes
import androidx.compose.ui.semantics.getOrNull
import androidx.compose.ui.text.TextLayoutResult

/**
 * What a picture does not prove: in every window that is open now, text that is cut off, a control without a name for
 * TalkBack, one smaller than 48 dp, and text drawn over other text. Each line starts with what was found.
 */
object Audit {
    fun of(instrumentation: Instrumentation): List<String> {
        val found = ArrayList<String>()
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) return found
        instrumentation.runOnMainSync { for (w in WindowInspector.getGlobalWindowViews()) walk(w) { found += look(it) } }
        return found.distinct()
    }

    private fun walk(v: View, see: (RootForTest) -> Unit) {
        if (v.visibility != View.VISIBLE) return
        if (v is RootForTest) see(v)
        if (v is ViewGroup) for (i in 0 until v.childCount) walk(v.getChildAt(i), see)
    }

    private fun look(root: RootForTest): List<String> {
        val out = ArrayList<String>()
        val dp = root.density.density
        val texts = ArrayList<Pair<String, Rect>>()
        for (n in root.semanticsOwner.getAllSemanticsNodes(mergingEnabled = false)) {
            val results = ArrayList<TextLayoutResult>()
            n.config.getOrNull(SemanticsActions.GetTextLayoutResult)?.action?.invoke(results)
            val r = results.firstOrNull() ?: continue
            val words = r.layoutInput.text.text
            if (words.isBlank() || n.boundsInRoot.isEmpty) continue
            val cut = (0 until r.lineCount).any { r.isLineEllipsized(it) }
            if (cut) out += "CUT   \"$words\" at ${n.where(dp)}"
            // More than a rounding: letters wider than their room, or lines that do not fit it.
            else if (r.didOverflowHeight && r.layoutInput.maxLines != Int.MAX_VALUE || (0 until r.lineCount).any { r.getLineRight(it) - r.getLineLeft(it) > n.size.width + 2 * dp }) out += "OVER  \"$words\" at ${n.where(dp)}"
            // The letters themselves, not the room the text was given.
            val o = n.positionInRoot
            val left = (0 until r.lineCount).minOf { r.getLineLeft(it) }
            val right = (0 until r.lineCount).maxOf { r.getLineRight(it) }
            texts += words to Rect(o.x + left, o.y + r.getLineTop(0), o.x + right, o.y + r.getLineBottom(r.lineCount - 1)).intersect(n.boundsInRoot)
        }
        for (i in texts.indices) for (k in i + 1 until texts.size) {
            val x = texts[i].second.intersect(texts[k].second)
            if (x.width > 3 * dp && x.height > 3 * dp) out += "ON    \"${texts[i].first}\" and \"${texts[k].first}\""
        }
        for (n in root.semanticsOwner.getAllSemanticsNodes(mergingEnabled = true)) {
            val c = n.config
            if (c.getOrNull(SemanticsActions.OnClick) == null && c.getOrNull(SemanticsProperties.ToggleableState) == null) continue
            if (n.boundsInRoot.isEmpty || c.getOrNull(SemanticsProperties.IsTraversalGroup) == true) continue
            val name = (c.getOrNull(SemanticsProperties.ContentDescription).orEmpty() + c.getOrNull(SemanticsProperties.Text).orEmpty().map { it.text } +
                listOfNotNull(c.getOrNull(SemanticsProperties.EditableText)?.text)).filter { it.isNotBlank() }
            val tag = c.getOrNull(SemanticsProperties.TestTag).orEmpty()
            if (name.isEmpty()) out += "NAME  none for \"$tag\" at ${n.where(dp)}"
            // What a finger can hit. One at a scrolled edge is as large as it is laid out.
            val w = maxOf(n.touchBoundsInRoot.width, n.size.width.toFloat()) / dp
            val h = maxOf(n.touchBoundsInRoot.height, n.size.height.toFloat()) / dp
            if (w < 47.5f || h < 47.5f) out += "SMALL ${w.toInt()}x${h.toInt()} \"${name.joinToString(" ").take(40)}\" $tag"
        }
        return out
    }

    private fun SemanticsNode.where(dp: Float) = boundsInRoot.run { Place((left / dp).toInt(), (top / dp).toInt(), (right / dp).toInt(), (bottom / dp).toInt()) }.toShortString()
}

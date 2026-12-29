// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.content.res.Configuration
import android.graphics.Path
import android.graphics.RectF
import android.os.Build
import android.os.SystemClock
import android.text.StaticLayout
import android.text.TextDirectionHeuristics
import android.text.TextPaint
import android.text.format.Formatter
import android.util.Log
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import com.voltget.android.ui.Format
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.util.Locale

@RunWith(AndroidJUnit4::class)
class FormatTest {
    private val context = InstrumentationRegistry.getInstrumentation().targetContext

    private fun inLanguage(tag: String) = context.createConfigurationContext(Configuration(context.resources.configuration).apply { setLocale(Locale.forLanguageTag(tag)) })

    /**
     * The quick way writes what Android writes, in every language VoltGet speaks, where Android's rule and VoltGet's
     * agree: below 1 and from 100 up in the unit. Between them VoltGet keeps three significant figures (owner, round 2.1
     * Q4: 2.10 MB, 13.8 MB) where Android keeps two (2.1 MB, 14 MB); the units and the language are still Android's.
     * Arabic has the Latin figures and units, left to right, of the approved Arabic screens (r21-13, r21-14).
     */
    @Test
    fun sizesAreWrittenAsAndroidWritesThem() {
        // Before Android 10 it counted in other units and had words of its own for some.
        assumeTrue(Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q)
        val some = longArrayOf(0, 1, 900, 901, 999, 120_000, 899_999, 900_001, 901_000_000, 120_000_000, 345_678_901_234)
        for (tag in "en ar de es fa fr hi id it ja ko pl pt-BR ru tr uk vi zh-CN".split(' ')) {
            val c = inLanguage(tag)
            for (b in some) assertEquals("$tag $b", when {
                tag == "ar" -> Format.ltr(Formatter.formatShortFileSize(inLanguage("en"), b))
                // Android's, isolated from the sentence around it.
                tag == "fa" && b > 900 -> "\u2066${Formatter.formatShortFileSize(c, b)}\u2069"
                else -> Formatter.formatShortFileSize(c, b)
            }, Format.size(c, b))
        }
    }

    @Test
    fun sizesKeepThreeSignificantFigures() {
        assumeTrue(Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q)
        val c = inLanguage("en")
        for ((b, want) in listOf(2_100_000L to "2.10 MB", 13_800_000L to "13.8 MB", 512_000L to "512 kB", 5_480_000_000L to "5.48 GB", 1_000L to "1.00 kB", 1_050L to "1.05 kB", 99_960_000L to "100 MB", 9_996_000L to "10.0 MB"))
            assertEquals("$b", want, Format.size(c, b))
        // The other languages: the same figures in their own digits and words, never more than three significant.
        for (tag in "ar de fa ru zh-CN".split(' ')) {
            val written = Format.size(inLanguage(tag), 13_800_000)
            assertEquals("$tag $written", 3, written.count { Character.isDigit(it) })
        }
    }

    /** A size after right-to-left words is drawn from left to right, its figures before its unit (the library, Properties). */
    @Test
    fun aSizeInASentenceKeepsItsOrder() {
        assumeTrue(Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q)
        for ((tag, words) in listOf("fa" to "\u06f1 \u0641\u0627\u06cc\u0644 \u00b7 ", "ar" to "\u0645\u0644\u0641 1 \u00b7 ")) {
            val c = inLanguage(tag)
            for (size in listOf(2_100_000L, 8_390_000L, 13_800_000L, 268_000_000L, 5_480_000_000L).map { Format.size(c, it) } + listOf(Format.exactRate(c, 127_990), Format.rate(c, 118_000))) for (before in listOf(words, "")) {
                val text = before + size
                val at = placesOf(text, before.length)
                assertTrue("$tag \"$text\" $at", at.size >= 4 && at == at.sorted())
            }
        }
    }

    /**
     * Where the letters and figures from [start] to the unit's last Latin letter are drawn: the middle of the area Android
     * marks when that one letter is selected. (The cursor's place is no use: where the direction changes it is the edge of
     * the words before.) What stands behind the unit in Persian is in Persian letters.
     */
    private fun placesOf(text: String, start: Int): List<Float> {
        val line = StaticLayout.Builder.obtain(text, 0, text.length, TextPaint().apply { textSize = 34f }, 2_000).setTextDirection(TextDirectionHeuristics.RTL).build()
        return (start..text.indexOfLast { it in 'A'..'Z' || it in 'a'..'z' }).filter { Character.isLetterOrDigit(text[it]) }.map {
            val path = Path()
            line.getSelectionPath(it, it + 1, path)
            RectF().also { area -> path.computeBounds(area, true) }.centerX()
        }
    }

    @Test
    fun writingASizeIsQuick() {
        fun time(f: (Long) -> Unit): Long {
            for (i in 0L..50) f(i * 77_777)
            val from = SystemClock.elapsedRealtimeNanos()
            for (i in 0L until 200) f(1_000_000 + i * 77_777)
            return (SystemClock.elapsedRealtimeNanos() - from) / 200_000
        }
        val before = time { Formatter.formatShortFileSize(context, it) }
        val now = time { Format.size(context, it) }
        Log.i("VoltGet", "A size is written in $now us; Android's way takes $before us")
        assertTrue("$now us against $before us", now * 2 < before)
    }
}

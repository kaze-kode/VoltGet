// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import com.voltget.android.work.Power
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import java.util.Locale

class PartsTest {
    @Test fun `one address that stands for many is told from one that does not`() {
        for (yes in listOf("https://e.com/p[01-40].jpg", " http://e.com/[a-c]/x ", "https://e.com/[0-100:5]")) assertEquals(yes.trim(), Links.pattern(yes))
        for (no in listOf("https://e.com/a.jpg", "https://e.com/[x]", "https://[::1]/a", "https://[fe80::1-2]/a", "two https://e.com/[1-2]", "magnet:?xt=[1-2]", "[1-9]")) assertNull(no, Links.pattern(no))
    }

    @Test fun `a file's kind comes from its name`() {
        assertEquals(Kind.Video, Kind.of("Film.MKV"))
        assertEquals(Kind.Archive, Kind.of("a.tar.gz"))
        assertEquals(Kind.App, Kind.of("x.apk"))
        for (other in listOf("", "README", ".", "x.", "a.part")) assertEquals(other, Kind.Other, Kind.of(other))
    }

    @Test fun `a page's name for its file stays in the folder`() {
        assertEquals("notes.txt", PageFile.clean("notes.txt"))
        assertEquals("_.._etc_passwd", PageFile.clean("/../etc/passwd"))
        assertEquals("bashrc", PageFile.clean(" ..bashrc"))
        assertEquals("a_gpj.exe", PageFile.clean("a\u202Egpj.exe"))
        assertEquals("download", PageFile.clean("..."))
        assertEquals("x".repeat(196) + ".zip", PageFile.clean("x".repeat(500) + ".zip"))
        // Android counts bytes: 65 letters of three, and the ending. No letter is cut in two.
        assertEquals("م".repeat(98) + ".zip", PageFile.clean("م".repeat(500) + ".zip"))
        assertEquals("🎬".repeat(49) + ".mp4", PageFile.clean("🎬".repeat(500) + ".mp4"))
    }

    @Test fun `the desktop site is asked for by the same browser`() = assertEquals(
        "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36",
        BrowserState.desktopAgent("Mozilla/5.0 (Linux; Android 14; Pixel 8 Build/UD1A; wv) AppleWebKit/537.36 (KHTML, like Gecko) Version/4.0 Chrome/143.0.0.0 Mobile Safari/537.36"),
    )

    @Test fun `a choice of media is named in the phone's language`() {
        fun named(label: String, language: String? = null, locale: String = "de") = titleOf(label, language, Locale.forLanguageTag(locale), "Video", "Audio", "Live")
        assertEquals("Audio · AAC · Englisch", named("Original audio · AAC · en", "en"))
        assertEquals("Audio · AAC 128 kbps · English", named("Original audio · AAC 128 kbps · en", "en", "en"))
        assertEquals("1080p60 · HEVC · AAC · HDR", named("1080p60 · HEVC · AAC · HDR"))
        assertEquals("Live · 720p", named("Record live · 720p"))
        assertEquals("MP4", named("Original file · MP4"))
        assertEquals("Audio · AAC · qq", named("Original audio · AAC · qq", "qq"))
    }

    @Test fun `an allowance is read as people write it`() {
        assertEquals(5_000_000_000L, bytesOf("5"))
        assertEquals(2_500_000_000L, bytesOf("2,5"))
        assertEquals(2_500_000_000L, bytesOf("٢٫٥"))
        for (no in listOf("", "0", "-1", "a", "1.2.3", "NaN", "Infinity", "999999999")) assertNull(no, bytesOf(no))
        for (b in listOf(5_000_000_000L, 2_500_000_000L, 10_000_000L)) assertEquals(b, bytesOf(amountOf(b)))
    }

    @Test fun `downloads rest only for what the person asked, and never at the charger`() {
        assertEquals(Power.Rest.None, Power.reason(onlyCharging = false, notWhenLow = false, plugged = false, low = true))
        assertEquals(Power.Rest.Charger, Power.reason(onlyCharging = true, notWhenLow = true, plugged = false, low = true))
        assertEquals(Power.Rest.Low, Power.reason(onlyCharging = false, notWhenLow = true, plugged = false, low = true))
        assertEquals(Power.Rest.None, Power.reason(onlyCharging = false, notWhenLow = true, plugged = false, low = false))
        assertEquals(Power.Rest.None, Power.reason(onlyCharging = true, notWhenLow = true, plugged = true, low = true))
    }

    @Test
    fun theMarkOfAConnectionFitsABlockThinnerThanItself() {
        // 120 blocks on a phone of 320 dp: 0.9 dp each, under a mark of 1.5 dp.
        assertEquals(10f, within(9f, 10f, 0.9f, 1.5f))
        assertEquals(10f, within(12f, 10f, 0.9f, 1.5f))
        assertEquals(12.5f, within(20f, 10f, 4f, 1.5f))
        assertEquals(11f, within(11f, 10f, 4f, 1.5f))
    }

    @Test
    fun aLongNameKeepsItsStartAndItsEnd() {
        val name = "Nature documentary, the long version.mp4"
        assertEquals("Nature documentar…ersion.mp4", shorter(name, 28))
        assertEquals("Nat…ersion.mp4", shorter(name, 2))
        assertEquals(name, shorter(name, 100))
        assertEquals("ab.mp4", shorter("ab.mp4", 3))
        // Half an emoji is none.
        assertEquals("aa…123456.mp4", shorter("aa\uD83D\uDE00bbbbbbbbb123456.mp4", 14))
        assertEquals("aaaa…23456.mp4", shorter("aaaabbbbbbbbb\uD83D\uDE0023456.mp4", 14))
    }
}

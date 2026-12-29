// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.share

import com.voltget.android.share.Rules.Judged
import com.voltget.android.share.Rules.Mode
import com.voltget.android.share.Rules.Route
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class RulesTest {
    // ── links in what was shared ───────────────────────────────────────────────────────────────────────────────────

    @Test fun `a page title and its address, as a browser shares them, give the address`() =
        assertEquals(listOf("https://example.com/watch?v=1"), Rules.links(listOf("A video – Example\nhttps://example.com/watch?v=1")))

    @Test fun `several shared texts give each link once, in order`() =
        assertEquals(
            listOf("https://a.example/1.zip", "magnet:?xt=urn:btih:abc", "ftp://b.example/2.iso"),
            Rules.links(listOf("get https://a.example/1.zip.", null, "", "magnet:?xt=urn:btih:abc and https://a.example/1.zip", "ftp://b.example/2.iso")),
        )

    @Test fun `a chat message in Arabic gives its link without the punctuation`() =
        assertEquals(listOf("https://example.com/ملف.zip"), Rules.links(listOf("حمّل هذا: https://example.com/ملف.zip، شكرًا")))

    @Test fun `text without a link gives none`() = assertEquals(emptyList<String>(), Rules.links(listOf("hello", null, "file:///sdcard/a.zip")))

    @Test fun `the kinds of address`() {
        assertEquals(Rules.Kind.Web, Rules.kind("HTTPS://e.com/a"))
        assertEquals(Rules.Kind.Web, Rules.kind("http://e.com/a"))
        assertEquals(Rules.Kind.Ftp, Rules.kind("ftps://e.com/a"))
        assertEquals(Rules.Kind.Magnet, Rules.kind("MAGNET:?xt=urn:btih:abc"))
        assertEquals(Rules.Kind.Other, Rules.kind("content://x/1"))
    }

    // ── the setting and where a share goes ─────────────────────────────────────────────────────────────────────────

    @Test fun `the setting is read safely, and asking is the default`() {
        assertEquals(Mode.Ask, Mode.of(null))
        assertEquals(Mode.Ask, Mode.of("auto"))
        assertEquals(Mode.Queue, Mode.of("queue"))
        assertEquals(Mode.Now, Mode.of("now"))
    }

    private val web = listOf("https://e.com/a.zip")
    private val magnet = listOf("magnet:?xt=urn:btih:abc")

    @Test fun `ask every time always asks`() {
        for (review in listOf(false, true)) {
            assertEquals(Route.Ask, Rules.route(Mode.Ask, review, web, 0))
            assertEquals(Route.Ask, Rules.route(Mode.Ask, review, magnet, 0))
            assertEquals(Route.Ask, Rules.route(Mode.Ask, review, emptyList(), 1))
        }
    }

    @Test fun `add to queue adds without starting, download now adds and starts`() {
        assertEquals(Route.Add(start = false), Rules.route(Mode.Queue, false, web, 0))
        assertEquals(Route.Add(start = true), Rules.route(Mode.Now, false, web, 0))
    }

    @Test fun `magnets and torrent files follow the setting while reviewing is off`() {
        assertEquals(Route.Add(start = false), Rules.route(Mode.Queue, false, magnet, 0))
        assertEquals(Route.Add(start = true), Rules.route(Mode.Now, false, magnet, 0))
        assertEquals(Route.Add(start = true), Rules.route(Mode.Now, false, emptyList(), 2))
    }

    @Test fun `with reviewing on, a share with a magnet or a torrent file is reviewed, and one without is not`() {
        assertEquals(Route.Ask, Rules.route(Mode.Now, true, magnet, 0))
        assertEquals(Route.Ask, Rules.route(Mode.Queue, true, emptyList(), 1))
        assertEquals(Route.Ask, Rules.route(Mode.Now, true, web + magnet, 0))
        assertEquals(Route.Add(start = true), Rules.route(Mode.Now, true, web, 0))
    }

    // ── .torrent files ─────────────────────────────────────────────────────────────────────────────────────────────

    @Test fun `a torrent is known by its own type, whatever its name`() {
        assertTrue(Rules.isTorrent("ubuntu.torrent", "application/x-bittorrent"))
        assertTrue(Rules.isTorrent(null, "application/x-bittorrent"))
        assertTrue(Rules.isTorrent("1234", "Application/X-BitTorrent; charset=binary"))
    }

    @Test fun `a file named torrent as a chat app sends it is a torrent`() {
        for (type in listOf("application/octet-stream", "*/*", null, "", "binary/octet-stream", "application/x-download")) assertTrue("$type", Rules.isTorrent("Ubuntu 24.04.TORRENT", type))
    }

    @Test fun `other files are not torrents`() {
        assertFalse(Rules.isTorrent("photo.jpg", "image/jpeg"))
        assertFalse(Rules.isTorrent("photo.jpg", "application/octet-stream"))
        assertFalse(Rules.isTorrent("notes.torrent.txt", "text/plain"))
        // A name that says torrent with a type that says something else is believed by its type.
        assertFalse(Rules.isTorrent("fake.torrent", "image/png"))
        assertFalse(Rules.isTorrent(null, null))
    }

    // ── web page or file ───────────────────────────────────────────────────────────────────────────────────────────

    @Test fun `an HTML answer is a web page`() {
        assertEquals(Judged.Page, Rules.judge("text/html", "index.html", 3000))
        assertEquals(Judged.Page, Rules.judge("text/html; charset=utf-8", "watch", null))
        assertEquals(Judged.Page, Rules.judge("application/xhtml+xml", "page", 10))
    }

    @Test fun `a file is a file`() {
        assertEquals(Judged.File, Rules.judge("application/zip", "report.zip", 1_000_000))
        assertEquals(Judged.File, Rules.judge("video/mp4", "clip.mp4", null))
        assertEquals(Judged.File, Rules.judge("application/octet-stream", "file", null))
        assertEquals(Judged.File, Rules.judge("text/plain", "notes.txt", 12))
        // No type, but a name with an extension or a size: what a file server says.
        assertEquals(Judged.File, Rules.judge(null, "setup.exe", null))
        assertEquals(Judged.File, Rules.judge("", "file", 4096))
    }

    @Test fun `an answer that says nothing is asked about, not downloaded`() = assertEquals(Judged.Page, Rules.judge(null, "watch", null))

    @Test fun `the engine's probe answer is read`() {
        assertEquals(Judged.Page, Rules.judge(JSONObject().put("final_url", "https://e.com/").put("file_name", "index.html").put("size", JSONObject.NULL).put("content_type", "text/html")))
        assertEquals(Judged.File, Rules.judge(JSONObject().put("file_name", "a.zip").put("size", 10).put("content_type", JSONObject.NULL)))
        assertEquals(Judged.Page, Rules.judge(JSONObject().put("file_name", "watch").put("size", JSONObject.NULL).put("content_type", JSONObject.NULL)))
    }

    @Test fun `the server's name is used only when it is one`() {
        assertEquals("a.zip", Rules.goodName(" a.zip "))
        assertNull(Rules.goodName(""))
        assertNull(Rules.goodName("download"))
        assertNull(Rules.goodName("x".repeat(300)))
    }

    // ── how many are asked about ───────────────────────────────────────────────────────────────────────────────────

    @Test fun `only web addresses are asked about, and not too many`() {
        assertEquals(listOf("https://e.com/1"), Rules.toProbe(listOf("https://e.com/1", "ftp://e.com/2", "magnet:?xt=urn:btih:abc")))
        val many = (1..Rules.PROBE_LIMIT).map { "https://e.com/$it" }
        assertEquals(many, Rules.toProbe(many + "ftp://e.com/x"))
        assertNull(Rules.toProbe(many + "https://e.com/one-more"))
        assertEquals(emptyList<String>(), Rules.toProbe(listOf("magnet:?xt=urn:btih:abc")))
    }

    // ── what is already in the list ────────────────────────────────────────────────────────────────────────────────

    private fun preview(vararg items: Pair<Int, String>) = JSONObject().put(
        "items",
        JSONArray().apply { for ((line, outcome) in items) put(JSONObject().put("line", line).put("url", "u$line").put("outcome", outcome)) },
    )

    @Test fun `links the engine has already are counted and left out`() {
        val links = listOf("https://e.com/1", "https://e.com/2", "magnet:?xt=urn:btih:abc", "https://e.com/3")
        // The batch is the three web links, lines 1 to 3; the magnet is asked on its own.
        assertEquals("https://e.com/1\nhttps://e.com/2\nhttps://e.com/3", Rules.batchText(links))
        val s = Rules.split(links, preview(1 to "added", 2 to "already_added", 3 to "added"), setOf("magnet:?xt=urn:btih:abc"))
        assertEquals(listOf("https://e.com/1", "https://e.com/3"), s.fresh)
        assertEquals(2, s.duplicates)
    }

    @Test fun `the same address written twice counts once`() {
        val links = listOf("https://e.com/a", "HTTPS://E.COM/a")
        val s = Rules.split(links, preview(1 to "added", 2 to "duplicate_line"), emptySet())
        assertEquals(listOf("https://e.com/a"), s.fresh)
        assertEquals(1, s.duplicates)
    }

    @Test fun `a line the engine calls invalid stays, to be refused with its reason`() {
        val s = Rules.split(listOf("https://e.com/a", "mms://e.com/b"), preview(1 to "added", 2 to "invalid"), emptySet())
        assertEquals(2, s.fresh.size)
        assertEquals(0, s.duplicates)
    }

    @Test fun `without an answer from the engine nothing is left out`() =
        assertEquals(Rules.Split(listOf("https://e.com/a"), 0), Rules.split(listOf("https://e.com/a"), null, emptySet()))
}

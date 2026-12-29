// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.File

class BlocklistTest {
    private val shipped = Blocklist.read(File("src/main/assets/blocked_hosts.txt").readText())
    private val list = Blocklist(setOf("ads.example", "track.net"))

    @Test fun `a listed host and what lies under it are blocked, its neighbours are not`() {
        assertTrue(list.blocks("ads.example", "news.example"))
        assertTrue(list.blocks("A.B.Track.net", "news.example"))
        assertFalse(list.blocks("track.net.evil.example", "news.example"))
        assertFalse(list.blocks("notads.example", "news.example"))
        assertFalse(list.blocks(null, "news.example"))
    }

    @Test fun `a listed site works when it is the one being read`() {
        assertFalse(list.blocks("cdn.track.net", "www.track.net"))
        assertFalse(list.blocks("track.net", "track.net"))
    }

    /** Whole top-level domains, or an address instead of a name, would take sites away that nobody meant. */
    @Test fun `the shipped list holds host names only`() {
        assertTrue(shipped.size > 100)
        for (h in shipped) assertTrue(h, Regex("[a-z0-9-]+(\\.[a-z0-9-]+)+").matches(h))
        for (site in listOf("google.com", "www.google.com", "youtube.com", "googleapis.com", "gstatic.com", "cloudflare.com", "archive.org", "github.com", "mega.nz", "mediafire.com")) {
            assertFalse(site, Blocklist(shipped).blocks(site, "news.example"))
        }
    }
}

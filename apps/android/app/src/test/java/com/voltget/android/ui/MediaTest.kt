// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class MediaTest {
    @Test fun `streams and files are told apart by their address`() {
        for ((url, kind) in mapOf("https://a/x/master.m3u8?t=1" to "hls", "https://a/x.MPD" to "dash", "http://a/v.mp4#t=3" to "video", "https://a/s.mp3" to "audio"))
            assertEquals(url, kind, Media.of(url)?.kind)
    }

    @Test fun `a stream's pieces and everything else are not offered`() {
        for (url in listOf("https://a/seg1.ts", "https://a/seg1.m4s", "https://a/page", "https://mp4/", "https://a/?file=x.mp4", "blob:https://a/x.mp4", "data:video/mp4,x.mp4", "file:///x.mp4"))
            assertNull(url, Media.of(url))
    }
}

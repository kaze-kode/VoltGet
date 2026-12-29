// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import org.junit.Assert.assertEquals
import org.junit.Test

class LinksTest {
    @Test fun `a link is found in a sentence and loses its punctuation`() {
        assertEquals(listOf("https://example.com/a.zip"), Links.find("Get it here: https://example.com/a.zip."))
        assertEquals(listOf("https://example.com/a.zip"), Links.find("(https://example.com/a.zip)"))
        assertEquals(listOf("https://example.com/ملف.zip"), Links.find("حمّله من https://example.com/ملف.zip، ثم افتحه"))
    }

    @Test fun `a bracket that belongs to the link stays`() =
        assertEquals(listOf("https://en.wikipedia.org/wiki/Volt_(unit)"), Links.find("see https://en.wikipedia.org/wiki/Volt_(unit)"))

    @Test fun `several links come once each and in order`() =
        assertEquals(listOf("http://a/1", "ftp://b/2", "magnet:?xt=urn:btih:abc"), Links.find("http://a/1\nftp://b/2 http://a/1 magnet:?xt=urn:btih:abc"))

    @Test fun `what VoltGet cannot download is not a link`() {
        for (no in listOf("", "hello", "javascript:alert(1)", "file:///etc/hosts", "intent://x#Intent;end", "content://x/1", "data:text/plain,hi")) assertEquals(no, emptyList<String>(), Links.find(no))
    }

    @Test fun `a very long text ends`() = assertEquals(500, Links.find((1..2000).joinToString(" ") { "https://e.com/$it" }).size)
}

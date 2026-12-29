// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import com.voltget.android.core.Engine
import com.voltget.android.core.EngineException
import com.voltget.android.core.Kept
import kotlinx.coroutines.runBlocking
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** What becomes of several links at once, and of files that were to be deleted. */
class AddingTest {
    @Test
    fun `every link is tried, and only the refused ones are left`() = runBlocking {
        val asked = ArrayList<String>()
        val t = addEach(listOf("a", "b", "c", "d")) { link ->
            asked += link
            if (link == "b" || link == "d") throw EngineException("invalid", "no $link")
        }
        assertEquals(listOf("a", "b", "c", "d"), asked)
        assertEquals(2, t.added)
        assertEquals("b\nd", t.left)
        assertEquals("the reason of the first one is the one that is said", "no b", t.refused.first().message)
        assertFalse(t.whole)
    }

    @Test
    fun `all added is nothing to speak of, and none added leaves them all`() = runBlocking {
        assertTrue(addEach(listOf("a", "b")) {}.whole)
        val none = addEach(listOf("a", "b")) { throw EngineException("invalid", "no") }
        assertEquals(0, none.added)
        assertEquals("a\nb", none.left)
    }

    @Test
    fun `a silent engine is not asked for each of the others`() = runBlocking {
        var asked = 0
        val t = addEach(listOf("a", "b", "c", "d")) { if (++asked == 2) throw EngineException(Engine.NO_ANSWER_YET, "") }
        assertEquals(2, asked)
        assertEquals(1, t.added)
        assertEquals("b\nc\nd", t.left)
        val last = addEach(listOf("a", "b")) { if (it == "b") throw EngineException(Engine.NO_ANSWER_YET, "") }
        assertEquals(1 to "b", last.added to last.left)
    }

    @Test
    fun `a batch is counted by what became of each line`() {
        val t = Tally.of(JSONObject("""{"items":[
            {"line":1,"index":0,"url":"https://a/1","outcome":"added","id":7},
            {"line":1,"index":1,"url":"https://a/2","outcome":"already_added","id":3},
            {"index":2,"url":"https://a/2","outcome":"duplicate_line","line":1},
            {"line":1,"index":3,"url":"https://a/3","outcome":"failed","message":"disk: full"},
            {"line":2,"url":"x","outcome":"invalid","reason":"not_a_url"}]}"""))
        assertEquals(1, t.added)
        assertEquals(2, t.known)
        assertEquals(listOf(Refused("https://a/3", "failed", "disk: full"), Refused("x", "not_a_url")), t.refused)
        assertTrue(Tally.of(JSONObject("""{"items":[{"line":1,"url":"https://a/1","outcome":"added","id":7}]}""")).whole)
        assertEquals("an outcome of a later engine is not called added", 0, Tally.of(JSONObject("""{"items":[{"url":"u","outcome":"parked"}]}""")).added)
    }

    @Test
    fun `a checksum counts only where its field is shown`() {
        val sum = "ab".repeat(32)
        assertEquals("spaces and capitals are taken", sum, Checksum256("  ${sum.uppercase()}\n", true).value)
        assertTrue(Checksum256(sum, true).good)
        for (bad in listOf("a", sum.dropLast(1), sum + "a", sum.dropLast(1) + "g")) {
            assertFalse(bad, Checksum256(bad, true).good)
            assertTrue("it held up an addition it does not belong to", Checksum256(bad, false).good)
            assertNull(Checksum256(bad, false).value)
        }
        assertTrue(Checksum256(" ", true).good)
        assertNull(Checksum256(" ", true).value)
        assertNull(Checksum256(sum, false).value)
    }

    private fun kept(vararg reasons: Pair<String, Int>, listed: Boolean = false, more: Int = 0) = Kept(1, "a", mapOf(*reasons), reasons.sumOf { it.second } + more, listed)

    @Test
    fun `what stays is said with its main reason`() {
        assertEquals(Staying(1, listOf(Stays.Changed), folder = false, listed = false), staying(listOf(kept("replaced" to 1))))
        assertEquals(listOf(Stays.Uncertain, Stays.Changed), staying(listOf(kept("replaced" to 2, "link" to 1, "not_recorded" to 1, "not_this_downloads" to 1, "your_own" to 1))).why)
        assertEquals("one of a later engine", listOf(Stays.Uncertain), staying(listOf(kept("haunted" to 1))).why)
        assertEquals("all are counted, not only those named", 1200, staying(listOf(kept("replaced" to 100, more = 1100))).files)
    }

    @Test
    fun `what keeps a download in the list comes first`() {
        val s = staying(listOf(kept("replaced" to 5), kept("in_use" to 1, listed = true)))
        assertEquals(Staying(6, listOf(Stays.Stuck, Stays.Changed), folder = false, listed = true), s)
    }

    @Test
    fun `a folder with other files in it is no file that stays`() {
        assertEquals(Staying(0, emptyList(), folder = true, listed = false), staying(listOf(kept("other_files" to 1))))
        assertEquals(1, staying(listOf(kept("other_files" to 1), kept("replaced" to 1))).files)
    }
}

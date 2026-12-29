// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** Answers and events in every order they can be read in. The rows are words here: what they say is not the point. */
class OrderTest {
    private val order = Order()

    @Test
    fun `answers that come in the order they were asked for are all taken`() {
        val list = order.ask()
        assertEquals(mapOf(1L to "queued"), order.all(list, emptyMap(), mapOf(1L to "queued")))
        order.said(1)
        assertTrue(order.one(1, order.ask()))
        assertTrue(order.one(1, order.ask()))
        val again = order.ask()
        assertEquals(mapOf(1L to "done", 2L to "queued"), order.all(again, mapOf(1L to "running"), mapOf(1L to "done", 2L to "queued")))
    }

    @Test
    fun `an older answer about a download does not undo a later one`() {
        val first = order.ask()
        val second = order.ask()
        assertTrue(order.one(1, second))
        assertFalse(order.one(1, first))
        assertTrue("another download has an order of its own", order.one(2, first))
    }

    @Test
    fun `an answer asked for before an event does not undo the event`() {
        val asked = order.ask()
        order.said(1)
        assertFalse(order.one(1, asked))
        assertTrue(order.one(1, order.ask()))
    }

    @Test
    fun `an answer after the removal does not bring the row back`() {
        val asked = order.ask()
        order.said(1)
        assertFalse(order.one(1, asked))
        // Nor once a whole list without it was read, when nothing is kept of it any more.
        assertEquals(emptyMap<Long, String>(), order.all(order.ask(), emptyMap(), emptyMap()))
        assertFalse(order.one(1, asked))
    }

    @Test
    fun `a list asked for before a removal does not bring the row back`() {
        val asked = order.ask()
        order.said(1)
        assertEquals(mapOf(2L to "new"), order.all(asked, mapOf(2L to "old"), mapOf(1L to "running", 2L to "new")))
    }

    @Test
    fun `a list asked for before an addition keeps what was added`() {
        val asked = order.ask()
        order.said(3)
        assertEquals(mapOf(1L to "new", 3L to "added"), order.all(asked, mapOf(1L to "old", 3L to "added"), mapOf(1L to "new")))
    }

    @Test
    fun `a list asked for before a change of state keeps the state`() {
        val asked = order.ask()
        order.said(1)
        assertEquals(mapOf(1L to "paused", 2L to "new"), order.all(asked, mapOf(1L to "paused", 2L to "old"), mapOf(1L to "running", 2L to "new")))
        assertEquals("the next list knows it", mapOf(1L to "from the list"), order.all(order.ask(), mapOf(1L to "paused"), mapOf(1L to "from the list")))
    }

    @Test
    fun `an answer about one download outlives a list asked for before it`() {
        val list = order.ask()
        assertTrue(order.one(1, order.ask()))
        assertEquals(mapOf(1L to "later"), order.all(list, mapOf(1L to "later"), mapOf(1L to "earlier")))
    }

    @Test
    fun `an older list after a newer one is not taken`() {
        val first = order.ask()
        val second = order.ask()
        assertEquals(mapOf(1L to "new"), order.all(second, emptyMap(), mapOf(1L to "new")))
        assertNull(order.all(first, mapOf(1L to "new"), mapOf(1L to "old")))
        assertFalse("nor an answer about one from before the list", order.one(1, first))
    }
}

// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

/**
 * Which of two things heard about the list is the newer one.
 *
 * The engine answers calls on several threads and tells its events on one of their own, so an answer asked for early may
 * be read late: a row read before its download was removed would bring it back, and a whole list asked for before a
 * download was added would take it away again. Each question therefore gets a ticket before it is sent, each event one
 * when it is applied, and an answer counts only where nothing with a later ticket has spoken.
 *
 * Progress is not counted: it changes only a row that is there, and the next one puts it right. Not safe for several
 * threads by itself: whoever uses it holds one lock over the check and over what it writes.
 */
internal class Order {
    private var clock = 0L

    /** The ticket of the last whole list that was taken. */
    private var whole = 0L

    /** The ticket of what was last heard of one download, where that is later than [whole]. One removed is among them. */
    private val heard = HashMap<Long, Long>()

    /** The ticket for a question, taken before it is sent. */
    fun ask(): Long = ++clock

    /** An event told of [id]: what was asked before now may not know of it. */
    fun said(id: Long) {
        heard[id] = ++clock
    }

    /** Whether the answer about one download, asked for with the ticket [asked], is still the newest word on it. */
    fun one(id: Long, asked: Long): Boolean {
        if (asked <= maxOf(whole, heard[id] ?: 0)) return false
        heard[id] = asked
        return true
    }

    /**
     * The list once the whole one asked for with the ticket [asked] is read: [fresh], but for the downloads heard of
     * since, which stay as they are in [old], there or not. `null` where a later whole list was read already.
     */
    fun <T : Any> all(asked: Long, old: Map<Long, T>, fresh: Map<Long, T>): Map<Long, T>? {
        if (asked <= whole) return null
        whole = asked
        heard.values.removeAll { it <= asked }
        if (heard.isEmpty()) return fresh
        val out = LinkedHashMap<Long, T>()
        for ((id, row) in fresh) (if (id in heard) old[id] else row)?.let { out[id] = it }
        for (id in heard.keys) old[id]?.let { out[id] = it }
        return out
    }
}

// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import com.voltget.android.core.Download
import com.voltget.android.core.Engine
import com.voltget.android.core.Prefs
import com.voltget.android.core.State
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assume.assumeNotNull
import org.junit.Test
import org.junit.runner.RunWith

/**
 * For the adb-driven share checks (Tools/android/share): set the behaviour before a share from the shell, and look at
 * the engine's list after one, without removing anything (unlike [OnScreen]). Each does nothing without its argument.
 */
@RunWith(AndroidJUnit4::class)
class ShareCheck {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val context = instrumentation.targetContext
    private val args = InstrumentationRegistry.getArguments()
    private val patience = (args.getString("patience")?.toLong() ?: 120) * 1000

    /** `-e mode ask|queue|now -e review true|false` */
    @Test
    fun setTheBehaviour() {
        val mode = args.getString("mode")
        assumeNotNull(mode)
        allowEverything()
        Prefs.of(context).shareMode = mode!!
        Prefs.of(context).reviewTorrents = args.getString("review") == "true"
        // On the disk before the process ends with this test.
        context.getSharedPreferences("app", 0).edit().commit()
    }

    /** `-e expect <address or "magnet">` and `-e state completed|any|none`: the engine's list has it (or has not). */
    @Test
    fun theListHasTheShare() {
        val expect = args.getString("expect")
        assumeNotNull(expect)
        val state = args.getString("state") ?: "any"
        Engine.start(context)
        runBlocking {
            Engine.ready()
            fun match(d: Download) = when (expect) {
                "magnet" -> d.url.startsWith("magnet:", true)
                "torrent" -> d.torrent != null   // from a .torrent file (its address is a magnet made from the info hash)
                else -> d.url == expect
            }
            if (state == "none") {
                check(Engine.downloads.value.values.none { match(it) }) { "in the list: ${Engine.downloads.value.values}" }
                return@runBlocking
            }
            val d = withTimeout(patience) { Engine.downloads.first { all -> all.values.any { match(it) } } }.values.first { match(it) }
            println("share check: ${d.id} ${d.state} ${d.name}")
            if (state == "completed") withTimeout(patience) { Engine.downloads.first { it[d.id]?.state == State.Completed } }
            if (state == "idle") check(!d.state.active && d.state != State.Completed) { "started: $d" }
        }
    }

    /** `-e clear true`: an empty list, before the next case. */
    @Test
    fun clearTheList() {
        assumeNotNull(args.getString("clear"))
        Engine.start(context)
        runBlocking {
            Engine.ready()
            for (id in Engine.downloads.value.keys) Engine.call("remove", "id" to id, "deleteFile" to true)
        }
    }
}

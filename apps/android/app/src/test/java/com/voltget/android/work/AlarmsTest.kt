// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.work

import android.content.pm.PackageManager
import com.voltget.android.core.Engine
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import kotlinx.coroutines.withTimeoutOrNull
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** B-17: a phone restarted in the first seconds of a download must still start VoltGet again. */
class AlarmsTest {
    @Test
    fun theRestartReceiverIsWrittenToDiskAtOnceWhenSwitchedOn() {
        for (sdk in 30..37) assertEquals(PackageManager.DONT_KILL_APP or PackageManager.SYNCHRONOUS, Alarms.restartFlags(sdk, on = true))
        // Before Android 11 there is no such flag: Android writes it some seconds later (LIMITATIONS.md).
        for (sdk in 26..29) assertEquals(PackageManager.DONT_KILL_APP, Alarms.restartFlags(sdk, on = true))
    }

    @Test
    fun switchingItOffNeedNotWaitForTheDisk() {
        for (sdk in 26..37) assertEquals(PackageManager.DONT_KILL_APP, Alarms.restartFlags(sdk, on = false))
    }

    @Test
    fun everyCallThatSetsADownloadGoingIsAnnouncedFirst() {
        // What the screens, the notification and the browser call to start something (grep `call("` in main).
        for (m in listOf("create", "create_batch", "media_create", "start", "resume", "retry_now", "start_queue", "download_again", "release_hold", "apply_refresh")) {
            assertTrue(m, m in Engine.STARTS)
        }
    }

    /** B-29: the engine reads the rules before it is ready; the alarm must still be set when it becomes ready. */
    @Test
    fun theAlarmIsSetWhenTheEngineBecomesReadyWithRulesItReadBefore() = runBlocking {
        val rules = MutableStateFlow(emptyList<Int>())
        val status = MutableStateFlow<Engine.Status>(Engine.Status.Starting)
        val armed = Channel<List<Int>>(Channel.UNLIMITED)
        val watch = launch { Alarms.whenReady(rules, status).collect { armed.send(it) } }
        rules.value = listOf(1)
        assertNull("not ready: nothing set yet", withTimeoutOrNull(300) { armed.receive() })
        status.value = Engine.Status.Ready
        assertEquals("ready: set once, with the rules read before", listOf(1), withTimeout(5_000) { armed.receive() })
        rules.value = listOf(1, 2)
        assertEquals("a change of the rules sets it again", listOf(1, 2), withTimeout(5_000) { armed.receive() })
        status.value = Engine.Status.Broken("gone")
        rules.value = listOf(3)
        assertNull("not while the engine is broken", withTimeoutOrNull(300) { armed.receive() })
        watch.cancel()
    }
}

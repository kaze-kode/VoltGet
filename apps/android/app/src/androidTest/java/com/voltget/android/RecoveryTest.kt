// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.content.ComponentName
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.SystemClock
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import com.voltget.android.core.Engine
import com.voltget.android.core.MAIN_QUEUE
import com.voltget.android.core.State
import com.voltget.android.work.Restart
import kotlinx.coroutines.runBlocking
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith
import java.util.Calendar

/**
 * Preview 4: what keeps a download going when the phone does something else. Same origin as [EngineTest]. The cases
 * that end the process or the phone are scripts (packaging/android/qa): process-death, phone-restart, app-update,
 * network-change.
 */
@RunWith(AndroidJUnit4::class)
class RecoveryTest : OnScreen() {
    private val restart get() = ComponentName(context, Restart::class.java)

    private fun pause(id: Long) = runBlocking { Engine.call("pause", "id" to id); Unit }

    /**
     * B-17. The receiver that starts VoltGet after a restart of the phone is on before the engine has even heard of
     * the download, so a restart in that second finds it (phone-restart.sh RUN_FOR=0 shows it is also on the disk).
     */
    @Test
    fun aStartIsRememberedForARestartBeforeTheEngineHearsOfIt() {
        context.packageManager.setComponentEnabledSetting(restart, PackageManager.COMPONENT_ENABLED_STATE_DEFAULT, PackageManager.DONT_KILL_APP)
        var seen = -1
        val was = Engine.beforeStart
        Engine.beforeStart = { method -> was?.invoke(method); seen = context.packageManager.getComponentEnabledSetting(restart) }
        try {
            val id = create(47402)
            assertEquals("the receiver when the engine was asked", PackageManager.COMPONENT_ENABLED_STATE_ENABLED, seen)
            until(id) { it.state == State.Downloading }
            assertEquals(PackageManager.COMPONENT_ENABLED_STATE_ENABLED, context.packageManager.getComponentEnabledSetting(restart))
            pause(id)
        } finally {
            Engine.beforeStart = was
        }
    }

    /** 4f2295d2, 64ee9eb8 on Android: a Resume right after a Pause while the download is still starting is not lost. */
    @Test
    fun aResumeRightAfterAPauseWhileStartingIsKept() {
        for (round in 1..3) {
            val id = create(47402)
            runBlocking {
                Engine.call("pause", "id" to id)
                Engine.call("resume", "id" to id)
            }
            val going = until(id, 120) { it.state == State.Downloading && it.done > 0 }
            SystemClock.sleep(3000)
            val now = Engine.downloads.value[id]!!
            assertTrue("round $round: $now", now.state == State.Downloading && now.done >= going.done)
            runBlocking { Engine.call("remove", "id" to id, "deleteFile" to true) }
        }
    }

    /**
     * 5211e830 on Android: a rule saved some seconds before its minute starts its queue at that minute, not at the
     * engine's next look (every 15 s). Saved 8 to 12 s before the minute, as the desktop's real-clock test does.
     */
    @Test
    fun aRuleSavedJustBeforeItsMinuteStartsTheQueueOnTime() {
        val id = create(47401, "start_immediately" to false)
        until(id) { it.state == State.Queued || it.state == State.Paused }
        runBlocking { Engine.call("stop_queue", "queue" to MAIN_QUEUE) }
        // Into the window 48..52 s of a minute.
        while (Calendar.getInstance().get(Calendar.SECOND).let { it < 48 || it > 52 }) SystemClock.sleep(200)
        val at = Calendar.getInstance().apply { add(Calendar.MINUTE, 1); set(Calendar.SECOND, 0); set(Calendar.MILLISECOND, 0) }
        val rule = JSONObject().put("queue", MAIN_QUEUE).put("action", "start_queue").put("days", JSONArray(List(7) { true }))
            .put("minute", at.get(Calendar.HOUR_OF_DAY) * 60 + at.get(Calendar.MINUTE)).put("enabled", true).put("date", JSONObject.NULL)
        runBlocking { Engine.call("add_schedule_rule", "rule" to rule) }
        until(id, 90) { it.state.active || it.state == State.Completed }
        val late = System.currentTimeMillis() - at.timeInMillis
        android.util.Log.i("RecoveryTest", "the queue started $late ms after its minute")
        // The engine's own look comes every 15 s; a slow emulator needs some seconds of its own.
        assertTrue("started $late ms after its minute", late in -1000..6000)
    }

    /**
     * Not a check by itself: the first half of `packaging/android/qa/schedule-doze.sh`, which asks for it with
     * `-e schedule_in <minutes>`, and skipped otherwise. A slow download waits, its queue stopped, for a rule that
     * starts the queue that many minutes from now; the script then puts the phone into Doze, or restarts it, with
     * VoltGet closed, and sees whether it starts on time.
     */
    @Test
    fun aRuleIsLeftForTheShell() {
        val minutes = InstrumentationRegistry.getArguments().getString("schedule_in")?.toInt()
        assumeTrue("only for schedule-doze.sh", minutes != null)
        val id = create(47407, "start_immediately" to false)
        until(id) { it.state == State.Queued || it.state == State.Paused }
        runBlocking { Engine.call("stop_queue", "queue" to MAIN_QUEUE) }
        val at = Calendar.getInstance().apply { add(Calendar.MINUTE, minutes!!); set(Calendar.SECOND, 0); set(Calendar.MILLISECOND, 0) }
        val rule = JSONObject().put("queue", MAIN_QUEUE).put("action", "start_queue").put("days", JSONArray(List(7) { true }))
            .put("minute", at.get(Calendar.HOUR_OF_DAY) * 60 + at.get(Calendar.MINUTE)).put("enabled", true).put("date", JSONObject.NULL)
        runBlocking { Engine.call("add_schedule_rule", "rule" to rule) }
        SystemClock.sleep(3000)
        assertFalse("it waits for its rule", Engine.downloads.value[id]!!.state.active)
        android.util.Log.i("RecoveryTest", "rule at ${at.timeInMillis}")
    }

    /**
     * For publish-conflict.sh (B-37, B-33): one download of 47407 to its end, with VoltGet open; the shell puts what
     * is in the way first (a file at the name, or a media store entry with no file) and judges the name it took.
     */
    @Test
    fun aDownloadIsFinishedForTheShell() {
        assumeTrue("only for publish-conflict.sh", InstrumentationRegistry.getArguments().getString("publish") != null)
        val id = create(47407)
        val d = until(id, 900) { it.state.ended }
        android.util.Log.i("RecoveryTest", "ended ${d.state} at ${d.path}")
        assertEquals("$d", State.Completed, d.state)
    }

    /**
     * In the background the download is held by Android's transfer job (Android 14 and later) or the foreground
     * service with its wake lock (8 to 13), and both are let go when nothing downloads any more.
     */
    @Test
    fun theBackgroundHoldIsTakenWhileItDownloadsAndLetGoAfter() {
        // For the log only, nothing is judged by it: what the main thread does 10, 15 and 20 s after the start.
        kotlin.concurrent.thread(isDaemon = true) {
            for (at in listOf(10, 15, 20)) {
                SystemClock.sleep(if (at == 10) 10_000 else 5000)
                val main = android.os.Looper.getMainLooper().thread
                android.util.Log.i("RecoveryTest", "sample $at s: ${main.state}")
                main.stackTrace.forEach { android.util.Log.i("RecoveryTest", "sample $at s: $it") }
            }
        }
        open(Intent(Intent.ACTION_MAIN))
        val id = create(47402)
        until(id) { it.state == State.Downloading && it.done > 0 }
        device.pressHome()
        val left = SystemClock.uptimeMillis()
        // The app asks Android on its main thread. On an emulator with a calculated processor that thread stood still for
        // 15 s and more over the first screen (Choreographer: 874 frames skipped), so a look after 3 s came too early.
        // Later than 5 s: what that thread does then goes into the log, once. Work of VoltGet's own there would be a fault.
        var stack = false
        while (!held().first && SystemClock.uptimeMillis() - left < 45_000) {
            if (!stack && SystemClock.uptimeMillis() - left > 5000) {
                stack = true
                android.os.Looper.getMainLooper().thread.stackTrace.forEach { android.util.Log.i("RecoveryTest", "main thread: $it") }
            }
            SystemClock.sleep(1000)
        }
        val (taken, what) = held()
        android.util.Log.i("RecoveryTest", "held $taken ${SystemClock.uptimeMillis() - left} ms after Home: $what")
        assertTrue("while it downloads: $what", taken)
        assertTrue("it still downloads: ${Engine.downloads.value[id]}", Engine.downloads.value[id]!!.state.active)
        pause(id)
        until(id) { it.state == State.Paused }
        val end = SystemClock.uptimeMillis() + 60_000
        while (held().first && SystemClock.uptimeMillis() < end) SystemClock.sleep(1000)
        assertFalse("after the pause: ${held()}", held().first)
    }

    /** What the app itself holds and has asked Android for. */
    private fun mine(): String {
        val holder = runCatching {
            com.voltget.android.work.Transfers::class.java.getDeclaredField("holder").apply { isAccessible = true }.get(com.voltget.android.work.Transfers)
        }.getOrElse { "?" }
        val pending = context.getSystemService(android.app.job.JobScheduler::class.java).allPendingJobs.map { it.id }
        return "app holder: ${holder?.javaClass?.simpleName}, app pending jobs: $pending"
    }

    /** Whether something holds VoltGet now, and what Android said. */
    private fun held(): Pair<Boolean, String> {
        val p = context.packageName
        return if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) {
            val job = shell("cmd jobscheduler get-job-state $p 1").trim()
            val plain = shell("cmd jobscheduler get-job-state $p 2").trim()
            val service = shell("dumpsys activity services $p/com.voltget.android.work.TransferService")
            val running = job.startsWith("active") || plain.startsWith("active") || "isForeground=true" in service
            running to "job 1: $job, job 2: $plain, service: ${"isForeground=true" in service}, ${mine()}"
        } else {
            val service = shell("dumpsys activity services $p/com.voltget.android.work.TransferService")
            val lock = shell("dumpsys power").lines().any { "VoltGet:downloads" in it }
            ("isForeground=true" in service && lock) to "service: ${"isForeground=true" in service}, wake lock: $lock"
        }
    }
}

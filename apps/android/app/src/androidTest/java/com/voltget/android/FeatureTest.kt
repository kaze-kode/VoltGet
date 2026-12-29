// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.content.Intent
import android.media.MediaExtractor
import android.media.MediaFormat
import android.os.SystemClock
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.uiautomator.By
import com.voltget.android.core.Engine
import com.voltget.android.core.MAIN_QUEUE
import com.voltget.android.core.Prefs
import com.voltget.android.core.State
import com.voltget.android.core.Storage
import com.voltget.android.core.WebData
import com.voltget.android.ui.allowance
import kotlinx.coroutines.runBlocking
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeNotNull
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.util.Calendar

/** What Preview 3 added, on the screen and against the same origin as [EngineTest]. */
@RunWith(AndroidJUnit4::class)
class FeatureTest : OnScreen() {
    private val more get() = "http://$origin:47406/more"

    /** HLS with its picture and its sound apart becomes one MP4 without FFmpeg. */
    @Test
    fun aStreamWithItsSoundApartBecomesOneFile() {
        browse(more)
        find(tag("media")).click()
        find(tag("media-choice-0")).click()
        find(tag("media-download")).click()
        val id = runBlocking { withinTime { Engine.downloads.value.keys.singleOrNull() } }
        val d = until(id) { it.state.ended }
        assertEquals("$d", State.Completed, d.state)
        // The kind of file is known at the end only, and the name follows the state by a moment.
        val path = until(id, 30) { it.path.endsWith(".mp4") }.path
        val x = MediaExtractor()
        x.setDataSource(path)
        val count = HashMap<String, Int>()
        val kinds = (0 until x.trackCount).map { x.selectTrack(it); x.getTrackFormat(it).getString(MediaFormat.KEY_MIME)!! }
        while (x.sampleTrackIndex >= 0) {
            count.merge(kinds[x.sampleTrackIndex], 1, Int::plus)
            x.advance()
        }
        x.release()
        assertEquals(mapOf("video/avc" to 100, "audio/mp4a-latm" to 174), count)
    }

    private fun <T : Any> withinTime(get: () -> T?): T {
        val end = SystemClock.uptimeMillis() + patience
        while (SystemClock.uptimeMillis() < end) {
            get()?.let { return it }
            SystemClock.sleep(200)
        }
        throw AssertionError("not in time; the engine has ${Engine.downloads.value.values}")
    }

    @Test
    fun aLinkWithAWindowOfItsOwnOpensATab() {
        browse(more)
        press(By.textContains("Open another page"))
        find(By.textContains("The other page"))
        val before = tabs()
        find(tag("tabs")).click()
        find(By.res(java.util.regex.Pattern.compile("tab-close-\\d+")))
        // The one shown is the pop-up; closing it goes back to the page that opened it.
        find(By.text("Pop-up"))
        device.findObjects(By.desc(context.getString(R.string.close))).last().click()
        device.pressBack()
        find(By.textContains("Open another page"))
        assertEquals(before - 1, tabs())
    }

    /** As the button says it, which Compose gives to a child of it. */
    private fun tabs(): Int = find(tag("tabs")).let {
        withinTime { (1..40).firstOrNull { n -> device.hasObject(By.desc(context.resources.getQuantityString(R.plurals.browser_tabs_open, n, n))) } }
    }

    @Test
    fun aFileThePageMadeIsSaved() {
        val folder = File(Storage.defaultFolder(context).path)
        folder.listFiles { f -> f.name.startsWith("notes") }?.forEach { it.delete() }
        browse(more)
        find(By.textContains("Save notes")).click()
        val file = withinTime { File(folder, "notes.txt").takeIf { it.length() > 0 } }
        assertEquals("made by the page", file.readText())
        file.delete()
    }

    @Test
    fun aServersSignInWindowIsAnswered() {
        browse(more)
        find(By.textContains("Members")).click()
        find(tag("login-user")).text = "ann"
        find(tag("login-password")).text = "secret"
        find(tag("login-save")).click()
        find(By.textContains("Welcome"))
    }

    @Test
    fun aPrivateTabHasCookiesOfItsOwnAndLeavesNoHistory() {
        browse("http://$origin:47406/")
        find(By.textContains("report.zip"))
        go(more)
        find(By.textContains("cookie: session=abc"))
        find(tag("tabs")).click()
        find(tag("tab-new"))
        val private = device.findObject(tag("tab-private"))
        // An old WebView has no second cookie jar, and then the button is not there.
        assumeNotNull(private)
        private.click()
        val before = WebData.of(context).history.value.size
        go(more)
        find(By.textContains("cookie: none"))
        assertEquals(before, WebData.of(context).history.value.size)
        assertFalse(WebData.of(context).tabs.isEmpty())
        // What a private tab was given is gone with the last of them, not only with the app.
        go("http://$origin:47406/")
        find(By.textContains("report.zip"))
        go(more)
        find(By.textContains("cookie: session=abc"))
        find(tag("tabs")).click()
        find(By.text(context.getString(R.string.browser_close_all))).click()
        find(tag("tabs")).click()
        find(tag("tab-private")).click()
        go(more)
        find(By.textContains("cookie: none"))
        find(tag("tabs")).click()
        find(By.text(context.getString(R.string.browser_close_all))).click()
    }

    @Test
    fun aFileThePageOpensInAWindowOfItsOwnIsSaved() {
        browse(more)
        find(By.textContains("Save invoice")).click()
        val folder = File(Storage.defaultFolder(context).path)
        withinTime { folder.listFiles()?.firstOrNull { it.name.startsWith("download") && it.length() == 10L } }.delete()
    }

    @Test
    fun theListIsSearchedAndSeveralAreRemovedAtOnce() {
        val first = create(47401, "file_name" to "holiday.zip")
        val second = create(47403, "file_name" to "lecture.mp4")
        for (id in listOf(first, second)) until(id) { it.state == State.Completed }
        open(Intent(Intent.ACTION_MAIN))
        find(tag("search")).click()
        find(tag("search-field")).text = "LECT"
        gone(tag("download-$first"))
        find(tag("download-$second"))
        // One "back" for the keyboard, if the device shows one, and one for the search.
        while (device.findObject(tag("search-field")) != null) {
            device.pressBack()
            device.waitForIdle()
            android.os.SystemClock.sleep(1000)
            instrumentation.uiAutomation.run { serviceInfo = serviceInfo }
        }
        choose(find(tag("download-$first")))
        find(tag("download-$second")).click()
        find(tag("chosen-remove")).click()
        val path = Engine.downloads.value[first]!!.path
        find(tag("remove-yes")).click()
        find(tag("paste"))
        assertTrue(Engine.downloads.value.isEmpty())
        // "Delete the files too" was off.
        assertTrue(File(path).delete())
    }

    /** A link that ran out: another address with the same file takes over, and what is there is kept. */
    @Test
    fun aNewAddressGoesOnFromWhereTheOldOneWas() {
        // Held back, or it is whole before a slow device has found the menu.
        val id = create(47402, limit = 60_000)
        until(id) { it.done > 1_000_000 }
        open(Intent(Intent.ACTION_MAIN))
        properties(id)
        find(tag("details-more")).click()
        find(By.text(context.getString(R.string.refresh_title))).click()
        until(id) { it.state == State.Paused }
        val had = Engine.downloads.value[id]!!.done
        find(tag("refresh-link")).text = "http://$origin:47408/file"
        find(tag("refresh-check")).click()
        assertEquals(context.getString(R.string.refresh_same), find(tag("refresh-verdict").text(context.getString(R.string.refresh_same))).text)
        find(tag("refresh-apply")).click()
        runBlocking { Engine.call("set_limit", "id" to id, "bps" to JSONObject.NULL) }
        val d = until(id) { assertTrue("it started over: $it", it.done >= had * 9 / 10); it.state.ended }
        assertEquals(State.Completed, d.state)
        assertEquals(24L * 1024 * 1024, File(d.path).length())
    }

    @Test
    fun aScheduleStartsItsQueueAndWakesTheApp() {
        val id = create(47401, "start_immediately" to false)
        until(id) { it.state == State.Queued || it.state == State.Paused }
        val at = Calendar.getInstance().apply { add(Calendar.MINUTE, 2) }
        val rule = JSONObject().put("queue", MAIN_QUEUE).put("action", "start_queue").put("days", JSONArray(List(7) { true }))
            .put("minute", at.get(Calendar.HOUR_OF_DAY) * 60 + at.get(Calendar.MINUTE)).put("enabled", true).put("date", JSONObject.NULL)
        runBlocking { Engine.call("stop_queue", "queue" to MAIN_QUEUE); Engine.call("add_schedule_rule", "rule" to rule) }
        // Android was asked to wake VoltGet for it.
        withinTime { shell("dumpsys alarm").takeIf { "${context.packageName}/com.voltget.android.work.Wake" in it } }
        assertFalse(Engine.downloads.value[id]!!.state.ended)
        assertEquals(State.Completed, until(id, 240) { it.state.ended }.state)
    }

    @Test
    fun downloadsWaitForTheChargerAndGoOnByThemselves() {
        try {
            shell("dumpsys battery unplug")
            Prefs.of(context).onlyCharging = true
            val id = create(47402)
            until(id) { it.waiting == "offline" }
            open(Intent(Intent.ACTION_MAIN))
            find(tag("resting"))
            shell("dumpsys battery reset")
            shell("dumpsys battery set ac 1")
            until(id) { it.done > 0 && it.state == State.Downloading }
            gone(tag("resting"))
        } finally {
            shell("dumpsys battery reset")
        }
    }

    @Test
    fun anAllowanceIsSetAndTakenAway() {
        open(Intent(Intent.ACTION_MAIN))
        // Round 2.1: the allowance is under When and how.
        find(tag("nav-When")).click()
        scrollTo(tag("set-allowance")).click()
        find(tag("allowance")).text = "2.5"
        find(tag("allowance-save")).click()
        val q = withinTime { runBlocking { allowance() } }
        assertEquals(2_500_000_000L, q.limit)
        assertNotNull(q.resetsAt)
        runBlocking { Engine.call("remove_quota", "quota_id" to q.id) }
    }

    /** Every address of a range at once, from one line, each with what was chosen for all of them. */
    @Test
    fun aRangeOfAddressesIsCountedOut() {
        share("http://$origin:47403/part[1-3].bin")
        find(tag("add-many"))
        scrollTo(tag("add-more")).click()
        scrollTo(tag("add-limit")).click()
        find(tag("limit")).text = "900"
        press(text(R.string.save))
        find(tag("add-start")).click()
        withinTime { Engine.downloads.value.takeIf { it.size == 3 } }
        assertTrue("${Engine.downloads.value.values}", Engine.downloads.value.values.all { it.limitBps == 900_000L })
        for (id in Engine.downloads.value.keys) until(id) { it.state == State.Completed }
    }
}

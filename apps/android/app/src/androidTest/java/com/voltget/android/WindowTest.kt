// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.content.Intent
import android.os.Build
import android.os.SystemClock
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.uiautomator.By
import com.voltget.android.core.Engine
import com.voltget.android.core.State
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File

/** The window as a person uses it, on the screen. Needs the same origin as [EngineTest]. */
@RunWith(AndroidJUnit4::class)
class WindowTest : OnScreen() {
    @Test
    fun aSharedLinkIsDownloadedOnlyWhenThePersonSaysSo() {
        share("Look at this: http://$origin:47401/file.")
        assertEquals("http://$origin:47401/file", find(tag("add-link")).text)
        find(tag("add-size"))
        assertTrue("a shared link must not start by itself", Engine.downloads.value.isEmpty())
        find(tag("add-start")).click()
        find(text(R.string.state_completed))
        val d = Engine.downloads.value.values.single()
        assertEquals(State.Completed, d.state)
        assertEquals(8L * 1024 * 1024, File(d.path).length())
    }

    @Test
    fun aRunningDownloadIsPausedAndResumedFromTheList() {
        share("http://$origin:47407/file")
        find(tag("add-size"))
        find(tag("add-start")).click()
        // Held back, or it is whole before a slow device has found the button.
        val id = runBlocking {
            Engine.downloads.first { it.size == 1 }.keys.single().also { Engine.call("set_limit", "id" to it, "bps" to 150_000) }
        }
        // The list's toolbar works on the selected download.
        find(tag("download-$id")).click()
        find(By.desc(context.getString(R.string.pause))).click()
        find(By.desc(context.getString(R.string.resume))).click()
        find(By.desc(context.getString(R.string.pause)))
        assertTrue(Engine.downloads.value.values.single().state.active)
    }

    @Test
    fun whatIsNotALinkCannotBeDownloaded() {
        share("no link here")
        assertEquals(context.getString(R.string.add_not_link), find(tag("add-problem")).text)
        assertTrue(!find(tag("add-start")).isEnabled)
    }

    @Test
    fun aDownloadInTheBrowserTakesThePagesSignIn() {
        browse("http://$origin:47406/")
        find(By.textContains("report.zip")).click()
        find(tag("add-size"))
        find(tag("add-start")).click()
        find(tag("nav-Downloads")).click()
        find(text(R.string.state_completed))
        assertEquals(1024L * 1024, File(Engine.downloads.value.values.single().path).length())
    }

    @Test
    fun aStreamThePagePlaysIsSaved() {
        browse("http://$origin:47406/")
        find(tag("media")).click()
        find(tag("media-choice-0")).click()
        find(tag("media-download")).click()
        find(tag("nav-Downloads")).click()
        find(text(R.string.state_completed))
        assertEquals(3L * 4000 * 188, File(Engine.downloads.value.values.single().path).length())
    }

    @Test
    fun aPageCannotChangeTheSheetOrOpenItAgain() {
        browse("http://$origin:47406/")
        find(By.textContains("report.zip")).click()
        find(tag("add-size"))
        page { loadUrl("http://$origin:47401/file") }
        SystemClock.sleep(3_000)
        assertEquals("http://$origin:47406/report.zip", find(tag("add-link")).text)
        device.pressBack()
        gone(tag("add-link"))
        page { loadUrl("http://$origin:47401/file") }
        SystemClock.sleep(3_000)
        assertTrue("the page opened the sheet by itself", device.findObject(tag("add-link")) == null)
    }

    @Test
    fun aPageThatCrashesDoesNotTakeTheAppWithIt() {
        // Before Android 8 the page runs in the app's own process, and there is nothing to survive.
        assumeTrue(Build.VERSION.SDK_INT >= Build.VERSION_CODES.O)
        browse("http://$origin:47406/")
        find(By.textContains("report.zip"))
        page { loadUrl("chrome://crash") }
        // Not the passing message: on a slow device it is gone before it can be read.
        gone(tag("page"))
        find(tag("nav-Downloads")).click()
        find(tag("paste"))
    }

    @Test
    fun theSettingsAndTheBrowserOpen() {
        open(Intent(Intent.ACTION_MAIN))
        place("Settings")
        find(tag("set-folder"))
        find(tag("nav-Browser")).click()
        find(tag("address"))
        find(tag("nav-Downloads")).click()
        find(tag("paste"))
    }
}

// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.content.Intent
import android.graphics.Bitmap
import android.os.SystemClock
import androidx.core.content.FileProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import androidx.test.uiautomator.By
import androidx.test.uiautomator.Until
import com.voltget.android.core.Engine
import com.voltget.android.core.MAIN_QUEUE
import com.voltget.android.core.Page
import com.voltget.android.core.Prefs
import com.voltget.android.core.State
import com.voltget.android.core.WebData
import java.io.File
import kotlinx.coroutines.runBlocking
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assume.assumeTrue
import org.junit.Test
import org.junit.runner.RunWith

/**
 * Goes through the screens and takes a picture of each: `-e tour <name>`, then
 * `adb pull /sdcard/Android/data/<package>/files/tour/<name>`. Language, size, theme and letter size are the device's,
 * set from outside. Not run without the argument.
 */
@RunWith(AndroidJUnit4::class)
class TourTest : OnScreen() {
    private val name = InstrumentationRegistry.getArguments().getString("tour")
    private val only = InstrumentationRegistry.getArguments().getString("only")?.split('+')
    private val folder by lazy { File(context.getExternalFilesDir("tour"), name!!).apply { mkdirs() } }

    private fun shot(what: String) {
        // Until two pictures in a row are the same; a screen with a running download never is.
        var b: Bitmap? = null
        for (n in 0..7) {
            SystemClock.sleep(1500)
            val next = instrumentation.uiAutomation.takeScreenshot() ?: continue
            val still = b?.sameAs(next) == true
            b = next
            if (still) break
        }
        checkNotNull(b) { "no picture of $what" }
        File(folder, "$what.png").outputStream().use { b.compress(Bitmap.CompressFormat.PNG, 100, it) }
        val found = runCatching { Audit.of(instrumentation) }.getOrElse { listOf("AUDIT FAILED $it") }
        File(folder, "audit.txt").appendText(found.joinToString("") { "$what\t$it\n" })
    }

    /** One part of the tour does not take the others with it. */
    private fun part(what: String, steps: () -> Unit) {
        if (only != null && what !in only) return
        try {
            steps()
        } catch (e: Throwable) {
            missed += "$what: ${e.message?.take(300)}"
            runCatching { shot("missed-$what") }
        }
        runCatching { home() }
        open(Intent(Intent.ACTION_MAIN))
    }

    private val missed = ArrayList<String>()

    @Test
    fun tour() {
        assumeTrue(name != null)
        folder.listFiles()?.forEach { if (only == null) it.delete() }
        WebData.of(context).apply {
            for (p in bookmarks.value) mark(p)
            clear()
            mark(Page("https://archive.org/details/movies", "Internet Archive: Moving Image Archive"))
            mark(Page("https://freemusicarchive.org/", "Free Music Archive"))
            visited("https://www.gutenberg.org/ebooks/search/?sort_order=downloads", "Most downloaded books – Project Gutenberg")
            visited("https://commons.wikimedia.org/wiki/Category:Videos", "Videos – Wikimedia Commons")
        }
        open(Intent(Intent.ACTION_MAIN))
        find(tag("paste")); shot("00-empty")
        val done = create(47401, "file_name" to "Field recording, morning.flac")
        until(done) { it.state == State.Completed }
        create(47403, "file_name" to "Lecture notes.pdf").let { id -> until(id) { it.state == State.Completed } }
        val failed = create(47405, "file_name" to "Old archive.zip")
        until(failed) { it.state == State.Failed && it.error != null }
        val paused = create(47402, "file_name" to "Photos 2026.zip")
        until(paused) { it.done > 2_000_000 }
        runBlocking { Engine.call("pause", "id" to paused) }
        // Slow enough to be under way until the end of the tour.
        val running = create(47404, "file_name" to "Nature documentary.mp4", limit = 120_000)
        until(running) { it.bps > 0 && it.done > 1_500_000 }
        val days = JSONArray(listOf(true, true, true, true, true, false, false))
        runBlocking {
            val night = Engine.call("create_queue", "name" to "Night", "maxActive" to 2)
            val queue = (night as? Number)?.toLong() ?: Engine.queues.value.last { it.id != MAIN_QUEUE }.id
            for ((action, minute) in listOf("start_queue" to 60, "stop_queue" to 6 * 60 + 30)) {
                Engine.call("add_schedule_rule", "rule" to JSONObject().put("queue", queue).put("action", action).put("days", days).put("minute", minute).put("enabled", true).put("date", JSONObject.NULL))
            }
        }
        open(Intent(Intent.ACTION_MAIN))

        part("list") {
            find(tag("list")); shot("01-list")
            device.findObject(tag("list-size"))?.let { it.click(); shot("01-list-compact"); find(tag("list-size")).click() }
            find(tag("list-more")).click(); find(text(R.string.queues)); shot("02-menu")
        }
        part("arrange") { find(tag("arrange")).click(); find(tag("filters")); shot("03-arrange") }
        part("choose") {
            choose(scrollTo(tag("download-$done")))
            find(tag("chosen-remove")); device.swipe(device.displayWidth / 2, device.displayHeight / 3, device.displayWidth / 2, device.displayHeight * 2 / 3, 40); find(tag("download-$paused")).click(); shot("04-chosen")
            find(tag("chosen-more")).click(); find(text(R.string.delete_files)); shot("04-chosen-menu"); device.pressBack(); SystemClock.sleep(500)
            find(tag("chosen-remove")).click(); shot("05-remove")
        }
        part("details") {
            find(tag("download-$running")).click(); find(tag("inspector")); shot("06-inspector")
            device.findObject(tag("inspector-handle"))?.let { it.click(); find(tag("inspector-speed")); SystemClock.sleep(3_000); shot("06-inspector-open") }
            find(tag("inspector-properties")).click(); find(tag("detail-state")); shot("06-details")
            find(tag("details-more")).click(); find(text(R.string.copy_link)); shot("07-details-menu")
            device.pressBack(); SystemClock.sleep(500)
            device.swipe(device.displayWidth / 2, device.displayHeight * 3 / 4, device.displayWidth / 2, device.displayHeight / 4, 40); shot("07-details-2")
        }
        part("failed") {
            place("Failed"); find(tag("download-$failed")).click(); find(tag("repair")); shot("08-failed-inspector")
            find(tag("inspector-properties")).click(); find(tag("detail-state")); shot("08-failed")
        }
        part("notifications") { device.executeShellCommand("cmd statusbar expand-notifications"); SystemClock.sleep(2_000); shot("34-notifications"); device.executeShellCommand("cmd statusbar collapse") }
        part("refresh") {
            properties(failed)
            find(tag("details-more")).click()
            find(text(R.string.refresh_title)).click(); find(tag("refresh-link")); shot("09-refresh")
        }
        part("finished") {
            hold(scrollTo(tag("download-$done"))); find(text(R.string.properties)); shot("08-finished-menu")
            find(text(R.string.properties)).click(); find(tag("detail-state")); shot("08-finished")
        }
        part("search") { find(tag("search")).click(); find(tag("search-field")).text = "o"; SystemClock.sleep(1_000); shot("09-search") }
        part("insights") {
            find(tag("overview")).click(); find(tag("network")); SystemClock.sleep(5_000); shot("09-network")
            find(tag("network-more")).click(); find(tag("network-stats")).click(); find(tag("stats")); SystemClock.sleep(1_000); shot("09-stats")
        }
        part("library") { find(tag("nav-Library")).click(); find(tag("library")); SystemClock.sleep(1_000); shot("09-library") }
        part("add") { share("http://$origin:47404/file"); find(tag("add-start")); scrollTo(tag("add-start-now")); shot("10-add") }
        part("series") { share("http://$origin:47401/page-[01-24].jpg"); find(tag("add-many")); shot("11-series") }
        part("share") {
            val prefs = Prefs.of(context)
            val page = "http://$origin:47406/"
            try {
                prefs.shareMode = "ask"
                share(page); find(tag("add-open-page")); shot("22-share-add-page")
                device.pressBack()
                share("http://$origin:47401/file http://$origin:47402/file http://$origin:47403/file"); find(tag("add-start")); SystemClock.sleep(2_000); shot("23-share-several")
                device.pressBack()
                // As another app sends it: share() opens VoltGet's own window, which always asks with the add screen.
                fun send(text: String) = context.startActivity(Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, text).setPackage(context.packageName).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                send("http://$origin:47401/report.zip"); find(tag("add-size")); shot("26-ask-one"); device.pressBack(); gone(tag("add-start"))
                send("Here: http://$origin:47401/lecture-01.mp4 http://$origin:47402/lecture-02.mp4 http://$origin:47403/file"); find(tag("add-start")); SystemClock.sleep(5_000); shot("27-ask-several"); device.pressBack(); gone(tag("add-start"))
                send("magnet:?xt=urn:btih:dd8255ecdc7ca55fb0bbf81323d87062db1f6d1c&dn=Blender+open+movies"); find(tag("add-start")); shot("28-ask-magnet"); device.pressBack(); gone(tag("add-start"))
                val file = File(context.filesDir, "downloads").apply { mkdirs() }.resolve("Blender open movies.torrent").apply { writeBytes(torrentBytes("Blender open movies.mkv")) }
                val uri = FileProvider.getUriForFile(context, context.packageName + ".files", file)
                context.startActivity(Intent(Intent.ACTION_SEND).setType("application/x-bittorrent").putExtra(Intent.EXTRA_STREAM, uri).setPackage(context.packageName).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_GRANT_READ_URI_PERMISSION))
                find(tag("add-start")); SystemClock.sleep(2_000); shot("28-ask-torrent"); device.pressBack(); gone(tag("add-start"))
                send(page); find(tag("add-open-page")); shot("29-ask-page"); device.pressBack(); gone(tag("add-open-page"))
                prefs.shareMode = "queue"
                send(page)
                find(tag("web-page")); shot("24-share-page")
                device.pressBack(); gone(tag("web-page"))
            } finally {
                prefs.shareMode = "ask"
            }
            open(Intent(Intent.ACTION_MAIN))
            place("Settings"); scrollTo(tag("set-sharing")).click(); find(tag("sharing")); shot("25-share-settings")
        }
        part("queues") {
            runBlocking { Engine.call("pause", "id" to running) }
            for (id in listOf(paused, running)) runBlocking { Engine.call("set_download_queue", "id" to id, "queue" to Engine.queues.value.last { it.id != MAIN_QUEUE }.id) }
            find(tag("list-more")).click(); find(text(R.string.queues)).click(); find(tag("queues"))
            find(tag("queue-pick")).click(); find(By.text("Night")).click(); SystemClock.sleep(1_000); shot("12-queues")
            scrollTo(tag("rule-add")).click(); find(tag("rule-save")); shot("13-rule")
        }
        part("settings") {
            place("Settings"); find(tag("set-folder")); shot("14-settings")
            for (i in 1..4) {
                device.swipe(device.displayWidth / 2, device.displayHeight * 3 / 4, device.displayWidth / 2, device.displayHeight / 4, 40)
                shot("15-settings-$i")
            }
        }
        part("allowance") { place("When"); find(tag("settings")); shot("16-when"); find(text(R.string.allowance)).click(); shot("16-when-allowance"); find(text(R.string.schedule)).click(); shot("16-when-schedule"); find(text(R.string.set_network)).click(); scrollTo(tag("set-allowance")).click(); find(tag("allowance")); shot("16-allowance") }
        part("browser") {
            find(tag("nav-Browser")).click(); find(tag("address")); shot("17-browser-start")
            go("http://$origin:47406/more"); find(tag("media")); shot("18-browser-page")
            find(tag("browser-more")).click(); find(text(R.string.browser_history)); shot("19-browser-menu")
            device.pressBack()
            find(tag("tabs")).click(); find(tag("tab-new")); shot("20-tabs")
            device.pressBack()
            find(tag("media")).click(); find(tag("media-choice-0")); shot("21-media")
            find(tag("media")).click()
        }
        // A page with a film in several qualities and its sound alone, from film.py beside the test server.
        part("film") {
            find(tag("nav-Browser")).click(); go("http://$origin:47409/films/river"); find(tag("media")); SystemClock.sleep(2_000); shot("30-film-page")
            find(tag("media")).click(); find(tag("media-choice-0")); shot("31-film-choices")
            (device.findObject(tag("media-choice-2")) ?: scrollTo(tag("media-choice-2"))).click(); shot("32-film-other")
            find(tag("media-download")).click(); SystemClock.sleep(2_000); shot("33-film-started")
        }
        File(folder, "missed.txt").writeText(missed.joinToString("\n"))
        check(missed.isEmpty()) { missed.joinToString("\n") }
    }
}

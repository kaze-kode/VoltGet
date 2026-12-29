// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.app.Notification
import android.app.NotificationManager
import android.content.Intent
import android.net.Uri
import android.os.SystemClock
import androidx.core.content.FileProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.uiautomator.By
import androidx.test.uiautomator.Until
import com.voltget.android.core.Checksum
import com.voltget.android.core.Details
import com.voltget.android.core.Engine
import com.voltget.android.core.EngineException
import com.voltget.android.core.MAIN_QUEUE
import com.voltget.android.core.Prefs
import com.voltget.android.core.Read
import com.voltget.android.core.Settings
import com.voltget.android.core.State
import com.voltget.android.core.Storage
import com.voltget.android.core.WebData
import com.voltget.android.ui.Format
import java.io.ByteArrayOutputStream
import java.io.File
import java.security.MessageDigest
import kotlinx.coroutines.runBlocking
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.junit.runner.RunWith

/**
 * Every function the app had before round 2.1, used through the new screens; what it did is read from the engine, not
 * from the screen. The browser, media, schedules and renewed links are in [WindowTest] and [FeatureTest].
 */
@RunWith(AndroidJUnit4::class)
class ParityTest : OnScreen() {
    private fun word(id: Int, vararg args: Any) = context.getString(id, *args)
    private fun press(id: Int, vararg args: Any) = find(By.text(word(id, *args))).click()
    private fun start() = open(Intent(Intent.ACTION_MAIN))

    private fun settled(what: String, want: () -> Boolean) {
        val end = SystemClock.uptimeMillis() + 60_000
        while (SystemClock.uptimeMillis() < end) {
            if (want()) return
            SystemClock.sleep(200)
        }
        throw AssertionError("$what: ${Engine.settings.value} ${Engine.queues.value} ${Engine.downloads.value.values}")
    }

    private fun now(): Settings = Engine.settings.value
    private fun details(id: Long): Details = runBlocking { Read.details(Engine.call("get", "id" to id) as JSONObject, null) }

    /** Turned over by its row, seen at its source, and turned back. */
    private fun turns(tag: String, value: () -> Any?) {
        val was = value()
        scrollTo(tag(tag)).click()
        settled("$tag turned") { value() != was }
        scrollTo(tag(tag)).click()
        settled("$tag turned back") { value() == was }
    }

    @Test
    fun everySettingReachesItsSource() {
        val prefs = Prefs.of(context)
        start()
        place("Settings")
        for ((row, on, value) in listOf<Triple<String, Int, () -> Boolean>>(Triple("set-category", R.string.by_type) { now().categoryFolders }, Triple("set-retry", R.string.on) { now().retry })) {
            val was = value()
            for (want in listOf(!was, was)) {
                scrollTo(tag(row)).click()
                // The row says what it is set to as well: the choice is the last of the two.
                find(By.text(word(R.string.cancel)))
                device.findObjects(By.text(word(if (want) on else R.string.off))).last().click()
                settled("$row $want") { value() == want }
            }
        }
        scrollTo(tag("set-at-once")).click()
        find(By.text("5")).click()
        settled("at once") { now().maxActive == 5 }
        scrollTo(tag("set-at-once")).click()
        find(By.text("3")).click()
        settled("at once") { now().maxActive == 3 }
        scrollTo(tag("set-sharing")).click()
        for (mode in listOf("queue", "now", "ask")) {
            scrollTo(tag("set-share-$mode")).click()
            settled("sharing $mode") { prefs.shareMode == mode }
        }
        turns("set-review-torrents") { prefs.reviewTorrents }
        find(tag("page-back")).click()
        scrollTo(tag("set-seeding")).click()
        press(R.string.seed_ratio)
        settled("seeding") { now().seeding != "stop" }
        scrollTo(tag("set-seeding")).click()
        press(R.string.seed_stop)
        settled("seeding") { now().seeding == "stop" }
        scrollTo(tag("set-upload")).click()
        find(tag("limit")).text = "200"
        press(R.string.save)
        settled("upload limit") { now().uploadLimitBps == 200_000L }
        scrollTo(tag("set-upload")).click()
        press(R.string.limit_none)
        settled("upload limit") { now().uploadLimitBps == null }
        connections()
        place("Settings")
        scrollTo(tag("set-browser")).click()
        turns("set-block-ads") { prefs.blockAds }
        find(tag("page-back")).click()
        scrollTo(tag("set-theme")).click()
        press(R.string.theme_dark)
        settled("theme") { prefs.theme == "dark" }
        scrollTo(tag("set-theme")).click()
        find(By.text(word(R.string.cancel)))
        device.findObjects(By.text(word(R.string.theme_system))).last().click()
        settled("theme") { prefs.theme == "system" }
        scrollTo(tag("set-about")).click()
        assertEquals(Format.ltr(word(R.string.release_name, BuildConfig.VERSION_NAME)), find(tag("set-version")).text)
        // Both, whatever language the device has.
        for (words in listOf(R.string.about_memory, R.string.about_memory_en, R.string.about_memory_ar)) scrollTo(By.text(word(words)))
        scrollTo(tag("set-licences")).click()
        find(tag("licences"))
    }

    @Test
    fun everyRuleOfWhenAndHowReachesItsSource() {
        val prefs = Prefs.of(context)
        start()
        place("When")
        turns("set-wifi-only") { now().excludeMetered }
        turns("set-both") { prefs.bothNetworks }
        runBlocking { Engine.call("set_metered", "policy" to "ask") }
        scrollTo(tag("set-limit")).click()
        find(tag("limit")).text = "900"
        press(R.string.save)
        settled("limit") { now().limitBps == 900_000L }
        scrollTo(tag("set-limit")).click()
        press(R.string.limit_none)
        settled("limit") { now().limitBps == null }
        turns("set-charging") { prefs.onlyCharging }
        turns("set-not-low") { prefs.notWhenLow }
    }

    /** The network's part of Settings. */
    private fun connections() {
        place("Settings")
        scrollTo(tag("set-connections")).click()
        press(R.string.set_connections_one)
        settled("connections") { now().singleConnection }
        scrollTo(tag("set-connections")).click()
        press(R.string.set_connections_max, 8)
        settled("connections") { !now().singleConnection && now().maxConnections == 8 }
        scrollTo(tag("set-connections")).click()
        press(R.string.set_connections_auto, 64)
        settled("connections") { !now().singleConnection && now().maxConnections == null }
        turns("set-http3") { now().http3 }
        scrollTo(tag("set-proxy")).click()
        find(tag("proxy-host")).text = "proxy.example"
        find(tag("proxy-port")).text = "3128"
        press(R.string.save)
        settled("proxy") { now().proxy?.host == "proxy.example" && now().proxy?.port == 3128 }
        scrollTo(tag("set-proxy")).click()
        press(R.string.proxy_off)
        settled("proxy") { now().proxy == null }
    }

    @Test
    fun severalAreChangedTogether() {
        runBlocking { Engine.call("create_queue", "name" to "Night", "maxActive" to 2) }
        val ids = listOf(create(47404, "file_name" to "one.bin", limit = 60_000), create(47404, "file_name" to "two.bin", limit = 60_000))
        for (id in ids) until(id) { it.state == State.Downloading }
        start()
        choose(find(tag("download-${ids[0]}")))
        find(tag("download-${ids[1]}")).click()
        find(tag("chosen-pause")).click()
        for (id in ids) until(id) { it.state == State.Paused }
        find(tag("chosen-more")).click()
        press(R.string.priority)
        press(R.string.priority_high)
        for (id in ids) until(id) { it.priority == "high" }
        find(tag("chosen-more")).click()
        press(R.string.limit)
        find(tag("limit")).text = "70"
        press(R.string.save)
        for (id in ids) until(id) { it.limitBps == 70_000L }
        find(tag("chosen-resume")).click()
        for (id in ids) until(id) { it.state.active }
        find(tag("chosen-more")).click()
        press(R.string.move_to_queue)
        find(By.text("Night")).click()
        for (id in ids) until(id) { it.queue != MAIN_QUEUE }
        gone(tag("chosen"))
        find(tag("list-more")).click()
        press(R.string.pause_all)
        for (id in ids) until(id) { it.state == State.Paused }
        find(tag("list-more")).click()
        press(R.string.resume_all)
        for (id in ids) until(id) { it.underWay }
    }

    @Test
    fun oneIsPausedChangedAndRemovedFromItsProperties() {
        val id = create(47404, "file_name" to "one.bin", limit = 60_000)
        until(id) { it.state == State.Downloading && it.done > 0 }
        start()
        find(tag("download-$id")).click()
        find(tag("inspector-primary")).click()
        until(id) { it.state == State.Paused }
        find(tag("inspector-primary")).click()
        until(id) { it.state.active }
        find(tag("inspector-properties")).click()
        find(tag("details-more")).click()
        find(tag("detail-action")).click()
        until(id) { it.state == State.Paused }
        find(tag("details-more")).click()
        press(R.string.limit)
        press(R.string.limit_none)
        until(id) { it.limitBps == null }
        find(tag("details-more")).click()
        press(R.string.priority)
        press(R.string.priority_low)
        until(id) { it.priority == "low" }
        find(tag("details-more")).click()
        press(R.string.remove_from_list)
        // The question has the same words: its button is the last of them.
        find(By.text(word(R.string.cancel)))
        device.findObjects(text(R.string.remove_from_list)).last().click()
        settled("removed") { id !in Engine.downloads.value }
    }

    @Test
    fun aFinishedFileIsFoundInTheLibraryAndDeletedThere() {
        val id = create(47403, "file_name" to "lecture.mp4")
        val path = until(id) { it.state == State.Completed }.path
        start()
        place("Library")
        find(tag("library-Video")).click()
        find(tag("library-more-$id")).click()
        press(R.string.properties)
        find(tag("detail-state"))
        find(By.text(word(R.string.section_checks)))
        find(tag("page-back")).click()
        place("Library")
        find(tag("library-Video")).click()
        find(tag("library-more-$id")).click()
        press(R.string.delete_file)
        find(By.text(word(R.string.cancel)))
        device.findObjects(text(R.string.delete_file)).last().click()
        settled("deleted") { id !in Engine.downloads.value && !File(path).exists() }
    }

    /** A tap on a finished file opens it: its Properties are in the menu of its row, which a long press opens. */
    private fun finishedProperties(id: Long) {
        hold(find(tag("download-$id")))
        press(R.string.properties)
        find(tag("detail-state"))
    }

    /** Another file under the name of a finished download is not the download's: it stays, and the person is told so. */
    @Test
    fun aFileReplacedSinceItsDownloadIsNotDeleted() {
        val id = create(47403, "file_name" to "replaced.bin")
        val file = File(until(id) { it.state == State.Completed }.path)
        assertTrue(file.delete())
        file.writeText("the person's own")
        start()
        finishedProperties(id)
        find(tag("details-more")).click()
        press(R.string.delete_file)
        find(By.text(word(R.string.cancel)))
        device.findObjects(text(R.string.delete_file)).last().click()
        find(By.textContains(word(R.string.kept_changed)))
        settled("off the list") { id !in Engine.downloads.value }
        assertEquals("the person's own", file.readText())
        assertTrue(file.delete())
    }

    @Test
    fun aRemovedFileComesBackAndFinishedOnesAreCleared() {
        val id = create(47403, "file_name" to "lecture.mp4")
        val path = until(id) { it.state == State.Completed }.path
        start()
        // A long press opens the menu by itself.
        hold(find(tag("download-$id")))
        press(R.string.remove_from_list)
        press(R.string.undo)
        settled("back in the list") { id in Engine.downloads.value }
        find(tag("list-more")).click()
        press(R.string.clear_finished)
        settled("cleared") { Engine.downloads.value.isEmpty() }
        assertTrue("clearing the list keeps the file", File(path).delete())
    }

    @Test
    fun aQueueIsMadeNamedLimitedTimedAndDeleted() {
        start()
        find(tag("list-more")).click()
        press(R.string.queues)
        find(tag("queue-add")).click()
        find(tag("name")).text = "Night"
        find(tag("name-save")).click()
        settled("made") { Engine.queues.value.any { it.name == "Night" } }
        val q = { Engine.queues.value.first { it.id != MAIN_QUEUE } }
        val menu = { find(tag("queue-more-${q().id}")).click() }
        menu()
        press(R.string.set_at_once)
        find(By.text("5")).click()
        settled("at once") { q().maxActive == 5 }
        menu()
        press(R.string.limit)
        find(tag("limit")).text = "300"
        press(R.string.save)
        settled("limit") { q().limitBps == 300_000L }
        menu()
        press(R.string.rename)
        find(tag("name")).text = "Evening"
        find(tag("name-save")).click()
        settled("renamed") { q().name == "Evening" }
        val ran = q().running
        find(tag("queue-run-${q().id}")).click()
        settled("stopped or started") { q().running != ran }
        scrollTo(tag("rule-add")).click()
        find(tag("rule-save")).click()
        settled("a time") { Engine.schedule.value.size == 1 }
        scrollTo(tag("rule-${Engine.schedule.value.single().id}")).click()
        press(R.string.delete)
        settled("no time") { Engine.schedule.value.isEmpty() }
        menu()
        press(R.string.delete)
        find(By.text(word(R.string.cancel)))
        device.findObjects(text(R.string.delete)).last().click()
        settled("deleted") { Engine.queues.value.size == 1 }
    }

    /** A file with two files in it, from another app: one is left out, and later taken and put first. */
    @Test
    fun aTorrentFileIsReviewedAndItsFilesAreChosen() {
        val file = File(Storage.defaultFolder(context).path).apply { mkdirs() }.resolve("pair.torrent").apply { writeBytes(torrent()) }
        val uri = FileProvider.getUriForFile(context, context.packageName + ".files", file)
        open(Intent(Intent.ACTION_VIEW).setDataAndType(uri, "application/x-bittorrent").addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
        find(By.textContains("second.bin")).click()
        scrollTo(tag("add-start-now")).click()
        find(tag("add-start")).click()
        settled("added") { Engine.downloads.value.size == 1 }
        val id = Engine.downloads.value.keys.single()
        until(id) { it.torrent != null }
        assertEquals(listOf(true, false), details(id).files.sortedBy { it.path }.map { it.selected })
        find(tag("nav-Downloads")).click()
        properties(id)
        scrollTo(By.textContains("second.bin")).click()
        settled("both taken") { details(id).files.all { it.selected } }
        val level = word(R.string.priority) + ": " + word(R.string.priority_normal)
        scrollTo(By.desc(level)).click()
        settled("one first") { details(id).files.count { it.priority == "high" } == 1 }
        file.delete()
    }

    @Test
    fun aMagnetIsAddedPaused() {
        open(Intent(Intent.ACTION_VIEW, Uri.parse("magnet:?xt=urn:btih:" + "0123456789abcdef0123456789abcdef01234567" + "&dn=Open+film")))
        scrollTo(tag("add-start-now")).click()
        find(tag("add-start")).click()
        settled("added") { Engine.downloads.value.size == 1 }
        val d = Engine.downloads.value.values.single()
        assertFalse("$d", d.state.active)
        assertTrue(d.url.startsWith("magnet:"))
    }

    @Test
    fun aSignInIsKeptAndForgotten() {
        start()
        place("Settings")
        scrollTo(tag("set-browser")).click()
        find(tag("set-logins")).click()
        find(tag("login-add")).click()
        find(tag("login-site")).text = "login.example"
        find(tag("login-user")).text = "someone"
        find(tag("login-password")).text = "secret"
        find(tag("login-save")).click()
        find(By.textContains("login.example"))
        assertEquals(1, runBlocking { Engine.call("site_logins") as JSONArray }.length())
        find(By.desc(word(R.string.delete))).click()
        settled("forgotten") { (runBlocking { Engine.call("site_logins") } as JSONArray).length() == 0 }
    }

    @Test
    fun theBrowsersMenuWorks() {
        val data = WebData.of(context).apply { for (p in bookmarks.value) mark(p); clear() }
        browse("http://$origin:47406/")
        find(By.textContains("report.zip"))
        find(tag("browser-more")).click()
        press(R.string.browser_bookmark_add)
        settled("kept") { data.bookmarks.value.size == 1 }
        find(tag("browser-more")).click()
        press(R.string.browser_bookmark_remove)
        settled("not kept") { data.bookmarks.value.isEmpty() }
        assertEquals(1, data.history.value.size)
        find(tag("browser-more")).click()
        press(R.string.browser_desktop)
        find(By.textContains("report.zip"))
        page { assertFalse("the phone's name is still said: ${settings.userAgentString}", "Mobile" in settings.userAgentString) }
        find(tag("browser-more")).click()
        press(R.string.browser_history)
        find(By.textContains(origin))
        find(tag("page-back")).click()
        find(tag("browser-more")).click()
        press(R.string.browser_clear)
        settled("history cleared") { data.history.value.isEmpty() }
    }

    @Test
    fun aNameASumAndASignInAreGivenWhenAdding() {
        share("http://$origin:47403/file")
        find(tag("add-size"))
        find(tag("add-name")).text = "mine.bin"
        fun sum(text: String, good: Boolean) {
            scrollTo(tag("add-checksum")).text = text
            // The screen is drawn anew after the typing; a button that stays as it was fails here.
            settled("the sum '$text' taken as ${if (good) "bad" else "good"}") { find(tag("add-start")).isEnabled == good }
        }
        sum("xyz", false)
        // The keyboard's own key must not send it either.
        scrollTo(tag("add-checksum")).click()
        find(tag("add-checksum").focused(true))
        repeat(2) { device.pressEnter() }
        SystemClock.sleep(3000)
        assertEquals("added by the keyboard with a bad sum", 0, Engine.downloads.value.size)
        assertFalse("the bad sum is taken after Enter", find(tag("add-start")).isEnabled)
        sum("a".repeat(64), true)
        // A good one made bad: one digit short, and one letter that is no digit.
        sum("a".repeat(63), false)
        sum("a".repeat(63) + "g", false)
        sum("a".repeat(64), true)
        // And the engine takes none from anyone else either.
        val refused = runCatching { create(47403, "expected_sha256" to "xyz") }.exceptionOrNull()
        assertTrue("the engine took a bad sum: $refused", refused is EngineException)
        assertEquals(0, Engine.downloads.value.size)
        scrollTo(tag("add-start-now")).click()
        // The second Enter above went on to this row and may have opened it; pressed again, it would close.
        if (!device.hasObject(tag("add-user"))) scrollTo(tag("add-more")).click()
        scrollTo(tag("add-user")).text = "ann"
        scrollTo(tag("add-password")).text = "secret"
        find(tag("add-start")).click()
        settled("added") { Engine.downloads.value.size == 1 }
        val d = Engine.downloads.value.values.single()
        assertEquals("mine.bin", d.name)
        assertFalse(d.state.active)
        assertEquals(Checksum("sha256", "a".repeat(64), "user", null), details(d.id).checksum)
        find(tag("nav-Downloads")).click()
        properties(d.id)
        scrollTo(By.text(word(R.string.check_yours)))
        assertNull(device.findObject(By.text(word(R.string.check_yours_same))))
    }

    /** The engine takes no address with a backtick in it. The links around it are added all the same, and only it is left. */
    @Test
    fun aRefusedLinkDoesNotHoldUpTheOthers() {
        val bad = "http://$origin:47403/no`t.bin"
        share("http://$origin:47403/one.bin\n$bad\nhttp://$origin:47403/two.bin")
        find(tag("add-start")).click()
        settled("the two good ones") { Engine.downloads.value.size == 2 }
        find(tag("add-problem"))
        settled("only the refused one is left") { find(tag("add-link")).text == bad }
        // Pressed again it is refused again, and the others are not added twice.
        find(tag("add-start")).click()
        SystemClock.sleep(3000)
        assertEquals("${Engine.downloads.value.values}", 2, Engine.downloads.value.size)
        assertTrue("the sheet closed over a refused link", device.hasObject(tag("add-problem")))
    }

    /** A checksum is called the person's only where they gave one, and matched only where the finished file has it. */
    @Test
    fun aMatchingSumIsSaidToBeThePersons() {
        val plain = create(47403, "file_name" to "plain.bin")
        val bytes = File(until(plain) { it.state == State.Completed }.path).readBytes()
        val sum = MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it) }
        val held = create(47403, "file_name" to "held.bin", "expected_sha256" to sum)
        until(held) { it.state == State.Completed }
        assertNull(details(plain).checksum)
        assertEquals(Checksum("sha256", sum, "user", true), details(held).checksum)
        start()
        finishedProperties(held)
        scrollTo(By.text(word(R.string.check_yours)))
        find(By.text(word(R.string.check_yours_same)))
    }

    /** The other field that says what is wrong with it: the day the allowance starts anew. */
    @Test
    fun aWrongResetDayIsSaidAndNotSaved() {
        start()
        place("When")
        scrollTo(tag("set-allowance")).click()
        find(tag("allowance")).text = "3"
        for ((day, good) in listOf("0" to false, "29" to false, "28" to true)) {
            find(tag("allowance-day")).text = day
            settled("day $day taken as ${if (good) "bad" else "good"}") { find(tag("allowance-save")).isEnabled == good }
        }
        find(By.text(word(R.string.cancel))).click()
    }

    /** What Android is given to show (v17, r21-share-09): the words, the kind above them, and what can be pressed. */
    @Test
    fun theNotificationsSayWhatIsDrawn() {
        val shade = context.getSystemService(NotificationManager::class.java)
        // By its kind too: while it runs, a download has a notification of the same name.
        fun of(title: String, kind: String): Notification {
            val end = SystemClock.uptimeMillis() + 60_000
            while (SystemClock.uptimeMillis() < end) {
                shade.activeNotifications.firstOrNull { it.notification.channelId == kind && it.notification.extras.getCharSequence(Notification.EXTRA_TITLE)?.toString() == title }?.let { return it.notification }
                SystemClock.sleep(300)
            }
            throw AssertionError("no notification $title: ${shade.activeNotifications.map { it.notification.extras }}")
        }
        fun Notification.says(key: String) = extras.getCharSequence(key)?.toString().orEmpty()
        start()
        val done = create(47401, "file_name" to "Field recording.flac")
        val gone = create(47405, "file_name" to "Old archive.zip")
        until(done) { it.state == State.Completed }
        until(gone) { it.state == State.Failed }
        of("Field recording.flac", "finished").let { n ->
            assertEquals("8.39 MB · " + word(R.string.tap_to_open), n.says(Notification.EXTRA_TEXT))
            assertEquals(word(R.string.channel_finished), n.says(Notification.EXTRA_SUB_TEXT))
            assertEquals(listOf(word(R.string.open), word(R.string.share)), n.actions.map { it.title.toString() })
        }
        of("Old archive.zip", "failed").let { n ->
            assertEquals(word(R.string.link_dead) + " · " + word(R.string.row_new_address), n.says(Notification.EXTRA_TEXT))
            assertEquals(word(R.string.channel_failed), n.says(Notification.EXTRA_SUB_TEXT))
        }
        // Nothing runs any more, so the one that says so goes: a "0 B/s" that stayed would be a fault of the app.
        settled("the running notification stayed") { shade.activeNotifications.none { it.notification.channelId == "running" } }
        val runs = create(47404, "file_name" to "Nature documentary.mp4", limit = 120_000)
        until(runs) { d -> d.state == State.Downloading && d.links.any { it.bps > 0 } && d.etaSecs != null }
        val end = SystemClock.uptimeMillis() + 60_000
        var text = ""
        while (SystemClock.uptimeMillis() < end && word(R.string.net_wifi) !in text && word(R.string.net_mobile) !in text && word(R.string.net_ethernet) !in text) {
            text = of("Nature documentary.mp4", "running").says(Notification.EXTRA_TEXT); SystemClock.sleep(500)
        }
        assertTrue("speed, time and network: $text", text.split(" · ").size == 3)
        assertEquals(listOf(word(R.string.pause)), of("Nature documentary.mp4", "running").actions.map { it.title.toString() })
    }

    private fun torrent(): ByteArray = ByteArrayOutputStream().apply {
        fun s(v: String) = write("${v.length}:$v".toByteArray())
        fun file(name: String, size: Int) { write("d".toByteArray()); s("length"); write("i${size}e".toByteArray()); s("path"); write("l".toByteArray()); s(name); write("ee".toByteArray()) }
        write("d".toByteArray())
        s("announce"); s("http://127.0.0.1:9/announce")
        s("info"); write("d".toByteArray())
        s("files"); write("l".toByteArray()); file("first.bin", 16384); file("second.bin", 16384); write("e".toByteArray())
        s("name"); s("pair")
        s("piece length"); write("i16384e".toByteArray())
        s("pieces"); write("40:".toByteArray()); write(ByteArray(40) { 7 })
        write("ee".toByteArray())
    }.toByteArray()
}

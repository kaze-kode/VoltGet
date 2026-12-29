// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.app.Activity
import android.app.Notification
import android.app.NotificationManager
import android.content.ClipData
import android.content.Intent
import android.net.Uri
import android.os.SystemClock
import androidx.core.content.FileProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.runner.lifecycle.ActivityLifecycleCallback
import androidx.test.runner.lifecycle.ActivityLifecycleMonitorRegistry
import androidx.test.runner.lifecycle.Stage
import androidx.test.uiautomator.By
import com.voltget.android.core.Download
import com.voltget.android.core.Engine
import com.voltget.android.core.MAIN_QUEUE
import com.voltget.android.core.Prefs
import com.voltget.android.core.State
import com.voltget.android.share.Inbox
import com.voltget.android.share.ShareWork
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import org.json.JSONObject

/**
 * "Share to VoltGet" with the three behaviours, as other apps send shares: the intents go through Android to whichever
 * activity answers them, never to a class named by the test. Real downloads from the same origin as [EngineTest].
 */
@RunWith(AndroidJUnit4::class)
class ShareTest : OnScreen() {
    private val file get() = "http://$origin:47401/file"
    private val other get() = "http://$origin:47403/file"
    private val page get() = "http://$origin:47406/"
    private val prefs get() = Prefs.of(context)

    /** The main window must not open for "Add to queue" and "Download now". */
    private val opened = ArrayList<String>()
    private val watch = ActivityLifecycleCallback { a: Activity, stage: Stage -> if (stage == Stage.RESUMED) synchronized(opened) { opened += a.javaClass.simpleName } }

    @Before
    fun shares() {
        Inbox.all(context).forEach { Inbox.remove(context, it) }
        prefs.reviewTorrents = false
        prefs.shareMode = "ask"
        ActivityLifecycleMonitorRegistry.getInstance().addLifecycleCallback(watch)
    }

    @After
    fun back() {
        ActivityLifecycleMonitorRegistry.getInstance().removeLifecycleCallback(watch)
        prefs.shareMode = "ask"
        prefs.reviewTorrents = false
    }

    private fun send(intent: Intent) {
        // As another app sends it: by action and type, to whatever answers in this package.
        context.startActivity(intent.setPackage(context.packageName).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
    }

    private fun shareText(text: String) = send(Intent(Intent.ACTION_SEND).setType("text/plain").putExtra(Intent.EXTRA_TEXT, text))

    private fun one(url: String, seconds: Long = 120): Download = runBlocking {
        withTimeout(seconds * 1000) { Engine.downloads.first { all -> all.values.any { it.url == url } } }.values.first { it.url == url }
    }

    private fun count() = Engine.downloads.value.size

    private fun mainOpened() = synchronized(opened) { "MainActivity" in opened }

    private fun noShareLeft() {
        val end = SystemClock.uptimeMillis() + patience
        while (SystemClock.uptimeMillis() < end && Inbox.all(context).isNotEmpty()) SystemClock.sleep(300)
        assertEquals("kept shares", emptyList<Inbox.Item>(), Inbox.all(context))
    }

    // ── the three behaviours ───────────────────────────────────────────────────────────────────────────────────────

    @Test
    fun askEveryTimeOpensTheAddSheet() {
        shareText("Have a look: $file")
        find(tag("add-start"))
        assertEquals(0, count())
        // The short sheet, with the whole page one press away and nothing lost on the way to it.
        find(tag("add-size"))
        find(tag("add-whole")).click()
        assertEquals(file, find(tag("add-link")).text)
    }

    @Test
    fun addToQueueAddsWithoutStartingAndWithoutTheApp() {
        prefs.shareMode = "queue"
        shareText("Have a look: $file")
        val d = one(file)
        SystemClock.sleep(3000)
        val now = Engine.downloads.value.getValue(d.id)
        assertFalse("not started: $now", now.state.active || now.state == State.Completed)
        // The origin names :47401/file "fast.bin" (Content-Disposition); the name comes from the server, not the address.
        assertEquals("the name the server gave", "fast.bin", now.name)
        noShareLeft()
        assertFalse("the app's window opened: $opened", mainOpened())
    }

    @Test
    fun downloadNowAddsAndStartsWithoutTheApp() {
        prefs.shareMode = "now"
        shareText(file)
        val d = one(file)
        until(d.id) { it.state == State.Completed }
        noShareLeft()
        assertFalse("the app's window opened: $opened", mainOpened())
    }

    @Test
    fun aWebPageIsAskedAboutAndNeverDownloadedSilently() {
        prefs.shareMode = "now"
        shareText(page)
        find(tag("web-page"))
        assertEquals("nothing added before the person answers", 0, count())
        device.pressBack()
        gone(tag("web-page"))
        assertEquals(0, count())
        assertEquals(emptyList<Inbox.Item>(), Inbox.all(context))

        shareText(page)
        find(tag("web-page-anyway")).click()
        val d = one(page)
        until(d.id) { it.state == State.Completed }
        assertFalse("the app's window opened: $opened", mainOpened())
    }

    @Test
    fun aWebPageCanBeOpenedInVoltGetsBrowser() {
        prefs.shareMode = "queue"
        shareText(page)
        find(tag("web-page-open")).click()
        find(tag("address"))
        assertEquals(0, count())
    }

    @Test
    fun aWebPageInAskModeOffersTheBrowserFirst() {
        shareText(page)
        find(tag("add-open-page"))
        find(tag("add-page-anyway")).click()
        find(tag("add-start"))
    }

    // ── several links, duplicates ──────────────────────────────────────────────────────────────────────────────────

    @Test
    fun duplicatesAreLeftOutAndCounted() {
        val had = create(47401)
        prefs.shareMode = "queue"
        shareText("first $file\nsecond $other")
        val d = one(other)
        noShareLeft()
        assertEquals("one new, the duplicate left out", setOf(had, d.id), Engine.downloads.value.keys)
    }

    @Test
    fun askModeSaysHowManyAreNew() {
        create(47401)
        shareText("$file $other")
        find(By.text(context.getString(R.string.add_new_known, 1, 1)))
    }

    @Test
    fun sendMultipleTextsAreAllTaken() {
        prefs.shareMode = "queue"
        send(Intent(Intent.ACTION_SEND_MULTIPLE).setType("text/plain").putCharSequenceArrayListExtra(Intent.EXTRA_TEXT, arrayListOf<CharSequence>(file, "and $other")))
        one(file)
        one(other)
        noShareLeft()
    }

    // ── magnets and .torrent files ─────────────────────────────────────────────────────────────────────────────────

    private val magnet = "magnet:?xt=urn:btih:${"c0ffee".padEnd(40, '1')}&dn=share-test"

    @Test
    fun aMagnetFollowsTheSetting() {
        prefs.shareMode = "queue"
        send(Intent(Intent.ACTION_VIEW, Uri.parse(magnet)).addCategory(Intent.CATEGORY_BROWSABLE))
        val d = runBlocking { withTimeout(patience) { Engine.downloads.first { it.isNotEmpty() } }.values.single() }
        assertTrue("a torrent: $d", d.url.startsWith("magnet:", true))
        assertFalse(d.state.active)
        assertFalse(mainOpened())
    }

    @Test
    fun aMagnetIsReviewedWhenThePersonWantsIt() {
        prefs.shareMode = "now"
        prefs.reviewTorrents = true
        send(Intent(Intent.ACTION_VIEW, Uri.parse(magnet)).addCategory(Intent.CATEGORY_BROWSABLE))
        find(tag("add-start"))
        assertEquals(0, count())
    }

    /** A .torrent as a chat app shares it: `application/octet-stream`, its name in the provider, readable through the grant only. */
    private fun torrent(name: String): Uri {
        val dir = File(context.filesDir, "downloads").apply { mkdirs() }
        val f = File(dir, name).apply { writeBytes(torrentBytes(name.removeSuffix(".torrent") + ".bin")) }
        return FileProvider.getUriForFile(context, context.packageName + ".files", f)
    }

    private fun sendFiles(vararg uris: Uri, type: String = "application/octet-stream") {
        val intent = if (uris.size == 1) Intent(Intent.ACTION_SEND).putExtra(Intent.EXTRA_STREAM, uris[0]) else Intent(Intent.ACTION_SEND_MULTIPLE).putParcelableArrayListExtra(Intent.EXTRA_STREAM, ArrayList(uris.toList()))
        intent.clipData = ClipData.newRawUri(null, uris[0]).apply { uris.drop(1).forEach { addItem(ClipData.Item(it)) } }
        send(intent.setType(type).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
    }

    /** A .torrent opened with VoltGet (a file manager's or browser's "Open with"): VIEW with a readable content address. */
    @Test
    fun anOpenedTorrentFileIsAddedToTheQueue() {
        prefs.shareMode = "queue"
        val uri = torrent("opened.torrent")
        send(Intent(Intent.ACTION_VIEW).setDataAndType(uri, "application/x-bittorrent").addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
        val d = runBlocking { withTimeout(patience) { Engine.downloads.first { it.isNotEmpty() } }.values.single() }
        // Read from the file: the name inside the torrent (the engine addresses a torrent by its info hash, as a magnet).
        assertEquals("from the file: $d", "opened.bin", d.name)
        assertFalse("not started: $d", d.state.active || d.state == State.Completed)
        noShareLeft()
        assertFalse(mainOpened())
    }

    @Test
    fun aSharedTorrentFileIsAddedToTheQueue() {
        prefs.shareMode = "queue"
        sendFiles(torrent("one.torrent"))
        val d = runBlocking { withTimeout(patience) { Engine.downloads.first { it.isNotEmpty() } }.values.single() }
        assertTrue("$d", d.torrent != null || d.url.startsWith("magnet:", true))
        noShareLeft()
        assertFalse(mainOpened())
    }

    @Test
    fun severalSharedTorrentFilesAreAllAdded() {
        prefs.shareMode = "queue"
        sendFiles(torrent("a.torrent"), torrent("b.torrent"), type = "*/*")
        runBlocking { withTimeout(patience) { Engine.downloads.first { it.size == 2 } } }
        noShareLeft()
    }

    @Test
    fun aSharedTorrentFileOpensItsFileListWhenReviewed() {
        prefs.shareMode = "now"
        prefs.reviewTorrents = true
        sendFiles(torrent("review.torrent"), type = "application/x-bittorrent")
        find(By.text("review.bin"))
        assertEquals(0, count())
    }

    @Test
    fun aSharedTorrentFileInAskModeOpensItsFileList() {
        sendFiles(torrent("asked.torrent"))
        find(By.text("asked.bin"))
    }

    // ── kept on disk, undone ───────────────────────────────────────────────────────────────────────────────────────

    @Test
    fun aKeptShareIsTakenUpLater() {
        // What a process that died right after the share left behind.
        Inbox.put(context, Inbox.Item(Inbox.newId(), listOf(file), emptyList(), start = false))
        runBlocking { ShareWork.takeUp(context) }
        one(file)
        noShareLeft()
    }

    /** The process ended after the engine had the downloads but before the share was crossed off: taken up again, nothing doubles. */
    @Test
    fun aShareTakenUpTwiceAddsNothingTwice() {
        val id = Inbox.newId()
        val copy = Inbox.torrentFile(context, id, 0).apply { writeBytes(torrentBytes("twice.bin")) }
        val item = Inbox.Item(id, listOf(file, other), listOf(copy.path), start = false)
        Inbox.put(context, item)
        runBlocking { ShareWork.takeUp(context) }
        runBlocking { withTimeout(patience) { Engine.downloads.first { it.size == 3 } } }
        // As if the record had never been removed: the same share, the same torrent bytes.
        copy.writeBytes(torrentBytes("twice.bin"))
        Inbox.put(context, item)
        runBlocking { ShareWork.takeUp(context) }
        SystemClock.sleep(2000)
        assertEquals("still one each: ${Engine.downloads.value.values.map { it.url }}", 3, count())
        noShareLeft()
    }

    @Test
    fun undoTakesAnAdditionBack() {
        prefs.shareMode = "queue"
        shareText(file)
        val d = one(file)
        runBlocking { ShareWork.undo(longArrayOf(d.id)) }
        runBlocking { withTimeout(patience) { Engine.downloads.first { d.id !in it } } }
    }

    /** Undo touches only what the share added, and never a finished file: not another download, not a file on disk. */
    @Test
    fun undoLeavesEverythingElseAndFinishedFiles() {
        val had = create(47403)
        prefs.shareMode = "now"
        shareText(file)
        val d = until(one(file).id) { it.state == State.Completed }
        assertTrue("the finished file: ${d.path}", File(d.path).isFile)
        runBlocking { ShareWork.undo(longArrayOf(d.id, had + 1000)) }
        SystemClock.sleep(2000)
        assertTrue("a finished download stays in the list", d.id in Engine.downloads.value)
        assertTrue("its file stays: ${d.path}", File(d.path).isFile)
        assertTrue("the download that was there before stays", had in Engine.downloads.value)
    }

    // ── "Download now" obeys the person's rules: queue and schedule, data allowance, charger ───────────────────────────

    @Test
    fun downloadNowWaitsForAStoppedQueue() {
        runBlocking { Engine.call("stop_queue", "queue" to MAIN_QUEUE) }
        try {
            prefs.shareMode = "now"
            shareText(file)
            val d = one(file)
            noShareLeft()
            SystemClock.sleep(5000)
            val held = Engine.downloads.value.getValue(d.id)
            assertFalse("started past a stopped queue: $held", held.state.active || held.state == State.Completed)
            assertEquals("why it waits", "queue_stopped", held.waiting)
            // Started by the person: then it runs. (What a schedule rule does to a stopped queue is the engine's, B-29.)
            runBlocking { Engine.call("start_queue", "queue" to MAIN_QUEUE) }
            assertEquals(State.Completed, until(d.id, 240) { it.state.ended }.state)
        } finally {
            runBlocking { Engine.call("start_queue", "queue" to MAIN_QUEUE) }
        }
    }

    @Test
    fun downloadNowHoldsAtTheDataAllowance() {
        // A small daily allowance that holds what it covers; today's earlier tests may have used it up already.
        val quota = JSONObject().put("scope", JSONObject().put("kind", "all")).put("period", JSONObject().put("kind", "daily"))
            .put("limit_bytes", 2L shl 20).put("enabled", true).put("action", "hold")
        val number = runBlocking { (Engine.call("add_quota", "quota" to quota) as Number).toInt() }
        try {
            prefs.shareMode = "now"
            val slow = "http://$origin:47402/file"
            shareText(slow)
            val d = until(one(slow).id, 120) { it.waiting == "quota" }
            assertFalse("finished past its allowance: $d", d.state == State.Completed)
            noShareLeft()
        } finally {
            runBlocking { Engine.call("remove_quota", "quota_id" to number) }
        }
    }

    @Test
    fun downloadNowWaitsForTheChargerRule() {
        try {
            shell("dumpsys battery unplug")
            prefs.onlyCharging = true
            prefs.shareMode = "now"
            shareText(file)
            // On battery the app gives the engine no network (Networks.kt): the share is kept, nothing is added or run.
            val end = SystemClock.uptimeMillis() + 20_000
            while (SystemClock.uptimeMillis() < end && Inbox.all(context).isEmpty()) SystemClock.sleep(300)
            SystemClock.sleep(10_000)
            assertTrue("added on battery: ${Engine.downloads.value.values}", Engine.downloads.value.values.none { it.url == file })
            assertEquals("the share kept", 1, Inbox.all(context).size)
            // B-40: the person is told it waits for the charger, not for a network.
            val said = shown()
            assertTrue("the reason shown: $said", context.getString(R.string.rest_charger) in said)
            assertFalse("told to wait for a network: $said", context.getString(R.string.wait_offline) in said)
            shell("dumpsys battery reset")
            shell("dumpsys battery set ac 1")
            // On the charger: taken up by the share job and downloaded to the end.
            val d = one(file, 240)
            assertEquals(State.Completed, until(d.id, 240) { it.state.ended }.state)
            noShareLeft()
        } finally {
            shell("dumpsys battery reset")
            prefs.onlyCharging = false
        }
    }

    /** The texts of VoltGet's notifications now in the shade. */
    private fun shown(): List<String> = context.getSystemService(NotificationManager::class.java).activeNotifications
        .mapNotNull { it.notification.extras.getCharSequence(Notification.EXTRA_TEXT)?.toString() }
}

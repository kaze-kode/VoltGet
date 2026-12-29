// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.os.Environment
import android.os.ParcelFileDescriptor
import android.os.StatFs
import androidx.core.content.FileProvider
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import com.voltget.android.core.Download
import com.voltget.android.core.Engine
import com.voltget.android.core.KeyVault
import com.voltget.android.core.State
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File
import java.net.HttpURLConnection
import java.net.URL
import java.security.MessageDigest
import java.util.concurrent.Executors

/**
 * The real engine on a real Android, downloading from `cargo run -p voltget-testserver --example android_origin` on the
 * development machine. `-e origin 127.0.0.1` with `adb reverse` for a phone, and for an emulator without hardware
 * virtualization: its own network (10.0.2.2) loses bytes when the guest reads slowly.
 */
@RunWith(AndroidJUnit4::class)
class EngineTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val context = instrumentation.targetContext
    private val origin = InstrumentationRegistry.getArguments().getString("origin") ?: "10.0.2.2"

    private fun url(port: Int) = "http://$origin:$port/file"

    @Before
    fun start() {
        allowEverything()
        Engine.start(context)
        runBlocking { withTimeout(120_000) { Engine.ready() } }
        assertEquals(Engine.Status.Ready, Engine.status.value)
    }

    private fun create(url: String, name: String? = null, sha256: String? = null): Long = runBlocking {
        val request = JSONObject().put("url", url).put("destination_dir", "").putOpt("file_name", name).putOpt("expected_sha256", sha256)
            .put("policy", JSONObject().put("limit_bps", JSONObject.NULL).put("interfaces", JSONObject().put("allowed", JSONArray()).put("exclude_metered", false)).put("strict_resume", JSONObject.NULL))
            .put("start_immediately", true)
        (Engine.call("create", "request" to request, "byUser" to true) as Number).toLong()
    }

    private fun until(id: Long, seconds: Long = 180, want: (Download) -> Boolean): Download = runBlocking {
        try {
            withTimeout(seconds * 1000) { Engine.downloads.map { it[id] }.first { it != null && want(it) }!! }
        } catch (e: kotlinx.coroutines.TimeoutCancellationException) {
            throw AssertionError("never happened; it is ${Engine.downloads.value[id]}", e)
        }
    }

    /** The reason of a failure is an event of its own, right behind the state. */
    private fun ended(id: Long) = until(id) { it.state.ended && (it.state != State.Failed || it.error != null) }
    private fun sha(read: () -> java.io.InputStream): String {
        val md = MessageDigest.getInstance("SHA-256")
        read().use { i -> val b = ByteArray(1 shl 16); while (true) { val n = i.read(b); if (n < 0) break; md.update(b, 0, n) } }
        return md.digest().joinToString("") { "%02x".format(it) }
    }

    /** What the slow server has, by plain requests beside each other: one alone would take minutes. */
    private fun slowFile(): ByteArray {
        val pieces = Executors.newFixedThreadPool(48)
        try {
            val size = 512 * 1024
            return (0 until 48).map { i ->
                pieces.submit<ByteArray> {
                    val c = URL(url(47402)).openConnection() as HttpURLConnection
                    c.setRequestProperty("Range", "bytes=${i * size}-${(i + 1) * size - 1}")
                    assertEquals(206, c.responseCode)
                    c.inputStream.use { it.readBytes() }.also { assertEquals(size, it.size) }
                }
            }.fold(ByteArray(0)) { all, piece -> all + piece.get() }
        } finally {
            pieces.shutdownNow()
        }
    }

    private fun discard(id: Long) = runBlocking { Engine.call("remove", "id" to id, "deleteFile" to true); Unit }

    @Test
    fun aFileArrivesWholeInTheDownloadFolder() {
        val want = sha { URL(url(47401)).openStream() }
        val id = create(url(47401), "whole.bin", want)
        val d = ended(id)
        assertEquals("${d.error}", State.Completed, d.state)
        assertTrue(d.path, d.path.contains("/Download/VoltGet/"))
        assertEquals(want, sha { File(d.path).inputStream() })
        assertFalse("a part file was left", File(d.path).parentFile!!.list()!!.any { it.contains("whole.bin") && it != File(d.path).name })
        discard(id)
        assertFalse(File(d.path).exists())
    }

    @Test
    fun aPausedDownloadGoesOnFromWhereItWas() {
        val want = sha { slowFile().inputStream() }
        val id = create(url(47402), "paused.bin")
        until(id) { it.state == State.Downloading && it.done > 3_000_000 }
        runBlocking { Engine.call("pause", "id" to id) }
        val paused = until(id) { it.state == State.Paused }
        assertTrue("$paused", paused.done in 1_000_000 until paused.total!!)
        runBlocking { Engine.call("resume", "id" to id) }
        val again = until(id) { it.state == State.Downloading && it.done > 0 }
        assertTrue("it started over: ${paused.done} then ${again.done}", again.done >= paused.done * 9 / 10)
        val d = ended(id)
        assertEquals("${d.error}", State.Completed, d.state)
        assertEquals(want, sha { File(d.path).inputStream() })
        discard(id)
    }

    /** Counted at the socket, where Android's own figures for a connection are read: paused once in the middle. */
    @Test
    fun anAllowanceCountsWhatCameOverTheNetwork() {
        val quota = JSONObject().put("scope", JSONObject().put("kind", "all")).put("period", JSONObject().put("kind", "daily"))
            .put("limit_bytes", 1L shl 40).put("enabled", true).put("action", "warn")
        val number = runBlocking { (Engine.call("add_quota", "quota" to quota) as Number).toInt() }
        fun used(): Pair<Long, Long> = runBlocking {
            val all = Engine.call("quotas") as JSONArray
            val q = (0 until all.length()).map(all::getJSONObject).first { it.getJSONObject("quota").getInt("id") == number }
            q.getLong("used_bytes") to q.getLong("estimated_bytes")
        }
        try {
            val before = used().first
            val id = create(url(47402), "counted.bin")
            until(id) { it.state == State.Downloading && it.done > 3_000_000 }
            runBlocking { Engine.call("pause", "id" to id) }
            until(id) { it.state == State.Paused }
            runBlocking { Engine.call("resume", "id" to id) }
            val d = ended(id)
            assertEquals("${d.error}", State.Completed, d.state)
            val size = File(d.path).length()
            // Charged once a second, and what was cut off with the last connections a moment later.
            Thread.sleep(5000)
            val (now, estimated) = used()
            val came = now - before
            android.util.Log.i("EngineTest", "counted $came for $size, of it estimated $estimated")
            assertTrue("$came of $size, estimated $estimated", came - estimated >= size && came < size * 5 / 4)
            discard(id)
        } finally {
            runBlocking { Engine.call("remove_quota", "quota_id" to number) }
        }
    }

    @Test
    fun aServerWithoutRangesIsTakenInOnePiece() {
        val id = create(url(47403), "one-piece.bin")
        val d = ended(id)
        assertEquals("${d.error}", State.Completed, d.state)
        assertEquals(2L * 1024 * 1024, File(d.path).length())
        discard(id)
    }

    @Test
    fun aMissingFileSaysSo() {
        val id = create(url(47405), "missing.bin")
        val d = ended(id)
        assertEquals(State.Failed, d.state)
        assertEquals("http_not_found", d.error?.code)
        discard(id)
    }

    @Test
    fun aWrongChecksumFailsTheDownload() {
        val id = create(url(47401), "wrong-sum.bin", "0".repeat(64))
        val d = ended(id)
        assertEquals(State.Failed, d.state)
        assertEquals("integrity", d.error?.kind)
        discard(id)
    }

    @Test
    fun aHostileNameStaysInTheFolder() {
        val id = create(url(47403), "../../../../data/data/evil.bin")
        val d = ended(id)
        assertEquals("${d.error}", State.Completed, d.state)
        assertEquals("VoltGet", File(d.path).canonicalFile.parentFile!!.name)
        discard(id)
    }

    @Test
    fun theNetworksAreKnownAndUsable() {
        assertTrue("${Engine.adapters.value}", Engine.adapters.value.any { it.usable })
    }

    @Test
    fun aSavedPasswordIsNotReadableOnTheDisk() {
        val password = "correct-horse-${System.nanoTime()}"
        runBlocking { Engine.call("set_site_login", "url" to "https://login.example/", "username" to "someone", "password" to password) }
        val hits = context.dataDir.walk().filter { it.isFile && it.length() < 32_000_000 }.filter { f -> runCatching { f.readBytes().decodeToString().contains(password) }.getOrDefault(false) }.toList()
        assertEquals("the password is in $hits", emptyList<File>(), hits)
        val logins = runBlocking { Engine.call("site_logins") }.toString()
        assertTrue(logins, logins.contains("someone"))
        assertFalse(logins.contains(password))
        runBlocking { Engine.call("remove_site_login", "origin" to JSONArray(logins).getJSONObject(0).getString("origin")) }
    }

    @Test
    fun theKeyIsTheSameEveryTimeAndNotOnTheDisk() {
        val file = File(context.noBackupFilesDir, "test.key").apply { delete() }
        val alias = "voltget-test"
        val key = KeyVault(file, alias).key()
        assertNotNull(key)
        assertEquals(32, key!!.size)
        assertArrayEquals(key, KeyVault(file, alias).key())
        assertFalse(file.readBytes().asList().windowed(32).any { it == key.asList() })
        // Changed on the disk: never a wrong key, but a new one.
        file.writeBytes(file.readBytes().also { it[20] = (it[20] + 1).toByte() })
        val next = KeyVault(file, alias).key()
        assertNotNull(next)
        assertFalse(key.contentEquals(next))
        file.delete()
    }

    private fun shell(command: String): String =
        ParcelFileDescriptor.AutoCloseInputStream(instrumentation.uiAutomation.executeShellCommand(command)).use { it.readBytes().decodeToString() }

    /**
     * The disk full before the start, and full again in the middle: said, never a wrong file; with room again the
     * download goes on and is whole. Another app (here the shell) takes the room, so the engine's own count of what
     * it has claimed cannot help.
     */
    @Test
    fun aFullDiskIsSaidAndTheDownloadGoesOnWhenThereIsRoom() {
        val want = sha { slowFile().inputStream() }
        val folder = File(Environment.getExternalStoragePublicDirectory(Environment.DIRECTORY_DOWNLOADS), "VoltGet").apply { mkdirs() }
        fun free() = StatFs(folder.path).availableBytes
        val filler = "/data/local/tmp/vg-fill"
        fun fill(leave: Long) {
            shell("rm -f $filler")
            shell("fallocate -l ${free() - leave} $filler")
            assumeTrue("the disk could not be filled: ${free()} bytes free (${shell("ls -l $filler")})", free() < leave + 16_000_000)
        }
        fun room() = shell("rm -f $filler")
        fun again(id: Long) = runBlocking { Engine.call("retry_now", "id" to id); Unit }
        try {
            // Full before it starts.
            fill(4_000_000)
            val first = create(url(47402), "full-before.bin")
            val refused = ended(first)
            android.util.Log.i("EngineTest", "full before the start: ${refused.state} ${refused.error}")
            assertEquals("${refused.error}", State.Failed, refused.state)
            room()
            again(first)
            val done = ended(first)
            assertEquals("${done.error}", State.Completed, done.state)
            assertEquals(want, sha { File(done.path).inputStream() })
            discard(first)

            // Full in the middle.
            val second = create(url(47402), "full-during.bin")
            until(second) { it.state == State.Downloading && it.done > 2_000_000 }
            fill(1_000_000)
            val stopped = ended(second)
            android.util.Log.i("EngineTest", "full in the middle: ${stopped.state} ${stopped.error}")
            if (stopped.state == State.Failed) {
                assertTrue("${stopped.error}", stopped.error != null)
                room()
                again(second)
            }
            val whole = ended(second)
            assertEquals("${whole.error}", State.Completed, whole.state)
            assertEquals(want, sha { File(whole.path).inputStream() })
            discard(second)
        } finally {
            room()
        }
    }

    @Test
    fun theAppsOwnFilesCannotBeShared() {
        val state = File(context.filesDir, "state").listFiles()!!.first { it.isFile }
        assertThrows(IllegalArgumentException::class.java) { FileProvider.getUriForFile(context, context.packageName + ".files", state) }
    }
}

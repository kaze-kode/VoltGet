// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.media.MediaExtractor
import android.media.MediaFormat
import android.os.Build
import androidx.test.ext.junit.runners.AndroidJUnit4
import androidx.test.platform.app.InstrumentationRegistry
import com.voltget.android.core.Engine
import com.voltget.android.core.MediaTool
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Assume.assumeTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import java.io.File

/**
 * Android's own muxer on this Android, with streams as sites deliver them (four seconds, 100 pictures, 174 pieces of AAC
 * or 201 of Opus; test patterns made by FFmpeg, see docs/android/BUILD.md). What the engine does around it is tested in
 * `crates/voltget-app-api/tests/media_by_system.rs`.
 */
@RunWith(AndroidJUnit4::class)
class MediaToolTest {
    private val instrumentation = InstrumentationRegistry.getInstrumentation()
    private val dir = File(instrumentation.targetContext.cacheDir, "media-tool-test")

    @Before
    fun fixtures() {
        // `mediaStopped` is in the engine's library.
        Engine.start(instrumentation.targetContext)
        runBlocking { withTimeout(120_000) { Engine.ready() } }
        dir.deleteRecursively()
        dir.mkdirs()
        for (f in instrumentation.context.assets.list("media")!!) {
            instrumentation.context.assets.open("media/$f").use { i -> File(dir, f).outputStream().use { i.copyTo(it) } }
        }
    }

    private fun input(files: List<String>, video: Boolean, audio: Boolean, lead: Long = 0) =
        JSONObject().put("files", JSONArray(files.map { File(dir, it).path })).put("video", video).put("audio", audio).put("lead_us", lead)

    private fun ask(request: JSONObject): List<JSONObject> {
        val answer = JSONObject(MediaTool.answer(0, request.toString()) { false })
        assertTrue("$answer", answer.has("tracks"))
        return answer.getJSONArray("tracks").let { a -> List(a.length()) { a.getJSONObject(it) } }
    }

    private fun copy(container: String, vararg inputs: JSONObject): Pair<File, Map<String, JSONObject>> {
        val out = File(dir, "out-${System.nanoTime()}.$container")
        val wrote = ask(JSONObject().put("copy", JSONObject().put("inputs", JSONArray(inputs.toList())).put("output", out.path).put("container", container)))
        val have = ask(JSONObject().put("read", out.path))
        assertEquals("$wrote then $have", wrote.map { it.getString("sort") to it.getLong("samples") }.toSet(), have.map { it.getString("sort") to it.getLong("samples") }.toSet())
        return out to have.associateBy { it.getString("codec") }
    }

    private fun check(t: JSONObject?, samples: Long, seconds: Double) {
        assertEquals("$t", samples, t!!.getLong("samples"))
        assertTrue("$t", Math.abs(t.getLong("duration_ms") / 1000.0 - seconds) < 0.25)
    }

    @Test
    fun separateTransportStreamsBecomeOneMp4() {
        val (_, t) = copy("mp4", input(listOf("picture.ts"), true, false), input(listOf("sound.ts"), false, true))
        check(t["h264"], 100, 4.0)
        check(t["aac"], 174, 4.0)
        assertEquals(240, t["h264"]!!.getInt("height"))
    }

    @Test
    fun separateFragmentsAndReorderedPicturesBecomeOneMp4() {
        for (picture in listOf("picture.mp4" to "h264", "reordered.mp4" to "h264", "hevc.mp4" to "hevc")) {
            val (file, t) = copy("mp4", input(listOf(picture.first), true, false), input(listOf("sound.m4a"), false, true))
            check(t[picture.second], 100, 4.0)
            check(t["aac"], 174, 4.0)
            // It can be wound: a frame after three seconds is there at once.
            val x = MediaExtractor()
            x.setDataSource(file.path)
            for (i in 0 until x.trackCount) if (x.getTrackFormat(i).getString(MediaFormat.KEY_MIME)!!.startsWith("video/")) x.selectTrack(i)
            x.seekTo(3_500_000, MediaExtractor.SEEK_TO_PREVIOUS_SYNC)
            assertTrue("${picture.first}: ${x.sampleTime}", x.sampleTime in 2_900_000..3_200_000)
            x.release()
        }
    }

    @Test
    fun aTransportStreamGivesAnMp4AndItsSound() {
        val (_, whole) = copy("mp4", input(listOf("both.ts"), true, true))
        check(whole["h264"], 100, 4.0)
        check(whole["aac"], 174, 4.0)
        val (_, sound) = copy("m4a", input(listOf("both.ts"), false, true))
        assertEquals(setOf("aac"), sound.keys)
        check(sound["aac"], 174, 4.0)
    }

    /** Parts that each start their clock anew play one after the other. */
    @Test
    fun partsWithClocksOfTheirOwnFollowOneAnother() {
        val (_, t) = copy("mp4", input(listOf("both.ts", "both.ts", "both.ts"), true, true))
        check(t["h264"], 300, 12.0)
        check(t["aac"], 522, 12.0)
    }

    @Test
    fun vp9AndOpusBecomeOneWebm() {
        assumeTrue(Build.VERSION.SDK_INT >= 29)
        val (_, t) = copy("webm", input(listOf("picture.webm"), true, false), input(listOf("sound.webm"), false, true))
        check(t["vp9"], 100, 4.0)
        check(t["opus"], 201, 4.0)
        val (_, sound) = copy("opus", input(listOf("sound.webm"), false, true))
        check(sound["opus"], 201, 4.0)
    }

    @Test
    fun av1GoesIntoMp4WhereTheSystemCan() {
        assumeTrue(Build.VERSION.SDK_INT >= 34)
        val (_, t) = copy("mp4", input(listOf("av1.mp4"), true, false), input(listOf("sound.m4a"), false, true))
        check(t["av1"], 100, 4.0)
    }

    /** A sound that begins half a second after its picture still does. */
    @Test
    fun whatLiesBetweenTheStartsStays() {
        val (file, _) = copy("mp4", input(listOf("picture.ts"), true, false), input(listOf("sound.ts"), false, true, 500_000))
        val x = MediaExtractor()
        x.setDataSource(file.path)
        val starts = (0 until x.trackCount).associate { i ->
            x.selectTrack(i)
            x.seekTo(0, MediaExtractor.SEEK_TO_CLOSEST_SYNC)
            val at = x.sampleTime
            x.unselectTrack(i)
            x.getTrackFormat(i).getString(MediaFormat.KEY_MIME)!!.substringBefore('/') to at
        }
        x.release()
        assertTrue("$starts", starts["audio"]!! - starts["video"]!! in 400_000..600_000)
    }

    @Test
    fun aCopyStopsWhenTheEngineSaysSo() {
        val o = JSONObject().put("inputs", JSONArray(listOf(input(listOf("both.ts", "both.ts"), true, true)))).put("output", File(dir, "stopped.mp4").path).put("container", "mp4")
        // The engine has ended every job it does not know.
        val a = JSONObject(MediaTool.answer(0, JSONObject().put("copy", o).toString()))
        assertTrue("$a", a.has("stopped"))
    }

    @Test
    fun whatCannotBeReadIsSaid() {
        File(dir, "page.ts").writeText("<html>not a video</html>")
        val a = JSONObject(MediaTool.answer(0, JSONObject().put("read", File(dir, "page.ts").path).toString()))
        assertTrue("$a", a.has("failed"))
    }
}

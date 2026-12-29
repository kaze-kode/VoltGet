// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import android.media.MediaCodec
import android.media.MediaExtractor
import android.media.MediaFormat
import android.media.MediaMuxer
import android.os.Build
import android.util.Log
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.io.IOException
import java.io.RandomAccessFile
import java.nio.ByteBuffer

/**
 * Joins the parts of a stream with Android's own muxer: a separate picture and sound into one file, a transport stream
 * into an MP4, the sound out of a video. Samples are copied as they are; nothing is decoded or encoded.
 *
 * The engine decides what is copied and checks the result (`crates/voltget-app-api/src/media_job/by_system.rs`); this
 * only does what it is asked and counts what it did. It runs on the engine's thread and blocks it until it is done.
 */
internal object MediaTool {
    private class Stopped : Exception()
    private class NoRoom(message: String) : IOException(message)

    fun answer(job: Long, request: String, stopped: () -> Boolean = { Native.mediaStopped(job) }): String = try {
        val o = JSONObject(request)
        val tracks = if (o.has("read")) read(o.getString("read"), stopped) else copy(o.getJSONObject("copy"), stopped)
        JSONObject().put("tracks", JSONArray(tracks.map { it.json() }))
    } catch (_: Stopped) {
        JSONObject().put("stopped", "")
    } catch (e: NoRoom) {
        JSONObject().put("storage", e.message)
    } catch (e: Exception) {
        Log.w("VoltGet", "The tracks could not be copied", e)
        JSONObject().put("failed", "Android's muxer stopped: ${e.message ?: e.javaClass.simpleName}")
    }.toString()

    /** What was read from or written to one track. */
    private class Track(val format: MediaFormat) {
        val mime: String = format.getString(MediaFormat.KEY_MIME).orEmpty()
        val video get() = mime.startsWith("video/")
        val audio get() = mime.startsWith("audio/")
        var samples = 0L
        var first = Long.MAX_VALUE
        var last = Long.MIN_VALUE
        private var previous = Long.MIN_VALUE
        private var step = 0L

        fun saw(time: Long) {
            samples++
            if (time < first) first = time
            if (time > last) last = time
            if (previous != Long.MIN_VALUE && time > previous && (step == 0L || time - previous < step)) step = time - previous
            previous = time
        }

        /** Where the next sample would be. */
        val end get() = if (samples == 0L) 0 else last + step

        fun json() = JSONObject()
            .put("sort", if (video) "video" else "audio")
            .put("codec", NAMES[mime] ?: mime.substringAfter('/'))
            .put("samples", samples)
            .put("duration_ms", if (samples == 0L) 0 else (end - first) / 1000)
            .apply { if (format.containsKey(MediaFormat.KEY_HEIGHT)) put("height", format.getInteger(MediaFormat.KEY_HEIGHT)) }
    }

    private val NAMES = mapOf(
        "video/avc" to "h264", "video/hevc" to "hevc", "video/av01" to "av1", "video/x-vnd.on2.vp9" to "vp9", "video/x-vnd.on2.vp8" to "vp8",
        "video/mp4v-es" to "mpeg4", "video/mpeg2" to "mpeg2video", "video/3gpp" to "h263",
        "audio/mp4a-latm" to "aac", "audio/opus" to "opus", "audio/vorbis" to "vorbis", "audio/mpeg" to "mp3", "audio/ac3" to "ac3",
        "audio/eac3" to "eac3", "audio/flac" to "flac", "audio/mpeg-L2" to "mp2",
    )

    /** One source file, from its first sample to its last. */
    private class Source(file: String, wanted: (Track) -> Boolean) : AutoCloseable {
        private val extractor = MediaExtractor()
        private val ending = Ending.of(File(file))
        val tracks = HashMap<Int, Track>()
        private var buffer: ByteBuffer

        init {
            try {
                extractor.setDataSource(file)
                for (i in 0 until extractor.trackCount) {
                    val t = Track(extractor.getTrackFormat(i))
                    if (wanted(t)) {
                        tracks[i] = t
                        extractor.selectTrack(i)
                    }
                }
            } catch (e: Exception) {
                close()
                throw e
            }
            val largest = tracks.values.maxOfOrNull { if (it.format.containsKey(MediaFormat.KEY_MAX_INPUT_SIZE)) it.format.getInteger(MediaFormat.KEY_MAX_INPUT_SIZE) else 0 } ?: 0
            buffer = ByteBuffer.allocateDirect(largest.coerceIn(1 shl 20, 32 shl 20))
        }

        /** The track of the sample that comes next; null at the end. */
        val next: Track? get() = extractor.sampleTrackIndex.takeIf { it >= 0 }?.let { tracks[it] }
        val index: Int get() = extractor.sampleTrackIndex
        val time: Long get() = extractor.sampleTime

        fun sample(): ByteBuffer {
            while (true) {
                buffer.clear()
                val size = try {
                    extractor.readSampleData(buffer, 0)
                } catch (e: IllegalArgumentException) {
                    // A picture larger than the format said.
                    if (buffer.capacity() >= 128 shl 20) throw e
                    buffer = ByteBuffer.allocateDirect(buffer.capacity() * 2)
                    continue
                }
                buffer.position(0)
                buffer.limit(size.coerceAtLeast(0))
                return buffer
            }
        }

        val flags: Int
            get() {
                val f = extractor.sampleFlags
                if (f and MediaExtractor.SAMPLE_FLAG_ENCRYPTED != 0) throw IOException("the stream is encrypted")
                var out = 0
                if (f and MediaExtractor.SAMPLE_FLAG_SYNC != 0) out = out or MediaCodec.BUFFER_FLAG_KEY_FRAME
                if (Build.VERSION.SDK_INT >= 26 && f and MediaExtractor.SAMPLE_FLAG_PARTIAL_FRAME != 0) out = out or MediaCodec.BUFFER_FLAG_PARTIAL_FRAME
                return out
            }

        fun advance() = extractor.advance()

        override fun close() {
            extractor.release()
            ending?.close()
        }
    }

    /**
     * Android's reader of transport streams hands out a picture when the next one begins, so the last one stays inside.
     * While the file is read, it ends with the start of one more: two packets that hold nothing but an access unit
     * delimiter. They are taken off again; left there by a process that ended, they harm nothing and are not added twice.
     */
    private class Ending(private val file: RandomAccessFile, private val length: Long) : AutoCloseable {
        override fun close() = file.use { it.setLength(length) }

        companion object {
            fun of(path: File): Ending? {
                val file = try {
                    RandomAccessFile(path, "rw")
                } catch (_: IOException) {
                    return null
                }
                try {
                    val size = file.length()
                    val tail = ByteArray(minOf(size - size % TS, TS * 32_768L).toInt())
                    file.seek(size - size % TS - tail.size)
                    file.readFully(tail)
                    if (size % TS == 0L) {
                        val end = delimiters(tail)
                        if (end != null) {
                            val there = tail.size >= end.size && tail.copyOfRange(tail.size - end.size, tail.size).let { t -> (0 until end.size).all { it % TS == 3 || t[it] == end[it] } }
                            if (there) return Ending(file, size - end.size)
                            file.seek(size)
                            file.write(end)
                            return Ending(file, size)
                        }
                    }
                } catch (e: IOException) {
                    Log.w("VoltGet", "The stream's end stays as it is", e)
                }
                file.close()
                return null
            }
        }
    }

    private const val TS = 188

    /** The packets that follow [tail], the end of a transport stream; null where there is no picture this knows. */
    internal fun delimiters(tail: ByteArray): ByteArray? {
        val b = { i: Int -> tail.getOrElse(i) { 0 }.toInt() and 0xff }
        val counters = HashMap<Int, Int>()
        var pid = -1
        var pes = 0
        for (p in 0 until tail.size / TS) {
            val o = p * TS
            if (b(o) != 0x47) return null
            val id = (b(o + 1) and 0x1f shl 8) or b(o + 2)
            val from = when (b(o + 3) shr 4 and 3) {
                1 -> o + 4
                3 -> o + 5 + b(o + 4)
                else -> continue
            }
            counters[id] = b(o + 3) and 0xf
            if (b(o + 1) and 0x40 == 0 || from + 20 > o + TS) continue
            if (b(from) == 0 && b(from + 1) == 0 && b(from + 2) == 1 && b(from + 3) and 0xf0 == 0xe0 && b(from + 7) and 0x80 != 0) {
                pid = id
                pes = from
            }
        }
        if (pid < 0) return null
        var at = pes + 9 + b(pes + 8)
        while (at < pes + 64 && b(at) == 0) at++
        if (b(at) != 1) return null
        val unit = when {
            b(at + 1) and 0x1f == 9 -> byteArrayOf(0, 0, 0, 1, 9, 0xf0.toByte())
            b(at + 1) == 0x46 -> byteArrayOf(0, 0, 0, 1, 0x46, 1, 0x50)
            else -> return null
        }
        val body = byteArrayOf(0, 0, 1, b(pes + 3).toByte(), 0, (8 + unit.size * 2).toByte(), 0x80.toByte(), 0x80.toByte(), 5) +
            ByteArray(5) { i -> (if (i == 0) (b(pes + 9) and 0x0f) or 0x20 else b(pes + 9 + i)).toByte() } + unit + unit
        val out = ByteArray(TS * 2) { 0xff.toByte() }
        for (n in 0..1) {
            val o = n * TS
            out[o] = 0x47
            out[o + 1] = (0x40 or (pid shr 8)).toByte()
            out[o + 2] = pid.toByte()
            out[o + 3] = (0x30 or ((counters[pid]!! + 1 + n) and 0xf)).toByte()
            out[o + 4] = (TS - 5 - body.size).toByte()
            out[o + 5] = 0
            body.copyInto(out, o + TS - body.size)
        }
        return out
    }

    /** One coded sound or picture within what the extractor gave. */
    internal class Piece(val at: Int, val size: Int, val after: Long)

    /**
     * Out of a transport stream AAC comes as a pack of frames, each with the header that stream needs. A file holds
     * them one by one and bare.
     */
    internal fun pieces(b: ByteBuffer): List<Piece> {
        val u = { i: Int -> b.get(i).toInt() and 0xff }
        val out = ArrayList<Piece>()
        var at = 0
        while (at + 7 <= b.limit()) {
            if (u(at) != 0xff || u(at + 1) and 0xf6 != 0xf0) return listOf(Piece(0, b.limit(), 0))
            val head = if (u(at + 1) and 1 != 0) 7 else 9
            val size = (u(at + 3) and 3 shl 11) or (u(at + 4) shl 3) or (u(at + 5) shr 5)
            val rate = RATES.getOrNull(u(at + 2) shr 2 and 0xf)
            if (rate == null || size <= head || at + size > b.limit()) return listOf(Piece(0, b.limit(), 0))
            out += Piece(at + head, size - head, out.size * 1_024_000_000L / rate)
            at += size
        }
        return if (at == b.limit() && out.isNotEmpty()) out else listOf(Piece(0, b.limit(), 0))
    }

    private val RATES = listOf(96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350)
    private const val AAC = "audio/mp4a-latm"

    private fun read(file: String, stopped: () -> Boolean): List<Track> = Source(file) { it.video || it.audio }.use { s ->
        var n = 0
        while (true) {
            val t = s.next ?: break
            val sample = s.sample()
            if (t.mime == AAC) for (p in pieces(sample)) { if (p.size > 0) t.saw(s.time + p.after) } else if (sample.hasRemaining()) t.saw(s.time)
            s.advance()
            if (n++ and 63 == 0 && stopped()) throw Stopped()
        }
        s.tracks.toSortedMap().values.toList()
    }

    /** One input of a copy: its files one after another, on one clock. */
    private class Input(o: JSONObject) : AutoCloseable {
        private val files = o.getJSONArray("files").let { a -> List(a.length()) { a.getString(it) } }
        private val video = o.getBoolean("video")
        private val audio = o.getBoolean("audio")
        private var at = 0
        private var source = open()

        /** Added to the sources' times. */
        var shift = 0L
        var picture: Track? = null
        var sound: Track? = null
        var pictureOut = -1
        var soundOut = -1

        init {
            picture = source.tracks.values.firstOrNull { it.video }
            sound = source.tracks.values.firstOrNull { it.audio }
            if (picture == null && sound == null) {
                source.close()
                throw IOException("no track that can be copied")
            }
        }

        private fun open(): Source {
            var v = false
            var a = false
            // The first picture and the first sound: a file has one of each, or it is the one that plays.
            return Source(files[at]) { t ->
                when {
                    t.video && video && !v -> true.also { v = true }
                    t.audio && audio && !a -> true.also { a = true }
                    else -> false
                }
            }
        }

        val first: Long get() = source.time

        /** Time of the next sample on the output's clock; null when there is none left. */
        val due: Long?
            get() {
                while (source.next == null) {
                    if (at + 1 >= files.size) return null
                    source.close()
                    at++
                    source = open()
                    if (source.next == null) continue
                    // The next file starts its clock anew: it goes on where the longest track ended.
                    shift = maxOf(picture?.end ?: 0, sound?.end ?: 0) - source.time
                }
                return source.time + shift
            }

        val now: Source get() = source

        override fun close() = source.close()
    }

    private fun copy(o: JSONObject, stopped: () -> Boolean): List<Track> {
        val output = o.getString("output")
        val container = o.getString("container")
        val type = when (container) {
            "webm" -> MediaMuxer.OutputFormat.MUXER_OUTPUT_WEBM
            "opus" -> if (Build.VERSION.SDK_INT >= 29) MediaMuxer.OutputFormat.MUXER_OUTPUT_OGG else throw IOException("this Android writes no Opus files")
            else -> MediaMuxer.OutputFormat.MUXER_OUTPUT_MPEG_4
        }
        val inputs = ArrayList<Input>()
        val muxer = MediaMuxer(output, type)
        var started = false
        try {
            val list = o.getJSONArray("inputs")
            for (i in 0 until list.length()) inputs += Input(list.getJSONObject(i))
            // Separate tracks keep what lies between their starts (a sound that begins a moment after its picture),
            // unless their clocks have nothing to do with each other. `lead_us` is what the file's own clock said before the
            // extractor set it to zero.
            val starts = inputs.mapIndexed { i, s -> s.first + list.getJSONObject(i).optLong("lead_us") }
            val least = starts.min()
            inputs.forEachIndexed { i, s ->
                val lead = (starts[i] - least).takeIf { it < 10_000_000 } ?: 0
                s.shift = lead - s.first
            }
            val written = ArrayList<Track>()
            for (s in inputs) {
                s.picture = s.picture?.let { t ->
                    if (t.format.containsKey(MediaFormat.KEY_ROTATION)) muxer.setOrientationHint(t.format.getInteger(MediaFormat.KEY_ROTATION))
                    s.pictureOut = muxer.addTrack(t.format)
                    Track(t.format).also { written += it }
                }
                s.sound = s.sound?.let { t ->
                    // Its frames are written bare ([pieces]).
                    if (t.mime == AAC) t.format.setInteger(MediaFormat.KEY_IS_ADTS, 0)
                    s.soundOut = muxer.addTrack(t.format)
                    Track(t.format).also { written += it }
                }
            }
            muxer.start()
            started = true
            val info = MediaCodec.BufferInfo()
            val folder = File(output).parentFile
            var n = 0
            while (true) {
                // Whichever is furthest behind, so that the two lie beside each other in the file.
                val s = inputs.filter { it.due != null }.minByOrNull { it.due!! } ?: break
                val source = s.now
                val kind = source.next!!
                val into = if (kind.video) s.picture else s.sound
                if (into == null) throw IOException("a later part holds a track the first does not")
                if (into.mime != kind.mime) throw IOException("the codec changes within the stream")
                val sample = source.sample()
                val flags = source.flags
                val parts = if (kind.mime == AAC) pieces(sample) else listOf(Piece(0, sample.limit(), 0))
                for (p in parts) {
                    if (p.size == 0) continue
                    var time = (source.time + p.after + s.shift).coerceAtLeast(0)
                    // A clock that starts again within a file.
                    if (into.samples > 0 && time < into.last - 1_000_000) {
                        s.shift += into.end - time
                        time = into.end
                    }
                    // Sound only goes forward; pictures may be stored out of the order they are shown in.
                    if (!kind.video && into.samples > 0 && time <= into.last) time = into.last + 1
                    info.set(p.at, p.size, time, flags)
                    muxer.writeSampleData(if (kind.video) s.pictureOut else s.soundOut, sample, info)
                    into.saw(time)
                }
                source.advance()
                if (n++ and 63 == 0) {
                    if (stopped()) throw Stopped()
                    if (folder != null && folder.usableSpace < LEAST_ROOM) throw NoRoom("there is no room left to put the file together")
                }
            }
            muxer.stop()
            started = false
            return written
        } catch (e: IllegalStateException) {
            // The muxer says nothing about why it stopped.
            if ((File(output).parentFile?.usableSpace ?: Long.MAX_VALUE) < LEAST_ROOM) throw NoRoom("there is no room left to put the file together")
            throw e
        } finally {
            inputs.forEach { runCatching { it.close() } }
            if (started) runCatching { muxer.stop() }
            runCatching { muxer.release() }
        }
    }

    private const val LEAST_ROOM = 16L shl 20
}

// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import java.io.File
import java.nio.ByteBuffer

/** What the muxer needs and Android's reader of transport streams does not give ([MediaTool]). */
class MediaToolUnitTest {
    private val media = File("src/androidTest/assets/media")

    private fun frame(body: Int, rateIndex: Int = 4): ByteArray {
        val n = body + 7
        return byteArrayOf(0xff.toByte(), 0xf1.toByte(), (0x40 or (rateIndex shl 2)).toByte(), (0x80 or (n shr 11)).toByte(), (n shr 3).toByte(), ((n and 7 shl 5) or 0x1f).toByte(), 0xfc.toByte()) + ByteArray(body) { 7 }
    }

    @Test fun `a pack of AAC frames comes apart, each at its own time`() {
        val p = MediaTool.pieces(ByteBuffer.wrap(frame(100) + frame(250) + frame(30)))
        assertEquals(listOf(7, 114, 371), p.map { it.at })
        assertEquals(listOf(100, 250, 30), p.map { it.size })
        assertEquals(listOf(0L, 23_219L, 46_439L), p.map { it.after })
    }

    @Test fun `a bare frame and half a pack stay as they are`() {
        assertEquals(listOf(0 to 50), MediaTool.pieces(ByteBuffer.wrap(ByteArray(50) { 0x21 })).map { it.at to it.size })
        val cut = (frame(100) + frame(100)).copyOf(150)
        assertEquals(listOf(0 to 150), MediaTool.pieces(ByteBuffer.wrap(cut)).map { it.at to it.size })
        assertEquals(1, MediaTool.pieces(ByteBuffer.allocate(0)).size)
    }

    @Test fun `the packets that close the last picture go on with its stream`() {
        val ts = File(media, "picture.ts").readBytes()
        val end = MediaTool.delimiters(ts)!!
        assertEquals(376, end.size)
        for (o in listOf(0, 188)) {
            assertEquals(0x47, end[o].toInt())
            // As long as a packet is: header, stuffing and what it carries.
            assertEquals(188, 5 + end[o + 4].toInt().and(0xff) + 26)
            assertArrayEquals(byteArrayOf(0, 0, 0, 1, 9, 0xf0.toByte()), end.copyOfRange(o + 182, o + 188))
        }
        val pid = end[1].toInt().and(0x1f) to end[2]
        val last = (ts.size / 188 - 1 downTo 0).map { it * 188 }.first { ts[it + 1].toInt().and(0x1f) to ts[it + 2] == pid && ts[it + 3].toInt().and(0x10) != 0 }
        assertEquals(ts[last + 3].toInt().and(0xf).inc().and(0xf), end[3].toInt().and(0xf))
        assertEquals(end[3].toInt().and(0xf).inc().and(0xf), end[191].toInt().and(0xf))
    }

    @Test fun `what has no picture gets no packets`() {
        assertNull(MediaTool.delimiters(File(media, "sound.ts").readBytes()))
        assertNull(MediaTool.delimiters(File(media, "picture.mp4").readBytes().let { it.copyOf(it.size - it.size % 188) }))
        assertNull(MediaTool.delimiters(ByteArray(0)))
        assertNull(MediaTool.delimiters(ByteArray(376) { 0x47 }))
    }
}

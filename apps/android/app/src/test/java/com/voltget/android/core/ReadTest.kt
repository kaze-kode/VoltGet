// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import com.voltget.android.work.Transfers
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** The engine's JSON as it really is: the summary is one the bridge's own test prints (crates/voltget-android/tests). */
class ReadTest {
    private val summary = """{"category":"other","created_at_unix":1797116392,"destination":"/storage/emulated/0/Download/VoltGet/a.bin","downloaded_bytes":0,"error":{"code":"connection_failed","kind":"network","message":"refused","retryable":true},"eta_seconds":null,"file_name":"a.bin","hold":null,"id":1,"metered_available":false,"previewable":false,"priority":"normal","queue_id":1,"retry":{"attempt":4,"next_at_unix_ms":1797116474823},"retrying":false,"source":{"health":"pending","origin":"address"},"speed_bps":0,"state":"queued","total_bytes":null,"url":"http://127.0.0.1:53391/file","waiting":"retrying","waiting_until_unix_ms":1797116474823,"something_new":[1]}"""

    @Test fun `a summary is read, and what is not known is null and not zero`() {
        val d = Read.download(JSONObject(summary))
        assertEquals(State.Queued, d.state)
        assertNull(d.total)
        assertNull(d.fraction)
        assertNull(d.hold)
        assertNull(d.etaSecs)
        assertEquals("retrying", d.waiting)
        assertEquals("connection_failed", d.error?.code)
        assertTrue(d.underWay)
    }

    @Test fun `progress goes over what was known`() {
        val was = Read.download(JSONObject(summary))
        val d = Read.progress(was, JSONObject("""{"event":"download_progress","id":1,"state":"downloading","downloaded_bytes":50,"total_bytes":200,"speed_bps":10,"eta_seconds":15,"range_map":[100,178,0],"per_interface":[{"interface_id":3,"interface_name":"wlan0","bytes":50,"speed_bps":10}],"volt_boost":{"active_connections":4}}"""))
        assertEquals(0.25f, d.fraction)
        assertEquals("a.bin", d.name)
        assertEquals(listOf(100, 178, 0), d.map!!.map { it.toInt() and 0xFF })
        assertEquals(4, d.connections)
        assertEquals("wlan0", d.links.single().name)
        assertNull(d.waiting)
    }

    @Test fun `a progress that changed nothing is equal, so nothing is drawn again`() {
        val e = JSONObject("""{"id":1,"state":"downloading","downloaded_bytes":50,"speed_bps":10,"range_map":[1,2]}""")
        val was = Read.download(JSONObject(summary))
        assertEquals(Read.progress(was, e), Read.progress(was, e))
    }

    /** The names are the ones the bridge's own test holds (a_live_recording_says_it_is_one_and_is_stopped_and_kept_by_json). */
    private fun recorded(segments: Int, end: String? = null) =
        JSONObject("""{"id":1,"state":"downloading","downloaded_bytes":564,"total_bytes":null,"speed_bps":10,"capture":{"captured_secs":1.0,"segments":$segments,"missed_segments":0,"resumes":0}}""")
            .apply { if (end != null) getJSONObject("capture").put("end", end) }

    @Test fun `stop and keep is offered for a live recording that is running, and for nothing else`() {
        val was = Read.download(JSONObject(summary))
        val d = Read.progress(was, recorded(3))
        assertTrue(d.recording)
        assertTrue("and so in the list as it is read whole", Read.download(recorded(3)).recording)
        for (s in State.entries) assertEquals("$s", s == State.Downloading, d.copy(state = s).recording)
        assertFalse("a file has its own end", was.copy(state = State.Downloading).recording)
        assertFalse("there would be no file yet", Read.progress(was, recorded(0)).recording)
        for (end in listOf("stopped", "ended", "stalled", "limit_reached", "failed")) assertFalse(end, Read.progress(d, recorded(3, end)).recording)
    }

    @Test fun `a recording that begins or ends is drawn, though no byte came with it`() {
        val was = Read.download(JSONObject(summary))
        val d = Read.progress(was, recorded(3))
        assertNotEquals(Read.progress(was, recorded(0)), d)
        assertNotEquals(d, Read.progress(d, recorded(3, "stopped")))
        assertEquals(d, Read.progress(d, recorded(3)))
    }

    /** As the engine has it (`torrent_socks5` in voltget-app-api): the proxy's dialog says which of the two it is. */
    @Test fun `only a SOCKS5 proxy carries torrents, and every other is said not to`() {
        assertTrue(Proxy.carriesTorrents("socks5"))
        for (kind in listOf("http", "https", "socks4", "system", "")) assertFalse(kind, Proxy.carriesTorrents(kind))
    }

    @Test fun `a state of a later engine is waiting, not a crash`() = assertEquals(State.Queued, State.of("hibernating"))

    @Test fun `the phone is kept awake only for what goes on by itself`() {
        val d = Read.download(JSONObject(summary))
        assertTrue(Transfers.summary(listOf(d)).any)
        assertTrue(Transfers.summary(listOf(d.copy(state = State.Downloading))).any)
        for (reason in listOf(null, "credentials", "user", "queue_stopped", "quota", "scheduled")) assertFalse("$reason", Transfers.summary(listOf(d.copy(waiting = reason))).any)
        assertFalse(Transfers.summary(listOf(d.copy(state = State.Paused))).any)
    }

    @Test fun `the whole is shown only when every size is known`() {
        val d = Read.download(JSONObject(summary)).copy(state = State.Downloading, done = 10, total = 100)
        assertEquals(0.1f, Transfers.summary(listOf(d, d)).fraction)
        assertNull(Transfers.summary(listOf(d, d.copy(total = null))).fraction)
    }

    /** `FileConsistency` is tagged with its state (crates/voltget-app-api/src/dto.rs), and a checksum says who gave it. */
    @Test
    fun theChecksAreReadAsTheEngineSaysThem() {
        fun details(more: String) = Read.details(JSONObject("""{"summary":$summary,$more}"""), null)
        assertEquals("validator_consistent", details(""""consistency":{"state":"validator_consistent"}""").consistency)
        assertEquals("unverified", details(""""consistency":{"state":"unverified","reason":"busy"}""").consistency)
        assertNull(details(""""consistency":null""").consistency)
        val sum = "ab".repeat(32)
        assertEquals(Checksum("sha256", sum, "user", null), details(""""checksum":{"spec":{"algorithm":"sha256","value":"$sum","trust":"user"}}""").checksum)
        assertEquals(Checksum("sha256", sum, "user", true), details(""""checksum":{"spec":{"algorithm":"sha256","value":"$sum","trust":"user"},"verified":true}""").checksum)
        assertEquals("the site's own, not the person's", Checksum("sha512", sum, "same_source", false), details(""""checksum":{"spec":{"algorithm":"sha512","value":"$sum","trust":"same_source"},"verified":false}""").checksum)
        assertNull("who gave it is not made up", details(""""checksum":{"spec":{"algorithm":"sha256","value":"$sum"}}""").checksum?.trust)
        assertNull(details(""""checksum":null""").checksum)
    }

    /** `TorrentDetails.unconfirmed`: said of a torrent that finished with a doubt, and of no other (A-12). */
    @Test
    fun `what a finished torrent could not confirm is read`() {
        fun details(torrent: String) = Read.details(JSONObject("""{"summary":$summary,"torrent":$torrent}"""), null)
        assertEquals("the disk did not answer", details("""{"files":[],"unconfirmed":"the disk did not answer"}""").unconfirmed)
        assertNull(details("""{"files":[]}""").unconfirmed)
        assertNull(details("null").unconfirmed)
    }

    @Test
    fun `files that stayed are counted by their reasons`() {
        val k = Read.kept(JSONObject("""{"event":"files_kept","id":4,"name":"a.zip","folder":"/x","deleted":1,"kept":[{"path":"/x/a","reason":"replaced"},{"path":"/x/b","reason":"in_use"},{"path":"/x/c","reason":"replaced"}],"kept_total":7,"still_listed":true}"""))
        assertEquals(Kept(4, "a.zip", mapOf("replaced" to 2, "in_use" to 1), 7, listed = true), k)
    }
}

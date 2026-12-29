// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import com.voltget.android.R
import com.voltget.android.ui.fault
import com.voltget.android.ui.unix
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** The engine's `UpdateStatus` as the bridge's own test prints it (crates/voltget-android/tests/bridge.rs). */
class UpdateTest {
    private val available = """{"state":"available","configured":true,"current_version":"1.0.0","release":{"version":"1.0.1","published":"2026-12-29T00:00:00Z","notes":" Fixes. ","size":5000},"received":0,"total":5000,"fault":null,"security":false,"last_checked_unix":1798500000,"auto_check":true,"mode":"notify","dismissed":false,"waiting_for_idle":false,"just_updated":false,"manual":false,"notice":"available","seq":3}"""

    @Test fun `an update is read whole`() {
        val u = Update.read(JSONObject(available))
        assertEquals(Update.State.Available, u.state)
        assertEquals("1.0.1", u.version)
        assertEquals("Fixes.", u.notes)
        assertEquals(5000L, u.size)
        assertEquals("available", u.notice)
        assertNull(u.fault)
        assertTrue(!u.busy)
    }

    @Test fun `every state of the engine has its own here`() {
        for (s in listOf("idle", "checking", "up_to_date", "available", "downloading", "verifying", "ready", "installing", "failed"))
            assertEquals(s.replace("_", ""), Update.read(JSONObject("""{"state":"$s"}""")).state.name.lowercase())
    }

    @Test fun `without news nothing is made up`() {
        val u = Update.read(JSONObject("""{"state":"up_to_date","release":null,"total":null,"last_checked_unix":null}"""))
        assertNull(u.version)
        assertNull(u.total)
        assertNull(u.lastChecked)
        assertEquals(Update.NOTIFY, u.mode)
    }

    @Test fun `a broken signature is not told as a network fault`() {
        assertEquals(R.string.update_rejected_text, fault("signature_invalid"))
        assertEquals(R.string.update_rejected_text, fault("hash_mismatch"))
        assertNotEquals(fault("offline"), fault("signature_invalid"))
        assertEquals(R.string.update_fault_generic, fault("something_new"))
    }

    @Test fun `the day of release is read with and without its time`() {
        assertEquals(1798502400L, unix("2026-12-29T00:00:00Z"))
        assertEquals(1798545600L, unix("2026-12-29"))
        assertNull(unix("soon"))
    }
}

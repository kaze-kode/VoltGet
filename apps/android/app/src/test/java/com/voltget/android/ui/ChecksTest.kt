// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import com.voltget.android.core.Details
import com.voltget.android.core.Read
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/** What is said of a file's contents is what the engine recorded, and no more. */
class ChecksTest {
    private val sum = "ab".repeat(32)
    private fun details(vararg more: String, summary: String = ""): Details =
        Read.details(JSONObject((listOf(""""summary":{"id":1,"state":"completed"$summary}""") + more).joinToString(",", "{", "}")), null)
    private fun record(algorithm: String, trust: String?, verified: Boolean?) =
        """"checksum":{"spec":{"algorithm":"$algorithm","value":"$sum"${trust?.let { ""","trust":"$it"""" }.orEmpty()}}${verified?.let { ""","verified":$it""" }.orEmpty()}}"""
    private fun state(state: String) = """"consistency":{"state":"$state"}"""

    @Test
    fun `a checksum is the person's own only where the engine says so`() {
        assertEquals(Sum(Giver.You, "SHA-256", sum, true), sumOf(details(record("sha256", "user", true))))
        assertEquals(Sum(Giver.Site, "SHA-256", sum, true), sumOf(details(record("sha256", "same_source", true))))
        assertEquals("who gave it is not recorded", Giver.Unknown, sumOf(details(record("sha256", null, true)))?.giver)
        assertEquals("nobody can type one of these", Sum(Giver.Unknown, "SHA-512", sum, true), sumOf(details(record("sha512", "user", true))))
        assertEquals("MD5", sumOf(details(record("md5", "same_source", null)))?.algorithm)
        assertNull(sumOf(details(state("digest_verified"))))
    }

    @Test
    fun `a match is never made out of something else`() {
        // A digest the server sent matched; the person's own was not compared, by the record.
        assertNull(sumOf(details(record("sha256", "user", null), state("digest_verified")))?.matched)
        assertEquals(false, sumOf(details(record("sha256", "user", false)))?.matched)
    }

    @Test
    fun `the server's own digest is said to be the server's`() {
        assertEquals(Proof.ServerSum, proofOf(details(state("digest_verified"))))
        assertEquals(Proof.Checksum, proofOf(details(record("sha256", "user", true), state("digest_verified"))))
    }

    @Test
    fun `what was not compared is not called compared`() {
        assertEquals(Proof.OnePiece, proofOf(details(state("one_response"))))
        assertEquals(Proof.Unproven, proofOf(details(state("unverified"))))
        assertEquals("a state of a later engine", Proof.Unproven, proofOf(details(state("blessed"))))
        assertEquals("a record from before there were such states", Proof.Unrecorded, proofOf(details()))
        assertEquals(Proof.Unrecorded, proofOf(details(record("sha256", "user", null))))
    }

    @Test
    fun `nothing is said where there is nothing to say`() {
        assertNull("its checksum says it", proofOf(details(record("sha256", "user", true))))
        assertNull("a torrent has checks of its own", proofOf(details(summary = ""","torrent":{"phase":"complete"}""")))
    }
}

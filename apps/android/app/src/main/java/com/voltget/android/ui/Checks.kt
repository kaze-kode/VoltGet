// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import com.voltget.android.core.Details

/** Who named the checksum a file is held to. */
internal enum class Giver { You, Site, Unknown }

/** A checksum a download is held to. [matched]: whether the finished file has it; `null`: no comparison is recorded. */
internal data class Sum(val giver: Giver, val algorithm: String, val value: String, val matched: Boolean?)

/** What the contents of a finished file were held to while they came. Only what the engine recorded; never a guess. */
internal enum class Proof {
    /** A checksum of the whole file: the one of the record ([Sum]). */
    Checksum,

    /** One the server sent with the file. */
    ServerSum,

    /** Every part was of the same version, by the server's own tag. */
    Version,

    /** Nothing tells versions apart; what was compared was the same. */
    Samples,

    /** It came in one response, which has nothing to be compared with. */
    OnePiece,

    /** The comparison could not be made, or this version does not know what was recorded. */
    Unproven,

    /** Finished before such things were recorded. */
    Unrecorded,
}

/**
 * Said to be the person's own only where the engine says so and it is a SHA-256: the app has a field for no other, so
 * another kind was read in a list of files (a Metalink), even where the engine trusts that list like the person.
 */
internal fun sumOf(x: Details): Sum? = x.checksum?.let { c ->
    val giver = when {
        c.trust == "user" && c.algorithm == "sha256" -> Giver.You
        c.trust == "same_source" -> Giver.Site
        else -> Giver.Unknown
    }
    val name = when (c.algorithm) { "sha256" -> "SHA-256"; "sha512" -> "SHA-512"; else -> c.algorithm.uppercase() }
    Sum(giver, name, c.value, c.verified)
}

/** For a finished file. `null` where there is nothing to say: a torrent and a video have checks of their own kind. */
internal fun proofOf(x: Details): Proof? = when (x.consistency) {
    "digest_verified" -> if (x.checksum == null) Proof.ServerSum else Proof.Checksum
    "validator_consistent" -> Proof.Version
    "sample_consistent" -> Proof.Samples
    "one_response" -> Proof.OnePiece
    null -> Proof.Unrecorded.takeIf { x.download.torrent == null && !x.download.media && x.checksum?.verified != true }
    else -> Proof.Unproven
}

// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import android.content.Context
import com.voltget.android.R
import com.voltget.android.core.Engine
import com.voltget.android.core.EngineException
import com.voltget.android.core.Kept
import com.voltget.android.core.objects
import org.json.JSONObject

/** One address that was not added. [code] and [message] are the engine's; where it only names a reason, that is the code. */
internal data class Refused(val link: String, val code: String, val message: String = "")

/** What became of everything one press of Add asked for: each address for itself. */
internal data class Tally(val added: Int = 0, /** In the list before, or named twice. */ val known: Int = 0, val refused: List<Refused> = emptyList()) {
    val whole get() = known == 0 && refused.isEmpty()

    /** What another press has still to do. */
    val left get() = refused.joinToString("\n") { it.link }

    companion object {
        /** From the answer of `create_batch` (`BatchOutcome` in crates/voltget-app-api/src/batch.rs). */
        fun of(batch: JSONObject): Tally {
            var added = 0
            var known = 0
            val refused = ArrayList<Refused>()
            for (o in batch.optJSONArray("items").objects()) when (o.optString("outcome")) {
                "added" -> added++
                "already_added", "duplicate_line" -> known++
                "invalid" -> refused += Refused(o.optString("url"), o.optString("reason"))
                else -> refused += Refused(o.optString("url"), "failed", o.optString("message"))
            }
            return Tally(added, known, refused)
        }
    }
}

/** Adds [links] one after the other by [create]. One that is refused does not hold up those after it. */
internal suspend fun addEach(links: List<String>, create: suspend (String) -> Unit): Tally {
    val refused = ArrayList<Refused>()
    for ((n, link) in links.withIndex()) try {
        create(link)
    } catch (e: EngineException) {
        // An engine that was silent for minutes would be so for each of the others: they are not tried.
        val of = if (e.code == Engine.NO_ANSWER_YET) links.drop(n) else listOf(link)
        of.mapTo(refused) { Refused(it, e.code, e.message.orEmpty()) }
        if (of.size > 1) break
    }
    return Tally(links.size - refused.size, 0, refused)
}

/** Only where the field for it is shown: for one plain link. Then a wrong one is not let through, and a good one is used. */
internal class Checksum256(typed: String, applies: Boolean) {
    /** As the engine takes it, or `null`: there is none to hold the file to. */
    val value: String? = typed.trim().lowercase().takeIf { applies && it.isNotEmpty() }
    val good = value == null || value.matches(HEX)

    private companion object { val HEX = Regex("[0-9a-f]{64}") }
}

internal fun Context.refusal(r: Refused): String = when (r.code) {
    "too_many", "pattern_too_large" -> getString(R.string.add_too_many, MOST)
    "bad_pattern" -> getString(R.string.add_pattern_bad)
    "not_a_url", "unsupported_scheme", "contains_credentials", "too_long" -> getString(R.string.add_not_link)
    else -> refusal(EngineException(r.code, r.message))
}

/** How many were added, how many were there already, and how many were not taken and why; the reason alone where one was asked for. */
internal fun Context.said(t: Tally): String {
    val why = t.refused.firstOrNull()?.let { refusal(it) }
    if (why != null && t.refused.size == 1 && t.added + t.known == 0) return why
    return listOfNotNull(
        t.added.takeIf { it > 0 }?.let { resources.getQuantityString(R.plurals.share_added_count, it, it) },
        t.known.takeIf { it > 0 }?.let { resources.getQuantityString(R.plurals.share_known, it, it) },
        why?.let { resources.getQuantityString(R.plurals.add_refused, t.refused.size, t.refused.size, it) },
    ).joinToString(" · ")
}

/** The engine's own bound for one batch (`MAX_ITEMS` in batch.rs). */
private const val MOST = 1000

/** Why files were left where they are, as a person needs it: several of the engine's reasons say the same to them. */
internal enum class Stays(val text: Int) {
    Stuck(R.string.kept_stuck),
    Changed(R.string.kept_changed),
    Uncertain(R.string.kept_uncertain),
    Yours(R.string.kept_yours),
}

/** [files] stay, for [why] (the main reasons, at most two); [folder]: one stays for what else is in it; [listed]: see [Kept]. */
internal data class Staying(val files: Int, val why: List<Stays>, val folder: Boolean, val listed: Boolean)

/** Of one removal or of several at once. */
internal fun staying(all: Collection<Kept>): Staying {
    val counts = HashMap<Stays, Int>()
    var folders = 0
    for (k in all) for ((reason, n) in k.reasons) when (reason) {
        "other_files" -> folders += n
        "in_use", "failed" -> counts.merge(Stays.Stuck, n, Int::plus)
        "replaced" -> counts.merge(Stays.Changed, n, Int::plus)
        "your_own" -> counts.merge(Stays.Yours, n, Int::plus)
        // Also a reason this version does not know: it was left because nothing shows that it is the download's.
        else -> counts.merge(Stays.Uncertain, n, Int::plus)
    }
    val listed = all.any { it.listed }
    // What keeps a download in the list is said first: only that is something to act on.
    val why = counts.keys.sortedWith(compareByDescending<Stays> { listed && it == Stays.Stuck }.thenByDescending { counts.getValue(it) }.thenBy { it }).take(2)
    return Staying(all.sumOf { it.total } - folders, why, folders > 0, listed)
}

internal fun Context.said(s: Staying): String = listOfNotNull(
    s.files.takeIf { it > 0 }?.let { n -> resources.getQuantityString(R.plurals.files_kept, n, n, s.why.joinToString(" · ") { getString(it.text) }) },
    getString(R.string.kept_folder).takeIf { s.folder && s.files <= 0 },
    getString(R.string.kept_listed).takeIf { s.listed },
).joinToString(" ")

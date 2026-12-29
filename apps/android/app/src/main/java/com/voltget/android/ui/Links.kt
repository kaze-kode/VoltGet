// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

/** Finding addresses in what another app shared or the person pasted. */
object Links {
    private val address = Regex("""(?:https?|ftps?)://[^\s<>"']+|magnet:\?[^\s<>"']+""", RegexOption.IGNORE_CASE)

    private val range = Regex("""\[(\d+-\d+|[a-z]-[a-z]|[A-Z]-[A-Z])(:\d+)?]""")

    /** One address that stands for many: `https://site/photo[01-40].jpg`. The engine counts them out. */
    fun pattern(text: String): String? = text.trim().takeIf { t -> t.none(Char::isWhitespace) && address.matches(t) && !t.startsWith("magnet:", true) && range.containsMatchIn(t) }

    /** Every address in [text], each once, without the punctuation of the sentence around it. */
    fun find(text: String): List<String> = address.findAll(text.take(MAX)).map { trim(it.value) }.distinct().take(LIMIT).toList()

    private fun trim(link: String): String {
        var l = link
        while (l.isNotEmpty()) {
            val last = l.last()
            // A closing bracket belongs to the link only if it was opened in it (Wikipedia's addresses do).
            val open = when (last) { ')' -> '('; ']' -> '['; '}' -> '{'; else -> null }
            if (last in ".,;:!?،؛؟»”’" || (open != null && l.count { it == open } < l.count { it == last })) l = l.dropLast(1) else break
        }
        return l
    }

    private const val MAX = 200_000
    private const val LIMIT = 500
}

// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import android.content.Context
import android.icu.math.BigDecimal
import android.icu.text.MeasureFormat
import android.icu.text.NumberFormat
import android.icu.text.RelativeDateTimeFormatter
import android.icu.util.Calendar
import android.icu.util.GregorianCalendar
import android.icu.util.Measure
import android.icu.util.MeasureUnit
import android.text.BidiFormatter
import android.text.TextUtils
import android.text.format.DateUtils
import android.text.format.Formatter
import android.view.View
import com.voltget.android.R
import com.voltget.android.core.Download
import com.voltget.android.core.Failure
import com.voltget.android.core.Rule
import com.voltget.android.core.State
import com.voltget.android.work.Power
import java.util.Locale

/** Numbers and sentences in the person's language. */
object Format {
    /** [locale]'s number formatters. Making them is most of the work of writing a size, and the list writes many, twice a second. */
    private class Sizes(val locale: Locale) {
        private val rtl = TextUtils.getLayoutDirectionFromLocale(locale) == View.LAYOUT_DIRECTION_RTL

        /** In Arabic sizes and speeds keep their Latin figures and units, left to right: "13.8 MB/s" (round 2.1, r21-13). */
        val latin = locale.language == "ar"
        private val by = if (latin) Locale.ENGLISH else locale
        private val units = (0..2).map { digits ->
            MeasureFormat.getInstance(by, MeasureFormat.FormatWidth.SHORT, NumberFormat.getInstance(by).apply {
                minimumFractionDigits = digits
                maximumFractionDigits = digits
                isGroupingUsed = false
                // As Android's own formatter rounds.
                setRoundingMode(BigDecimal.ROUND_HALF_UP)
            })
        }

        /**
         * In Persian isolated as well as wrapped. After Persian letters Android sets the first figure of a size that is
         * only wrapped behind its unit: "8.39 MB" was read as ",39 MB8" (FormatTest.aSizeInASentenceKeepsItsOrder).
         */
        fun write(value: Double, digits: Int, unit: MeasureUnit, after: String = ""): String =
            (units[digits].format(Measure(value, unit)) + after).let { if (latin) ltr(it) else if (rtl) "\u2066${BidiFormatter.getInstance(locale).unicodeWrap(it)}\u2069" else it }
    }

    private var sizes: Sizes? = null

    @Synchronized
    private fun sizesOf(locale: Locale) = sizes?.takeIf { it.locale == locale } ?: Sizes(locale).also { sizes = it }
    private val steps = listOf(MeasureUnit.KILOBYTE, MeasureUnit.MEGABYTE, MeasureUnit.GIGABYTE, MeasureUnit.TERABYTE)

    /** What `Formatter.formatShortFileSize` writes, for a fraction of its work. */
    @Synchronized
    fun size(context: Context, bytes: Long): String = size(context, bytes, "")

    private fun size(context: Context, bytes: Long, after: String): String {
        val locale = context.resources.configuration.locales[0]
        if (bytes <= 900) return if (locale.language == "ar") ltr("$bytes B$after") else Formatter.formatShortFileSize(context, bytes)
        // In a float, as Android: otherwise some sizes round the other way.
        var value = bytes / 1000f
        var step = 0
        while (value > 900 && step < steps.lastIndex) { value /= 1000; step++ }
        val s = sizesOf(locale)
        // Three significant figures (owner, round 2.1 Q4): 2.10 MB, 13.8 MB, 512 KB. The bounds are where rounding
        // carries into a fourth figure: 9.996 is 10.0, not 10.00.
        return s.write(value.toDouble(), if (value < 9.995f) 2 else if (value < 99.95f) 1 else 0, steps[step], after)
    }

    /** A speed with two decimals, for Properties: "13.84 MB/s" (round 2.1, Q4). */
    fun exactRate(context: Context, bps: Long): String {
        if (bps <= 900) return rate(context, bps)
        var value = bps / 1000.0
        var step = 0
        while (value > 900 && step < steps.lastIndex) { value /= 1000; step++ }
        val locale = context.resources.configuration.locales[0]
        val s = sizesOf(locale)
        return if (s.latin) s.write(value, 2, steps[step], "/s") else context.getString(R.string.rate, s.write(value, 2, steps[step]))
    }

    /** The unit of the table's speed column, "MB/s". */
    fun megaUnit(context: Context): String = splitFigure(rate(context, 5_000_000)).second

    /** A speed for that column: always in megabytes, three significant figures. */
    fun mega(context: Context, bps: Long): String {
        val value = bps / 1e6
        val digits = if (value < 9.995) 2 else if (value < 99.95) 1 else 0
        val locale = context.resources.configuration.locales[0]
        return NumberFormat.getInstance(if (locale.language == "ar") Locale.ENGLISH else locale).apply { minimumFractionDigits = digits; maximumFractionDigits = digits }.format(value)
    }

    /** "2 444 214 272 of 5 800 000 000 bytes". */
    fun bytesOf(context: Context, done: Long, total: Long): String =
        context.getString(R.string.size_of, java.text.NumberFormat.getIntegerInstance(context.resources.configuration.locales[0]).format(done), bytes(context, total))

    fun percent(context: Context, fraction: Float): String =
        java.text.NumberFormat.getPercentInstance(context.resources.configuration.locales[0]).apply { roundingMode = java.math.RoundingMode.DOWN }.format(fraction.toDouble())

    /** Time left as a clock, for a narrow figure: "4:12", "1:04:09". */
    fun clock(context: Context, secs: Long): String {
        val locale = context.resources.configuration.locales[0]
        return if (secs < 3_600) String.format(locale, "%d:%02d", secs / 60, secs % 60) else String.format(locale, "%d:%02d:%02d", secs / 3_600, secs % 3_600 / 60, secs % 60)
    }

    fun rate(context: Context, bps: Long): String =
        if (context.resources.configuration.locales[0].language == "ar") size(context, bps, "/s") else context.getString(R.string.rate, size(context, bps))

    fun eta(context: Context, secs: Long): String = when {
        secs >= 86_400 -> context.getString(R.string.long_time)
        secs >= 3_600 -> context.getString(R.string.hours_minutes, secs / 3600, secs % 3600 / 60)
        secs >= 60 -> context.getString(R.string.minutes_seconds, secs / 60, secs % 60)
        else -> context.getString(R.string.seconds, secs)
    }

    /**
     * Every byte, grouped as the language groups figures: "345,678,901 bytes" (Properties, round 2.1 Q4). The plural
     * is chosen by the last nine figures, which is all any language's rule looks at, kept above a billion.
     */
    fun bytes(context: Context, n: Long): String {
        val grouped = java.text.NumberFormat.getIntegerInstance(context.resources.configuration.locales[0]).format(n)
        val q = if (n <= Int.MAX_VALUE) n.toInt() else (n % 1_000_000_000).toInt() + 1_000_000_000
        return context.resources.getQuantityString(R.plurals.bytes_exact, q, grouped)
    }

    /** In the digits the rest of the sentence uses. */
    fun count(context: Context, n: Int): String = String.format(context.resources.configuration.locales[0], "%d", n)

    /** The time of day of today, else the day with it. */
    fun clockOf(context: Context, unix: Long): String = moment(context, unix * 1000, !DateUtils.isToday(unix * 1000), true)

    fun date(context: Context, unix: Long): String = moment(context, unix * 1000, date = true, time = true)

    /** "today", "yesterday", or the day. */
    fun day(context: Context, unix: Long): String {
        val ms = unix * 1000
        val back = if (DateUtils.isToday(ms)) RelativeDateTimeFormatter.Direction.THIS else if (DateUtils.isToday(ms + DateUtils.DAY_IN_MILLIS)) RelativeDateTimeFormatter.Direction.LAST else null
        return if (back != null) RelativeDateTimeFormatter.getInstance(context.resources.configuration.locales[0]).format(back, RelativeDateTimeFormatter.AbsoluteUnit.DAY)
        else moment(context, ms, date = true, time = false)
    }

    /** In the figures of [context]. `DateUtils` writes in those of the whole app, which in Arabic are not the ones the rest of the sentence uses. */
    fun moment(context: Context, ms: Long, date: Boolean, time: Boolean): String {
        val locale = context.resources.configuration.locales[0]
        val at = GregorianCalendar(locale).apply { timeInMillis = ms }
        val skeleton = (if (!date) "" else if (at.get(Calendar.YEAR) == GregorianCalendar(locale).get(Calendar.YEAR)) "MMMd" else "yMMMd") +
            if (!time) "" else if (android.text.format.DateFormat.is24HourFormat(context)) "Hm" else "hm"
        return android.icu.text.DateFormat.getInstanceForSkeleton(GregorianCalendar(locale), skeleton, locale).format(at)
    }

    /** Left to right inside an Arabic sentence: a name, a path, an address. */
    fun ltr(text: String) = "\u2068$text\u2069"
}

/** The engine's code says which sentence; a code this version does not know falls back to its kind. */
fun Context.errorText(e: Failure): String = getString(
    when (e.code) {
        "http_forbidden" -> R.string.error_http_forbidden
        "http_not_found" -> R.string.error_http_not_found
        "http_gone" -> R.string.error_http_gone
        "http_server_error" -> R.string.error_http_server_error
        "http_throttled" -> R.string.error_http_throttled
        "dns_failed" -> R.string.error_dns_failed
        "tls_failed" -> R.string.error_tls_failed
        "proxy_auth_rejected" -> R.string.error_proxy_auth_rejected
        "proxy_failed" -> R.string.error_proxy_failed
        "insecure_redirect" -> R.string.error_insecure_redirect
        "blocked_destination" -> R.string.error_blocked_destination
        "torrent_invalid" -> R.string.error_torrent_invalid
        "torrent_unsafe_path" -> R.string.error_torrent_unsafe_path
        "torrent_no_peers" -> R.string.error_torrent_no_peers
        "torrent_engine_failed" -> R.string.error_torrent_engine_failed
        "torrent_already_added" -> R.string.error_torrent_already_added
        "media_drm_protected" -> R.string.error_media_drm_protected
        "media_manifest_invalid" -> R.string.error_media_manifest_invalid
        "media_not_a_stream" -> R.string.error_media_not_a_stream
        "media_choice_gone" -> R.string.error_media_choice_gone
        "source_sign_in_required" -> R.string.error_source_sign_in_required
        "source_needs_browser" -> R.string.error_source_needs_browser
        else -> when (e.kind) {
            "network" -> R.string.error_network
            "rejected" -> R.string.error_rejected
            "auth_required" -> R.string.error_auth_required
            "resource_changed" -> R.string.error_resource_changed
            "storage" -> R.string.error_storage
            "integrity" -> R.string.error_integrity
            "no_interface" -> R.string.error_no_interface
            "invalid_request" -> R.string.error_invalid_request
            "unsupported" -> R.string.error_unsupported
            else -> R.string.error_internal
        }
    },
)

fun Context.restText(rest: Power.Rest): String = getString(if (rest == Power.Rest.Low) R.string.rest_low else R.string.rest_charger)

fun Context.waitText(reason: String): String = if (reason == "offline" && Power.rest.value != Power.Rest.None) restText(Power.rest.value) else getString(
    when (reason) {
        "queue_full" -> R.string.wait_queue_full
        "queue_stopped" -> R.string.wait_queue_stopped
        "offline" -> R.string.wait_offline
        "global_limit" -> R.string.wait_global_limit
        "quota" -> R.string.wait_quota
        "excluded_route" -> R.string.wait_excluded_route
        "user" -> R.string.wait_user
        "retrying" -> R.string.wait_retrying
        "credentials" -> R.string.wait_credentials
        else -> R.string.wait_scheduled
    },
)

fun Context.stateText(d: Download): String = when {
    d.torrent != null && d.state.active && d.torrent.phase == "fetching_metadata" -> getString(R.string.torrent_fetching_metadata)
    d.torrent != null && d.state.active && d.torrent.phase == "checking" -> getString(R.string.torrent_checking)
    d.torrent != null && d.state.active && d.torrent.phase == "waiting_for_peers" -> getString(R.string.torrent_waiting_for_peers)
    d.torrent != null && d.torrent.phase == "seeding" -> getString(R.string.torrent_seeding)
    d.state == State.Downloading && d.retrying -> if (Power.rest.value != Power.Rest.None) restText(Power.rest.value) else getString(R.string.state_retrying)
    d.state == State.Failed && d.error != null -> errorText(d.error)
    d.state == State.Queued && d.waiting != null -> waitText(d.waiting)
    else -> getString(
        when (d.state) {
            State.Queued -> R.string.state_queued
            State.Probing -> R.string.state_probing
            State.Downloading -> R.string.state_downloading
            State.Paused -> R.string.state_paused
            State.Verifying -> R.string.state_verifying
            State.Completed -> R.string.state_completed
            State.Failed -> R.string.state_failed
            State.Cancelled -> R.string.state_cancelled
        },
    )
}

/** What a server says of an address that has run out, or that only its page may use. */
internal val EXPIRED = setOf("http_forbidden", "http_not_found", "http_gone", "http_rejected", "source_needs_browser", "source_sign_in_required")

/** A state in two or three words, where the sentence is said elsewhere. */
fun Context.shortState(d: Download): String = when {
    d.state == State.Failed && d.error != null -> getString(
        when {
            d.error.code in EXPIRED && d.torrent == null && !d.media -> R.string.link_dead
            d.error.kind == "auth_required" -> R.string.login_title
            else -> R.string.state_failed
        },
    )
    else -> stateText(d)
}

/** The same for a row of the list, which also knows when a stopped queue starts. */
fun Context.rowState(d: Download, rules: List<Rule>): String {
    if (d.hold != null) return getString(R.string.wait_user)
    if (d.state == State.Queued && (d.waiting == "queue_stopped" || d.waiting == "scheduled")) {
        val at = d.waitingUntilMs ?: rules.filter { it.enabled && it.queue == d.queue && it.action == "start_queue" }.mapNotNull { it.nextRun }.minOrNull()?.let { it * 1000 }
        if (at != null && at > System.currentTimeMillis()) {
            return getString(R.string.starts_at, Format.moment(this, at, at - System.currentTimeMillis() >= DateUtils.DAY_IN_MILLIS, true))
        }
    }
    return shortState(d)
}

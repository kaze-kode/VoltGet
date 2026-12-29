// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import org.json.JSONArray
import org.json.JSONObject

/*
 * The engine's own types (`voltget_app_api::dto`), read from its JSON. Only what the app shows is read; what it does not
 * know it ignores, as the contract asks.
 */

enum class State(val wire: String) {
    Queued("queued"),
    Probing("probing"),
    Downloading("downloading"),
    Paused("paused"),
    Verifying("verifying"),
    Completed("completed"),
    Failed("failed"),
    Cancelled("cancelled");

    val active get() = this == Probing || this == Downloading || this == Verifying
    val ended get() = this == Completed || this == Failed || this == Cancelled

    companion object {
        fun of(wire: String) = entries.firstOrNull { it.wire == wire } ?: Queued
    }
}

data class Failure(val kind: String, val code: String, val message: String, val retryable: Boolean)

data class Torrent(val phase: String, val uploaded: Long, val uploadBps: Long, val peers: Int, val known: Int)

/** A live stream being recorded, or recorded: how many parts of it are kept, and why it ended; `null`: it has not. */
data class Capture(val segments: Long, val end: String?)

data class Link(val id: Int, val name: String, val bytes: Long, val bps: Long)

data class Download(
    val id: Long,
    val url: String,
    val name: String,
    val path: String,
    val state: State,
    /** `null`: the server did not say. */
    val total: Long?,
    val done: Long,
    val bps: Long = 0,
    val etaSecs: Long? = null,
    val createdAt: Long = 0,
    val error: Failure? = null,
    val hold: String? = null,
    val retrying: Boolean = false,
    /** Why a wanted download has not started (`WaitReason`). */
    val waiting: String? = null,
    val waitingUntilMs: Long? = null,
    val category: String = "",
    val queue: Long = MAIN_QUEUE,
    val priority: String = "normal",
    val media: Boolean = false,
    val limitBps: Long? = null,
    val torrent: Torrent? = null,
    val capture: Capture? = null,
    val restartsOnResume: Boolean = false,
    val meteredAvailable: Boolean = false,
    val source: String? = null,
    /** Where the file is on disk, in slices: percent, plus 128 where a connection writes now. */
    val map: ByteArray? = null,
    val links: List<Link> = emptyList(),
    val connections: Int? = null,
    val segmentsDone: Long? = null,
    val segmentsTotal: Long? = null,
) {
    /** 0 to 1, or `null` when there is nothing honest to show. */
    val fraction: Float?
        get() = when {
            state == State.Completed -> 1f
            total != null && total > 0 -> (done.toDouble() / total).toFloat().coerceIn(0f, 1f)
            segmentsTotal != null && segmentsTotal > 0 -> ((segmentsDone ?: 0).toDouble() / segmentsTotal).toFloat().coerceIn(0f, 1f)
            else -> null
        }

    /** The person wants it and VoltGet is on it, or will be by itself. */
    val underWay get() = state.active || (state == State.Queued && waiting != null)

    /**
     * A live stream is being recorded, and something of it is kept: it can be stopped and kept (`stop_capture`). The
     * engine refuses that for anything else, and with nothing kept yet there would be no file.
     */
    val recording get() = state == State.Downloading && capture != null && capture.end == null && capture.segments > 0

    // `ByteArray` has no equality of its own, and a list that never compares equal redraws for nothing.
    override fun equals(other: Any?) = other is Download && same(other)
    private fun same(o: Download) = id == o.id && state == o.state && done == o.done && bps == o.bps && total == o.total &&
        etaSecs == o.etaSecs && name == o.name && path == o.path && error == o.error && hold == o.hold && retrying == o.retrying &&
        waiting == o.waiting && waitingUntilMs == o.waitingUntilMs && torrent == o.torrent && capture == o.capture && limitBps == o.limitBps &&
        links == o.links && connections == o.connections && map.contentEquals(o.map) && segmentsDone == o.segmentsDone && queue == o.queue && priority == o.priority &&
        segmentsTotal == o.segmentsTotal && url == o.url && source == o.source && category == o.category &&
        restartsOnResume == o.restartsOnResume && meteredAvailable == o.meteredAvailable
    override fun hashCode() = id.hashCode()
}

data class TorrentFile(val index: Int, val path: String, val length: Long, val done: Long, val selected: Boolean, val priority: String)

/** The queue that always exists. */
const val MAIN_QUEUE = 1L

data class Queue(val id: Long, val name: String, val maxActive: Int, val limitBps: Long?, val running: Boolean, val order: List<Long>)

/** Start or stop a queue at a time of day: on [days] (Monday first), or once on [date]. */
data class Rule(val id: Int, val queue: Long, val action: String, val days: List<Boolean>, val minute: Int, val enabled: Boolean, val date: String?, val nextRun: Long?)

/** How much may be downloaded in a period, and how much was. */
data class Quota(
    val id: Int, val scope: String, val period: String, val resetDay: Int?, val limit: Long, val warnPercent: Int?, val holds: Boolean,
    val used: Long, val resetsAt: Long, val exhausted: Boolean, val overridden: Boolean, val warning: Boolean,
)

data class Details(
    val download: Download,
    val contentType: String?,
    val rangeCapable: Boolean,
    val sha256: String?,
    val consistency: String?,
    val transferMillis: Long?,
    val transferBytes: Long?,
    val peakBps: Long?,
    val completedAt: Long?,
    val segmentationNote: String?,
    val files: List<TorrentFile>,
    /** What each network brought, also once nothing runs any more. */
    val links: List<Link> = emptyList(),
    /** The checksum the file is held to, whoever gave it. */
    val checksum: Checksum? = null,
    /** A torrent whose pieces all matched when it finished, and what could not be confirmed of it even so: the engine's words. */
    val unconfirmed: String? = null,
)

/**
 * As the engine keeps it. [trust] is `user` or `same_source` (published where the file comes from); `null`: it does not
 * say. [verified] is `null` where no comparison is recorded.
 */
data class Checksum(val algorithm: String, val value: String, val trust: String?, val verified: Boolean?)

/**
 * What stayed when a download was to be deleted with its files. [reasons]: how many for each of the engine's reasons, of
 * the first ones; [total] counts them all. [listed]: files of its own are among them, so the download stays in the list.
 */
data class Kept(val id: Long, val name: String, val reasons: Map<String, Int>, val total: Int, val listed: Boolean)

data class Adapter(val id: Int, val name: String, val description: String, val kind: String, val usable: Boolean, val metered: Boolean)

data class Proxy(val kind: String, val host: String, val port: Int, val username: String?, val hasPassword: Boolean) {
    companion object {
        /** Whether torrents go through a proxy of this kind. Past any other they connect directly, with the device's own address. */
        fun carriesTorrents(kind: String) = kind == "socks5"
    }
}

data class Settings(
    val limitBps: Long? = null,
    val uploadLimitBps: Long? = null,
    val downloadDir: String? = null,
    val maxActive: Int? = 3,
    val maxConnections: Int? = null,
    val excludeMetered: Boolean = false,
    val metered: String = "ask",
    val proxy: Proxy? = null,
    val categoryFolders: Boolean = false,
    val retry: Boolean = true,
    val singleConnection: Boolean = false,
    val http3: Boolean = false,
    val seeding: String = "stop",
)

data class Probe(val finalUrl: String, val name: String, val size: Long?, val type: String?, val resumable: Boolean)

/** What a call that failed says: a stable code, and the engine's own English for a detail line. */
class EngineException(val code: String, message: String) : Exception(hereSaid(message))

/** The engine's own sentences were written for a PC. */
internal fun hereSaid(message: String) = message.replace("this computer", "this device")

internal object Read {
    fun download(o: JSONObject) = Download(
        id = o.getLong("id"),
        url = o.optString("url"),
        name = o.optString("file_name"),
        path = o.optString("destination"),
        state = State.of(o.optString("state")),
        total = o.long("total_bytes"),
        done = o.optLong("downloaded_bytes"),
        bps = o.optLong("speed_bps"),
        etaSecs = o.long("eta_seconds"),
        createdAt = o.optLong("created_at_unix"),
        error = o.optJSONObject("error")?.let(::failure),
        hold = o.text("hold"),
        retrying = o.optBoolean("retrying"),
        waiting = o.text("waiting") ?: o.optJSONObject("retry")?.let { "retrying" },
        waitingUntilMs = o.long("waiting_until_unix_ms"),
        category = o.optString("category"),
        queue = o.optLong("queue_id", MAIN_QUEUE),
        priority = o.optString("priority", "normal"),
        media = !o.isNull("media"),
        limitBps = o.long("limit_bps"),
        torrent = o.optJSONObject("torrent")?.let(::torrent),
        capture = o.optJSONObject("capture")?.let(::capture),
        restartsOnResume = o.optBoolean("restarts_on_resume"),
        meteredAvailable = o.optBoolean("metered_available"),
        source = o.optJSONObject("source")?.text("label"),
        map = o.optJSONArray("range_map")?.let(::map),
    )

    /** A progress event, over what was known. */
    fun progress(d: Download, o: JSONObject): Download {
        val boost = o.optJSONObject("volt_boost")
        return d.copy(
            state = State.of(o.optString("state")),
            done = o.optLong("downloaded_bytes"),
            total = o.long("total_bytes") ?: d.total,
            bps = o.optLong("speed_bps"),
            etaSecs = o.long("eta_seconds"),
            retrying = o.optBoolean("retrying"),
            torrent = o.optJSONObject("torrent")?.let(::torrent) ?: d.torrent,
            capture = o.optJSONObject("capture")?.let(::capture) ?: d.capture,
            map = o.optJSONArray("range_map")?.let(::map) ?: d.map,
            links = o.optJSONArray("per_interface").objects().map(::link),
            connections = boost?.optInt("active_connections"),
            segmentsDone = o.optJSONObject("segments")?.optLong("done"),
            segmentsTotal = o.optJSONObject("segments")?.optLong("total"),
            waiting = null,
        )
    }

    private fun link(o: JSONObject) = Link(o.optInt("interface_id"), o.optString("interface_name"), o.optLong("bytes"), o.optLong("speed_bps"))

    fun failure(o: JSONObject) = Failure(o.optString("kind"), o.optString("code", "unspecified"), hereSaid(o.optString("message")), o.optBoolean("retryable"))

    private fun torrent(o: JSONObject) =
        Torrent(o.optString("phase"), o.optLong("uploaded_bytes"), o.optLong("upload_bps"), o.optInt("peers_connected"), o.optInt("peers_known"))

    private fun capture(o: JSONObject) = Capture(o.optLong("segments"), o.text("end"))

    private fun map(a: JSONArray) = ByteArray(a.length()) { a.getInt(it).toByte() }

    fun details(o: JSONObject, live: Download?): Details {
        val d = download(o.getJSONObject("summary"))
        return Details(
            download = if (live != null && live.state == d.state) d.copy(links = live.links, connections = live.connections, map = d.map ?: live.map) else d,
            contentType = o.text("content_type"),
            rangeCapable = o.optBoolean("range_capable"),
            sha256 = o.text("sha256"),
            consistency = o.optJSONObject("consistency")?.text("state"),
            transferMillis = o.long("transfer_millis"),
            transferBytes = o.long("transfer_bytes"),
            peakBps = o.long("peak_bps"),
            completedAt = o.long("completed_at_unix"),
            segmentationNote = o.text("segmentation_note"),
            files = o.optJSONObject("torrent")?.optJSONArray("files").objects().mapIndexed { i, f ->
                TorrentFile(f.optInt("index", i), f.optString("path"), f.optLong("length"), f.optLong("downloaded_bytes"), f.optBoolean("selected", true), f.optString("priority", "normal"))
            },
            links = o.optJSONArray("per_interface").objects().map(::link),
            checksum = o.optJSONObject("checksum")?.let { c ->
                val spec = c.optJSONObject("spec")
                val value = spec?.text("value")
                if (value == null) null else Checksum(spec.optString("algorithm"), value, spec.text("trust"), if (c.isNull("verified")) null else c.optBoolean("verified"))
            },
            unconfirmed = o.optJSONObject("torrent")?.text("unconfirmed"),
        )
    }

    fun kept(o: JSONObject): Kept {
        val reasons = o.optJSONArray("kept").objects().groupingBy { it.optString("reason") }.eachCount()
        return Kept(o.getLong("id"), o.optString("name"), reasons, o.optInt("kept_total", reasons.values.sum()), o.optBoolean("still_listed"))
    }

    fun settings(o: JSONObject) = Settings(
        limitBps = o.long("global_limit_bps"),
        uploadLimitBps = o.long("global_upload_limit_bps"),
        downloadDir = o.text("download_dir"),
        maxActive = o.long("max_active_downloads")?.toInt(),
        maxConnections = o.long("max_connections_per_download")?.toInt(),
        excludeMetered = o.optJSONObject("default_interfaces")?.optBoolean("exclude_metered") ?: false,
        metered = o.optString("metered_networks", "ask"),
        proxy = o.optJSONObject("proxy")?.let { Proxy(it.optString("kind"), it.optString("host"), it.optInt("port"), it.text("username"), it.optBoolean("has_password")) },
        categoryFolders = o.optBoolean("category_folders"),
        retry = o.optJSONObject("retry")?.optBoolean("enabled") ?: true,
        singleConnection = o.optString("acceleration") == "single_connection",
        http3 = o.optBoolean("http3"),
        seeding = o.optJSONObject("seeding")?.optString("mode") ?: "stop",
    )

    fun queue(o: JSONObject) = Queue(
        o.getLong("id"), o.optString("name"), o.optInt("max_active", 3), o.long("limit_bps"), o.optBoolean("running", true),
        o.optJSONArray("order").let { a -> if (a == null) emptyList() else List(a.length()) { a.getLong(it) } },
    )

    fun rule(o: JSONObject) = Rule(
        o.getInt("id"), o.optLong("queue", MAIN_QUEUE), o.optString("action"), o.optJSONArray("days").let { a -> List(7) { a != null && a.optBoolean(it) } },
        o.optInt("minute"), o.optBoolean("enabled"), o.text("date"), o.long("next_run_unix"),
    )

    fun quota(o: JSONObject): Quota {
        val q = o.getJSONObject("quota")
        val period = q.optJSONObject("period")
        return Quota(
            q.getInt("id"), q.optJSONObject("scope")?.optString("kind").orEmpty(), period?.optString("kind").orEmpty(), period?.long("reset_day")?.toInt(),
            q.optLong("limit_bytes"), q.long("warn_percent")?.toInt(), q.optString("action") != "warn" && q.optBoolean("enabled", true),
            o.optLong("used_bytes"), o.optLong("resets_at_unix"), o.optBoolean("exhausted"), o.optBoolean("overridden"), o.optBoolean("warning"),
        )
    }

    fun adapter(o: JSONObject) = Adapter(
        o.optInt("id"), o.optString("name"), o.optString("description"), o.optString("kind"), o.optBoolean("usable"), o.optString("metered") == "likely_metered",
    )

    fun probe(o: JSONObject) = Probe(o.optString("final_url"), o.optString("file_name"), o.long("size"), o.text("content_type"), o.optBoolean("range_capable"))
}

internal fun JSONObject.long(name: String): Long? = if (isNull(name)) null else optLong(name)
internal fun JSONObject.text(name: String): String? = if (isNull(name)) null else (opt(name) as? String)?.takeIf { it.isNotEmpty() }
internal fun JSONArray?.objects(): List<JSONObject> = if (this == null) emptyList() else (0 until length()).mapNotNull(::optJSONObject)

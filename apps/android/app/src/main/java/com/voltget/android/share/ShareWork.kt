// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.share

import android.content.Context
import android.util.Log
import com.voltget.android.R
import com.voltget.android.core.Engine
import com.voltget.android.core.EngineException
import com.voltget.android.core.MAIN_QUEUE
import com.voltget.android.core.State
import com.voltget.android.core.Storage
import com.voltget.android.work.Notifications
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.sync.withPermit
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONArray
import org.json.JSONObject

/**
 * A share accepted without a window ("Add to queue", "Download now"), handed to the engine. Kept in [Inbox] until the
 * engine has it, so that whoever comes first takes it up: the window that took the share, [ShareJob] after the process
 * died or the phone restarted, or the next start of VoltGet. One at a time, and every step can be done twice without
 * harm: an address the engine already has counts as a duplicate the second time.
 */
object ShareWork {
    sealed interface Outcome {
        val item: Inbox.Item

        /** In the list. [waiting]: why the first of them does not run yet, the engine's `WaitReason`. */
        data class Added(override val item: Inbox.Item, val ids: List<Long>, val duplicates: Int, val failed: String?, val waiting: String?) : Outcome

        /** Web pages, kept for the person; what else came with them was added ([added]). */
        data class Pages(override val item: Inbox.Item, val added: Added?) : Outcome

        /** For the add sheet, with the reason ([Inbox.Item.reason]). */
        data class Ask(override val item: Inbox.Item) : Outcome

        /** No network to ask the server with: kept as it is, and taken up by [ShareJob] once there is one. */
        data class Later(override val item: Inbox.Item) : Outcome
    }

    /** VoltGet's own window is in front: what a share became is said there, not in a notification. */
    @Volatile
    var front = false

    private val _said = MutableSharedFlow<Outcome>(extraBufferCapacity = 8)

    /** For the window in front. */
    val said: SharedFlow<Outcome> = _said.asSharedFlow()

    private val one = Mutex()

    /**
     * The engine's refusal in the person's words. Given by [com.voltget.android.App] (today the add sheet's wording), so
     * that this package depends on no screen: a new look brings its own wording without touching the routing.
     */
    @Volatile
    var explain: (Context, EngineException) -> String = { _, e -> e.message.orEmpty() }

    /** Every share still waiting for the engine. Each is done once; one that cannot be done now stays for the next time. */
    suspend fun takeUp(context: Context) {
        for (item in Inbox.all(context).filter { it.state == Inbox.NEW }) run(context, item.id)?.let { tell(context, it) }
    }

    /** Take up shares left by a process that ended, once the engine is there. */
    fun takeUpLater(context: Context) {
        val app = context.applicationContext
        if (Inbox.all(app).none { it.state == Inbox.NEW }) return
        Engine.scope.launch { runCatching { takeUp(app) }.onFailure { Log.w(TAG, "Shares were not taken up", it) } }
    }

    /** `null`: done already, by someone else. */
    suspend fun run(context: Context, id: String): Outcome? = one.withLock {
        val item = Inbox.get(context, id)?.takeIf { it.state == Inbox.NEW } ?: return@withLock null
        Log.i(TAG, "Taking up $item")
        Engine.ready()
        if (Engine.status.value is Engine.Status.Broken) return@withLock null
        // Android 8 to 10: the Download folder needs a permission that only a window can ask for.
        if (Storage.missingPermissions(context).isNotEmpty()) return@withLock ask(context, item, context.getString(R.string.share_reason_storage))

        val split = try {
            fresh(item.links)
        } catch (e: EngineException) {
            return@withLock ask(context, item, explain(context, e))
        }
        val web = Rules.toProbe(split.fresh) ?: return@withLock ask(context, item, context.resources.getQuantityString(R.plurals.share_reason_many, split.fresh.size, split.fresh.size))
        // Offline, the server cannot say what an address is; nothing is decided without it, and nothing is lost.
        if (web.isNotEmpty() && Engine.adapters.value.none { it.usable && it.kind != "loopback" }) return@withLock Outcome.Later(item).also { Log.i(TAG, "${item.id}: kept until there is a network") }
        val answers = probe(web)
        // The person's network rules allow no network now (Wi-Fi only, on mobile data): kept until they do.
        val failures = answers.values.mapNotNull { it.exceptionOrNull() }
        if (failures.isNotEmpty() && failures.all { (it as? EngineException)?.message?.contains("no usable network adapter") == true }) {
            Log.i(TAG, "${item.id}: kept until a network the rules allow")
            return@withLock Outcome.Later(item.copy(reason = explain(context, failures.first() as EngineException)))
        }
        answers.entries.firstOrNull { it.value.isFailure }?.let { (_, failed) ->
            val why = (failed.exceptionOrNull() as? EngineException)?.let { explain(context, it) } ?: context.getString(R.string.share_reason_no_answer)
            return@withLock ask(context, item, context.getString(R.string.share_reason_probe, why))
        }
        val pages = web.filter { Rules.judge(answers.getValue(it).getOrThrow()) == Rules.Judged.Page }
        val files = split.fresh - pages.toSet()

        val ids = ArrayList<Long>()
        var failed: String? = null
        for (link in files) {
            val name = answers[link]?.getOrNull()?.let { Rules.goodName(it.optString("file_name")) }
            try {
                ids += create(request(link, name, item.start, key(item, "l", item.links.indexOf(link))))
            } catch (e: EngineException) {
                failed = explain(context, e)
            }
        }
        for ((n, path) in item.torrents.withIndex()) {
            try {
                ids += create(request("", null, item.start, key(item, "t", n)), path)
            } catch (e: EngineException) {
                failed = explain(context, e)
            }
        }
        val added = Outcome.Added(item, ids, split.duplicates, failed, waiting(ids, item.start))
        Log.i(TAG, "${item.id}: added ${ids.size}, already there ${split.duplicates}, web pages ${pages.size}, refused ${if (failed == null) 0 else 1}, start ${item.start}, waits ${added.waiting}")
        if (pages.isEmpty()) {
            Inbox.remove(context, item)
            added
        } else {
            val left = item.copy(links = pages, torrents = emptyList(), state = Inbox.PAGES)
            Inbox.put(context, left)
            Outcome.Pages(left, added.takeIf { ids.isNotEmpty() || split.duplicates > 0 || failed != null })
        }
    }

    /** The addresses not in the list yet, by the engine's own rule. */
    private suspend fun fresh(links: List<String>): Rules.Split {
        val text = Rules.batchText(links)
        val preview = if (text.isEmpty()) null else Engine.call("preview_batch", "text" to text, "patterns" to false) as? JSONObject
        val known = links.filter { Rules.kind(it) == Rules.Kind.Magnet && Engine.call("find_existing", "url" to it) != null }.toSet()
        return Rules.split(links, preview, known)
    }

    /** At most [Rules.PROBES_AT_ONCE] at a time, each for [Rules.PROBE_MS], all for [Rules.PROBE_ALL_MS]. */
    private suspend fun probe(links: List<String>): Map<String, Result<JSONObject>> {
        if (links.isEmpty()) return emptyMap()
        val gate = Semaphore(Rules.PROBES_AT_ONCE)
        val answers = withTimeoutOrNull(Rules.PROBE_ALL_MS) {
            coroutineScope {
                links.map { link ->
                    async {
                        link to gate.withPermit {
                            val answer = try {
                                withTimeoutOrNull(Rules.PROBE_MS) { Result.success(Engine.call("probe", "url" to link, "context" to JSONObject(), "source" to SOURCE()) as JSONObject) }
                            } catch (e: CancellationException) {
                                throw e
                            } catch (e: Exception) {
                                Result.failure(e)
                            }
                            answer ?: Result.failure<JSONObject>(NoAnswer()).also { runCatching { Engine.call("release_probe", "url" to link) } }
                        }
                    }
                }.awaitAll().toMap()
            }
        }
        if (answers == null) links.forEach { runCatching { Engine.call("release_probe", "url" to it) } }
        return answers ?: links.associateWith { Result.failure(NoAnswer()) }
    }

    private class NoAnswer : Exception("no answer in time")

    /** Who chose the address: another app, which is trusted as a web page is. */
    @Suppress("FunctionName")
    private fun SOURCE() = JSONObject().put("kind", "clipboard").put("browser", JSONObject.NULL).put("private", false)

    /**
     * The same share, taken up again after the process ended between `create` and [Inbox.remove], must not add a second
     * download: the engine returns the one it made for this key and creates nothing (`idempotency_key`).
     */
    private fun key(item: Inbox.Item, what: String, n: Int) = "share:${item.id}:$what$n"

    private fun request(url: String, name: String?, start: Boolean, key: String): JSONObject = JSONObject()
        .put("url", url)
        .put("idempotency_key", key)
        .put("destination_dir", "")
        .putOpt("file_name", name)
        .put("policy", JSONObject().put("limit_bps", JSONObject.NULL).put("interfaces", JSONObject().put("allowed", JSONArray()).put("exclude_metered", false)).put("strict_resume", JSONObject.NULL))
        .put("start_immediately", start)
        .put("queue", MAIN_QUEUE)
        .put("source", SOURCE())

    /**
     * Not `byUser`: the person chose "Download now" once, in the settings, not for this address; the engine's own rules
     * (network, schedule, allowance, the person's rules) decide whether it starts now, and say why not.
     */
    private suspend fun create(request: JSONObject, torrent: String? = null): Long =
        (Engine.call("create", "request" to request, "torrentPath" to torrent, "byUser" to false) as Number).toLong()

    /** Why the first one that should run does not, once the engine has said. */
    private suspend fun waiting(ids: List<Long>, start: Boolean): String? {
        if (!start || ids.isEmpty()) return null
        val d = withTimeoutOrNull(2_000) { Engine.downloads.map { all -> ids.mapNotNull { all[it] } }.first { it.size == ids.size && it.none { d -> d.state == State.Queued && d.waiting == null } } }
            ?: ids.mapNotNull { Engine.downloads.value[it] }
        return d.firstOrNull { it.state == State.Queued && it.waiting != null }?.waiting
    }

    private fun ask(context: Context, item: Inbox.Item, reason: String): Outcome {
        val left = item.copy(state = Inbox.ASK, reason = reason)
        Inbox.put(context, left)
        Log.i(TAG, "${item.id}: to the add sheet")
        return Outcome.Ask(left)
    }

    /** Said in the window in front, or in a notification. */
    fun tell(context: Context, outcome: Outcome) {
        // Only while the window listens: a flow nobody reads would take it and say nothing.
        if (front && _said.subscriptionCount.value > 0 && _said.tryEmit(outcome)) return
        Notifications.shared(context, outcome)
    }

    // ── what the person decides afterwards ──────────────────────────────────────────────────────────────────────────

    /** The web pages of a share, downloaded after all. */
    suspend fun anyway(context: Context, id: String) {
        // Kept until the engine has them; a second "anyway" (window and notification) finds the same keys.
        val item = Inbox.get(context, id)?.takeIf { it.state == Inbox.PAGES } ?: return
        Notifications.cancelShared(context, id)
        Engine.ready()
        val ids = ArrayList<Long>()
        var failed: String? = null
        var known = 0
        for ((n, link) in item.links.withIndex()) {
            try {
                if (Engine.call("find_existing", "url" to link) != null) known++ else ids += create(request(link, null, item.start, key(item, "p", n)))
            } catch (e: EngineException) {
                failed = explain(context, e)
            }
        }
        one.withLock { Inbox.get(context, id)?.let { Inbox.remove(context, it) } }
        Log.i(TAG, "$id: web pages downloaded anyway ${ids.size}, already there $known")
        tell(context, Outcome.Added(item, ids, known, failed, waiting(ids, item.start)))
    }

    /** Taken out of the waiting shares: opened in the browser, given to the add sheet, or let go. */
    fun drop(context: Context, id: String) {
        Inbox.get(context, id)?.let { Inbox.remove(context, it) }
        Notifications.cancelShared(context, id)
    }

    /**
     * Undo of an addition: only the downloads this share created ([ids], from `create`), and only while unfinished.
     * Never `deleteFile`: the engine then discards nothing but its own partial data of an unfinished download, and
     * keeps every finished file and a torrent's content (which may be files that were in its folder before). One that
     * finished in the meantime stays in the list; one already gone is skipped.
     */
    suspend fun undo(ids: LongArray) {
        Engine.ready()
        for (id in ids) {
            val d = Engine.downloads.value[id] ?: continue
            if (d.state == State.Completed) continue
            runCatching { Engine.call("remove", "id" to id, "deleteFile" to false) }.onFailure { Log.w(TAG, "Undo of $id", it) }
        }
        Log.i(TAG, "Undo: ${ids.size} asked")
    }

    private const val TAG = "VoltGet-Share"
}

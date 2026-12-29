// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import android.content.Context
import android.os.Build
import android.util.Log
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asSharedFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONArray
import org.json.JSONObject
import org.json.JSONTokener
import java.io.File
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicLong

/**
 * VoltGet's engine as the app sees it: the list, and calls that answer.
 *
 * The engine is the authority. The list here is a copy kept up by its events, read again whole whenever there is doubt.
 * One engine per process, started by whichever needs it first: the window, or the job that carries on with downloads
 * while there is no window.
 */
object Engine {
    sealed interface Status {
        data object Starting : Status
        data object Ready : Status
        data class Broken(val message: String) : Status
    }

    sealed interface Notice {
        data class Completed(val id: Long, val path: String) : Notice
        data class Failed(val id: Long, val error: Failure) : Notice

        /** The data allowance: nearly used up, or used up. */
        data class Allowance(val used: Long, val limit: Long, val reached: Boolean) : Notice

        /** A download's files were to be deleted, and some were left where they are. */
        data class FilesKept(val kept: Kept) : Notice
    }

    val scope = CoroutineScope(SupervisorJob() + Dispatchers.Default)

    private val _status = MutableStateFlow<Status>(Status.Starting)
    private val _downloads = MutableStateFlow<Map<Long, Download>>(emptyMap())
    private val _settings = MutableStateFlow(Settings())
    private val _adapters = MutableStateFlow<List<Adapter>>(emptyList())
    private val _queues = MutableStateFlow<List<Queue>>(emptyList())
    private val _schedule = MutableStateFlow<List<Rule>>(emptyList())
    private val _defaultDir = MutableStateFlow("")
    private val _storeFailing = MutableStateFlow<String?>(null)
    private val _torrentsFailing = MutableStateFlow<String?>(null)
    private val _update = MutableStateFlow<Update?>(null)
    private val _notices = MutableSharedFlow<Notice>(extraBufferCapacity = 64)

    val status: StateFlow<Status> = _status.asStateFlow()

    /** By id. */
    val downloads: StateFlow<Map<Long, Download>> = _downloads.asStateFlow()
    val settings: StateFlow<Settings> = _settings.asStateFlow()
    val adapters: StateFlow<List<Adapter>> = _adapters.asStateFlow()

    val queues: StateFlow<List<Queue>> = _queues.asStateFlow()
    val schedule: StateFlow<List<Rule>> = _schedule.asStateFlow()

    /** Where a download goes that does not say. */
    val defaultDir: StateFlow<String> = _defaultDir.asStateFlow()

    /** Why the list of downloads cannot be written to the storage at the moment, or `null`: it can. */
    val storeFailing: StateFlow<String?> = _storeFailing.asStateFlow()

    /** The same of where the torrents got to: what they have stays, but may be checked again at the next start. */
    val torrentsFailing: StateFlow<String?> = _torrentsFailing.asStateFlow()

    /** How VoltGet's own update stands; `null`: a store updates this copy, or the engine has not started. */
    val update: StateFlow<Update?> = _update.asStateFlow()
    val notices: SharedFlow<Notice> = _notices.asSharedFlow()

    /** What is newer than what; also the lock over every change of the list. */
    private val order = Order()

    private val calls = ConcurrentHashMap<Long, CompletableDeferred<String>>()
    private val nextCall = AtomicLong(1)
    private var begun = false
    internal lateinit var networks: Networks
        private set

    private val listener = object : Native.Listener {
        override fun onEvents(json: String) {
            // On the engine's thread: a slow or failing reader must not hold it up.
            try {
                apply(JSONArray(json))
            } catch (e: Exception) {
                Log.e("VoltGet", "An event could not be read", e)
                resync()
            }
        }

        override fun onResult(call: Long, ok: Boolean, json: String) {
            val waiting = calls.remove(call) ?: return
            if (ok) {
                waiting.complete(json)
            } else {
                val e = runCatching { JSONObject(json) }.getOrDefault(JSONObject())
                waiting.completeExceptionally(EngineException(e.optString("code", "engine"), e.optString("message")))
            }
        }

        override fun onMedia(job: Long, json: String) = MediaTool.answer(job, json)
    }

    /** Start once; every later call does nothing. */
    @Synchronized
    fun start(context: Context) {
        if (begun) return
        begun = true
        val app = context.applicationContext
        scope.launch(Dispatchers.IO) {
            try {
                Native.init(app, listener)
                networks = Networks(app) { json ->
                    Native.setNetworks(json)
                    if (_status.value == Status.Ready) resync()
                }
                networks.start()
                val config = JSONObject()
                    .put("stateDir", File(app.filesDir, "state").path)
                    .put("downloadDir", Storage.defaultFolder(app).path)
                    .put("logDir", File(app.filesDir, "logs").path)
                    .put("resumeInterrupted", !Crash.endedBadly(app))
                    .put("apiLevel", Build.VERSION.SDK_INT)
                com.voltget.android.work.Updates.config(app, config)
                val key = KeyVault(app).key()
                await { Native.start(config.toString(), key, it) }
                key?.fill(0)
                readAll()
                (call("update_status") as? JSONObject)?.let { _update.compareAndSet(null, Update.read(it)) }
                _status.value = Status.Ready
            } catch (e: Throwable) {
                // An `UnsatisfiedLinkError` is not an `Exception`, and a window that says nothing helps no one.
                Log.e("VoltGet", "The engine did not start", e)
                _status.value = Status.Broken(e.message ?: e.javaClass.simpleName)
            }
        }
    }

    /** `null` only after [within] milliseconds without an answer. */
    private suspend fun await(within: Long? = null, send: (Long) -> Unit): String? {
        val id = nextCall.getAndIncrement()
        val answer = CompletableDeferred<String>()
        calls[id] = answer
        try {
            send(id)
            return if (within == null) answer.await() else withTimeoutOrNull(within) { answer.await() }
        } finally {
            calls.remove(id)
        }
    }

    /**
     * Told before a call that may start a download, and before the engine hears of it: what must hold once something
     * runs (that VoltGet is started again after a restart of the phone) is to hold from the first second. Set once, by
     * [com.voltget.android.work.Alarms].
     */
    @Volatile
    var beforeStart: ((method: String) -> Unit)? = null

    /** The calls that can set a download going, now or by its queue. */
    internal val STARTS = setOf(
        "create", "create_batch", "media_create", "start", "resume", "retry_now", "start_queue", "download_again",
        "release_hold", "apply_refresh", "restore_removed", "allow_quota_overrun",
    )

    /** The calls that change nothing and ask nobody but the engine. */
    private val READS = setOf(
        "snapshot", "get", "find_existing", "preview_batch", "inspect_torrent", "torrent_peers", "torrent_trackers", "torrent_health", "torrent_pieces",
        "settings", "interfaces", "site_logins", "next_wake", "limit_schedule", "quotas", "update_status", "active_work",
    )

    /** Those that change nothing either, but wait for a server, by the engine's own bounds. */
    private val ASKS = setOf("probe", "check_refresh", "refresh_page", "media_analyze", "test_proxy", "update_check", "update_due")

    /**
     * Ask the engine; its refusal comes as [EngineException].
     *
     * An answer that never comes must not hold its caller for ever, so each call has a bound far beyond what it takes.
     * After it a question has failed, and may be asked again. Anything else may have been done all the same: it is
     * never sent twice from here; the person is told so, and the list is read again.
     */
    suspend fun call(method: String, args: JSONObject = JSONObject()): Any? {
        if (method in STARTS) beforeStart?.let { hook -> withContext(Dispatchers.IO) { runCatching { hook(method) }.onFailure { Log.w("VoltGet", "Before $method", it) } } }
        val question = method in READS || method in ASKS
        val answer = await(if (method in READS) READ_MS else if (question) ASK_MS else CHANGE_MS) { Native.call(method, args.toString(), it) }
        if (answer == null) {
            Log.e("VoltGet", "$method: no answer")
            if (!question) resync()
            throw EngineException(if (question) NO_ANSWER else NO_ANSWER_YET, "$method: no answer")
        }
        return JSONTokener(answer).nextValue().takeIf { it != JSONObject.NULL }
    }

    suspend fun call(method: String, vararg args: Pair<String, Any?>): Any? =
        call(method, JSONObject().apply { args.forEach { (k, v) -> put(k, v ?: JSONObject.NULL) } })

    suspend fun ready() {
        if (_status.value == Status.Ready) return
        status.collectUntil { it != Status.Starting }
    }

    private suspend fun StateFlow<Status>.collectUntil(done: (Status) -> Boolean) {
        val gate = CompletableDeferred<Unit>()
        val watch = scope.launch { collect { if (done(it)) gate.complete(Unit) } }
        try {
            gate.await()
        } finally {
            watch.cancel()
        }
    }

    private suspend fun readAll() {
        val asked = synchronized(order) { order.ask() }
        val s = call("snapshot") as JSONObject
        val fresh = s.getJSONArray("downloads").objects().map(Read::download)
        synchronized(order) {
            val old = _downloads.value
            // A later one was read already: that one also has the newer settings, queues and rules.
            _downloads.value = order.all(asked, old, fresh.associateTo(LinkedHashMap()) { d ->
                // The snapshot has no per-network numbers; what the last progress said still holds while it runs.
                val was = old[d.id]
                d.id to if (was != null && d.state == was.state && d.state.active) d.copy(links = was.links, connections = was.connections, map = d.map ?: was.map) else d
            }) ?: return
            _settings.value = Read.settings(s.getJSONObject("settings"))
            _adapters.value = s.getJSONArray("interfaces").objects().map(Read::adapter)
            _queues.value = s.optJSONArray("queues").objects().map(Read::queue)
            _schedule.value = s.optJSONArray("schedule").objects().map(Read::rule)
            _defaultDir.value = s.optString("default_download_dir")
            // Not taken back by a list asked for before the event that said so: the engine tells it again at the next change only.
            if (asked > storeSaid) _storeFailing.value = s.text("store_failing")
            if (asked > torrentsSaid) _torrentsFailing.value = s.text("torrent_resume_failing")
        }
    }

    /** The ticket of the last event about the storage ([storeFailing]). */
    private var storeSaid = 0L

    /** And of the last one about the torrents ([torrentsFailing]). */
    private var torrentsSaid = 0L

    /** Once more after a failure: without it the list would stay in doubt until the next event. */
    private fun resync() {
        scope.launch {
            runCatching { readAll() }.recoverCatching { Log.w("VoltGet", "The list is asked for again", it); readAll() }
                .onFailure { Log.e("VoltGet", "The list could not be read", it) }
        }
    }

    /** An answer that something newer overtook is let go: what overtook it told the row itself, or asked again. */
    private fun refresh(id: Long) {
        scope.launch {
            runCatching {
                val asked = synchronized(order) { order.ask() }
                val o = call("get", "id" to id) as? JSONObject
                val d = o?.let { Read.download(it.getJSONObject("summary")) }
                synchronized(order) {
                    if (order.one(id, asked)) _downloads.update {
                        if (d == null) it - id
                        else it + (id to (it[id]?.let { was -> d.copy(links = if (d.state.active) was.links else emptyList(), connections = if (d.state.active) was.connections else null, map = d.map ?: was.map) } ?: d))
                    }
                }
            }
        }
    }

    private fun apply(events: JSONArray) = synchronized(order) {
        var whole = false
        val again = LinkedHashSet<Long>()
        // Where a finished download landed (a numbered name when its own was refused): with its state, never after it.
        val landed = events.objects().filter { it.optString("event") == "download_completed" && it.optString("path").isNotEmpty() }
            .associate { it.getLong("id") to it.getString("path") }
        for (e in events.objects()) {
            when (e.optString("event")) {
                "download_progress" -> {
                    val id = e.getLong("id")
                    _downloads.update { m -> m[id]?.let { m + (id to Read.progress(it, e)) } ?: m }
                }
                "download_created" -> Read.download(e).let { d -> order.said(d.id); _downloads.update { it + (d.id to d) } }
                "download_state_changed" -> {
                    val id = e.getLong("id")
                    val state = State.of(e.optString("state"))
                    order.said(id)
                    _downloads.update { m -> m[id]?.let { m + (id to it.copy(state = state, bps = if (state.active) it.bps else 0, path = landed[id] ?: it.path)) } ?: m }
                    again += id
                }
                "download_completed" -> {
                    val id = e.getLong("id")
                    order.said(id)
                    landed[id]?.let { path -> _downloads.update { m -> m[id]?.let { m + (id to it.copy(path = path)) } ?: m } }
                    again += id
                    _notices.tryEmit(Notice.Completed(id, e.optString("path")))
                }
                "download_failed" -> {
                    val id = e.getLong("id")
                    val error = Read.failure(e.getJSONObject("error"))
                    order.said(id)
                    // At once: "failed" must not stand there without its reason until the next read.
                    _downloads.update { m -> m[id]?.let { m + (id to it.copy(error = error)) } ?: m }
                    again += id
                    _notices.tryEmit(Notice.Failed(id, error))
                }
                "quota_warning" -> _notices.tryEmit(Notice.Allowance(e.optLong("used_bytes"), e.optJSONObject("quota")?.optLong("limit_bytes") ?: 0, e.optBoolean("reached_limit")))
                "update" -> e.optJSONObject("status")?.let { _update.value = Update.read(it) }
                "download_removed" -> e.getLong("id").let { id -> order.said(id); _downloads.update { it - id }; again -= id }
                "files_kept" -> _notices.tryEmit(Notice.FilesKept(Read.kept(e)))
                "store_failing" -> { storeSaid = order.ask(); _storeFailing.value = e.text("why") }
                "torrent_resume_failing" -> { torrentsSaid = order.ask(); _torrentsFailing.value = e.text("why") }
                "configuration_changed", "desync" -> whole = true
            }
        }
        if (whole) resync() else again.forEach(::refresh)
    }

    /** Of [EngineException]: a question without an answer, and a change of which nobody knows yet whether it was made. */
    const val NO_ANSWER = "no_answer"
    const val NO_ANSWER_YET = "no_answer_yet"

    private const val READ_MS = 60_000L
    private const val ASK_MS = 180_000L
    private const val CHANGE_MS = 300_000L

    /** What [Networks] tells may be another list now, though no network changed ([com.voltget.android.work.Power]). */
    fun networksChanged() {
        if (::networks.isInitialized) networks.tellAgain()
    }

    fun setVisible(visible: Boolean) {
        scope.launch {
            ready()
            runCatching { call("set_visible", "visible" to visible) }
        }
    }
}

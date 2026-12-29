// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.work

import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.os.Build
import android.os.PersistableBundle
import android.util.Log
import androidx.core.content.ContextCompat
import com.voltget.android.core.Crash
import com.voltget.android.core.Download
import com.voltget.android.core.Engine
import com.voltget.android.core.Prefs
import com.voltget.android.core.State
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.FlowPreview
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.flowOn
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.sample
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

/**
 * Keeps VoltGet alive while something is being downloaded, the way each Android asks for it: a user-initiated data
 * transfer job from Android 14, a `dataSync` foreground service before. One of them for all downloads, because one
 * engine carries them all. It starts with the first and ends with the last.
 */
object Transfers {
    private const val JOB = 1
    private const val PLAIN = 2
    private const val TERMS = "terms"

    /** How long a start in the background waits for the engine to begin something. */
    const val GRACE_MS = 25_000L
    private const val AGAIN_MS = 15 * 60_000L

    /** The one that keeps VoltGet alive now. On the main thread only, like all that starts and ends one. */
    private var holder: Holder? = null

    internal interface Holder {
        /** Runs for as long as it takes; the others are the second choice, for when nobody is looking. */
        val lasting: Boolean

        fun update(summary: Summary)
        fun finish()
    }

    data class Summary(val running: List<Download>, val waiting: Int, /** One of those waiting tries again by a clock of its own. */ val retrying: Boolean = false, /** One waits for a better network, which may be hours. */ val parked: Boolean = false) {
        /** Needs the processor, not only the app: one that waits for a network is told when there is one. */
        val busy get() = running.isNotEmpty() || retrying
        val bps get() = running.sumOf { it.bps }
        val any get() = running.isNotEmpty() || waiting > 0

        /** Over every running download of known size, or `null`. */
        val fraction: Float?
            get() {
                if (running.isEmpty() || running.any { it.total == null }) return running.singleOrNull()?.fraction
                val total = running.sumOf { it.total ?: 0 }
                return if (total > 0) (running.sumOf { it.done }.toDouble() / total).toFloat() else null
            }
    }

    fun summary(all: Collection<Download>) = Summary(
        running = all.filter { it.state.active },
        // Only what goes on by itself soon: one waiting for a login, or for the person, must not hold the phone awake.
        waiting = all.count { it.state == State.Queued && it.waiting in setOf("queue_full", "global_limit", "retrying", "offline") },
        retrying = all.any { it.state == State.Queued && it.waiting == "retrying" },
        parked = all.any { it.state == State.Queued && it.waiting in setOf("quota", "excluded_route") },
    )

    @OptIn(FlowPreview::class)
    fun watch(context: Context) {
        val app = context.applicationContext
        val summaries = Engine.downloads.map { summary(it.values) }.flowOn(Dispatchers.Default)
        // Starting is prompt; the notification changes once a second, which is all a person reads.
        Engine.scope.launch(Dispatchers.Main) {
            var was = false
            summaries.map { it.any to it.parked }.distinctUntilChanged().collect { (any, parked) ->
                // The first word of a new process is not one: the note of the last one has yet to be read.
                if (any || was) withContext(Dispatchers.IO) { Crash.running(app, any) }
                if (any) begin(app)
                // Not at the start of a process, whose list is still empty: the job that started it would be over at once.
                else if (was) {
                    holder?.finish()
                    cancel(app)
                }
                // The allowance for mobile data is used up, or the only way is one the person excluded: Android wakes
                // VoltGet when there is another, and nothing is kept awake until then.
                if (!any && parked && holder == null) schedule(app, PLAIN, unmetered = true)
                hold(app, any)
                was = any
            }
        }
        Engine.scope.launch(Dispatchers.Main) {
            // Told to wait for the charger or for Wi-Fi, or no longer: the job is made for what holds now.
            combine(Prefs.of(app).changes, Engine.settings, Engine.status) { _, _, s -> s }.collect {
                if (it == Engine.Status.Ready && summary(Engine.downloads.value.values).any && stale(app)) restart(app)
            }
        }
        Engine.scope.launch(Dispatchers.Main) { summaries.sample(1000).distinctUntilChanged().collect { holder?.update(it) } }
        Engine.scope.launch {
            combine(Prefs.of(app).changes, Engine.status) { _, s -> s }.collect {
                if (it == Engine.Status.Ready) hold(app, summary(Engine.downloads.value.values).any)
            }
        }
    }

    /** Mobile data is asked for only while something downloads, and only if the person chose to use both. */
    private fun hold(context: Context, any: Boolean) {
        if (Engine.status.value == Engine.Status.Ready) Engine.networks.holdMobileData(any && Prefs.of(context).bothNetworks)
    }

    /**
     * Android starts either kind only for an app the person is looking at, or (the job) one that is already running such
     * work. Where it refuses, the download still runs for as long as Android leaves the process be, and is taken up
     * again at the next start.
     */
    private fun begin(context: Context) {
        if (holder != null) return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE && schedule(context, JOB)) return
        if (serve(context)) return
        // Started by the schedule or with the phone, with nobody looking: an ordinary job. It gets minutes at a time
        // and comes back by itself, until VoltGet is opened.
        schedule(context, PLAIN)
    }

    private fun serve(context: Context) = allowed("service") {
        ContextCompat.startForegroundService(context, Intent(context, TransferService::class.java))
        true
    }

    /** What a job waits for, kept with it: a pending one that was made for other wishes is of no use. */
    private data class Terms(val charging: Boolean, val notLow: Boolean, val unmetered: Boolean) {
        val text get() = "$charging $notLow $unmetered"
    }

    private fun terms(context: Context, unmetered: Boolean = false): Terms {
        val (charging, notLow) = needs(context)
        return Terms(charging, notLow, unmetered || Engine.settings.value.excludeMetered)
    }

    private fun madeFor(job: JobInfo, terms: Terms) = job.extras.getString(TERMS) == terms.text

    /** A job (pending or running) waits for something the person no longer wants, or not for something they do. */
    private fun stale(context: Context): Boolean {
        val scheduler = context.getSystemService(JobScheduler::class.java)
        val now = terms(context)
        return listOf(JOB, PLAIN).any { id -> scheduler.getPendingJob(id)?.let { !madeFor(it, now) } == true }
    }

    private fun cancel(context: Context) = context.getSystemService(JobScheduler::class.java).run { cancel(JOB); cancel(PLAIN) }

    private fun schedule(context: Context, id: Int, unmetered: Boolean = false, laterMs: Long = 0) = allowed("job $id") {
        val scheduler = context.getSystemService(JobScheduler::class.java)
        val terms = terms(context, unmetered)
        if (scheduler.getPendingJob(id)?.let { madeFor(it, terms) } == true) return@allowed true
        val job = JobInfo.Builder(id, ComponentName(context, TransferJob::class.java)).setExtras(PersistableBundle().apply { putString(TERMS, terms.text) })
        val (charging, notLow) = terms
        if (laterMs > 0) job.setMinimumLatency(laterMs)
        if (charging) job.setRequiresCharging(true)
        if (notLow) job.setRequiresBatteryNotLow(true)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
            // A request leaves VPNs out unless told otherwise, and under a VPN the job would then never start.
            val network = NetworkRequest.Builder().addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET).removeCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            if (terms.unmetered) network.addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED)
            val left = Engine.downloads.value.values.filter { it.underWay }.sumOf { (it.total ?: 0) - it.done }
            job.setRequiredNetwork(network.build()).setEstimatedNetworkBytes(if (left > 0) left else JobInfo.NETWORK_BYTES_UNKNOWN.toLong(), JobInfo.NETWORK_BYTES_UNKNOWN.toLong())
        } else {
            job.setRequiredNetworkType(if (terms.unmetered) JobInfo.NETWORK_TYPE_UNMETERED else JobInfo.NETWORK_TYPE_ANY)
        }
        if (id == JOB && Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) job.setUserInitiated(true)
        scheduler.schedule(job.build()) == JobScheduler.RESULT_SUCCESS
    }

    /**
     * This one keeps VoltGet alive from now on, and the one before it ends. `false` if a better one does so already:
     * then this one is to end.
     */
    internal fun hold(context: Context, mine: Holder): Boolean {
        val was = holder
        if (was != null && was !== mine) {
            if (was.lasting && !mine.lasting) return false
            was.finish()
        }
        holder = mine
        // Waiting still, it would start beside this one later.
        if (mine.lasting) context.getSystemService(JobScheduler::class.java).cancel(PLAIN)
        return true
    }

    internal fun holds(mine: Holder) = holder === mine

    internal fun letGo(mine: Holder) {
        if (holder === mine) holder = null
    }

    /** Android took the service and then would not let it run: after a restart of the phone, or with its hours used up. */
    internal fun refused(context: Context) {
        if (holder == null && summary(Engine.downloads.value.values).any) schedule(context.applicationContext, PLAIN)
    }

    internal fun restart(app: Context) {
        if (!summary(Engine.downloads.value.values).any) return
        // The service asks for no conditions; only a job is made again for new ones.
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.UPSIDE_DOWN_CAKE && holder?.lasting == true) return
        holder?.finish()
        cancel(app)
        begin(app)
    }

    /** Charging, battery not low: as the person set it, unless they said "anyway". */
    private fun needs(context: Context): Pair<Boolean, Boolean> {
        val p = Prefs.of(context)
        return if (Power.allowed) false to false else p.onlyCharging to p.notWhenLow
    }

    /** `ForegroundServiceStartNotAllowedException`, `SecurityException` and others: not visible enough to start one. */
    private inline fun allowed(what: String, start: () -> Boolean): Boolean {
        val done = try {
            start()
        } catch (e: RuntimeException) {
            Log.w("VoltGet", "Android refused the $what: ${e.javaClass.simpleName}")
            return false
        }
        if (!done) Log.w("VoltGet", "Android did not take the $what")
        return done
    }

    /** The schedule's alarm rang: it is the one moment Android lets the service start from the background. */
    fun wake(context: Context) {
        if (holder == null && Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) serve(context)
    }

    /** The end of a holder that found nothing to hold, unless something begins soon. */
    internal fun endIfIdle(context: Context, mine: Holder) {
        Engine.scope.launch(Dispatchers.Main) {
            Engine.ready()
            withTimeoutOrNull(GRACE_MS) { Engine.downloads.first { summary(it.values).any } }
            val now = summary(Engine.downloads.value.values)
            if (now.any || !holds(mine)) return@launch
            mine.finish()
            // Not at once: the network that is there did not help.
            if (now.parked) {
                cancel(context)
                schedule(context, PLAIN, unmetered = true, laterMs = AGAIN_MS)
            }
        }
    }

    /** The window came forward: what Android refused before may be allowed now, and what it gave less time may get more. */
    fun retryBegin(context: Context) {
        val app = context.applicationContext
        if (holder?.lasting == false) return restart(app)
        if (summary(Engine.downloads.value.values).any) begin(app)
    }

    internal fun isLasting(job: JobParameters) = job.jobId == JOB
}

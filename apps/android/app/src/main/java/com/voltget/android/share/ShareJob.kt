// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.share

import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.ComponentName
import android.content.Context
import android.util.Log
import com.voltget.android.core.Engine
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch

/**
 * The second hand for a share: scheduled before the window that took it lets go, kept by Android across a restart of
 * the phone, and run once a network is there. If the window's own try got there first it finds nothing to do. Android
 * drops it only when the person stops VoltGet by force; the share is then taken up at the next start of VoltGet.
 */
class ShareJob : JobService() {
    private var work: Job? = null

    override fun onStartJob(params: JobParameters): Boolean {
        work = Engine.scope.launch {
            try {
                ShareWork.takeUp(applicationContext)
            } catch (e: Exception) {
                Log.w("VoltGet-Share", "The share job failed", e)
            } finally {
                // Kept for a network: a new job, made for the network the person's rules allow.
                val left = Inbox.all(applicationContext).any { it.state == Inbox.NEW }
                jobFinished(params, false)
                if (left) schedule(applicationContext, laterMs = 60_000)
            }
        }
        return true
    }

    override fun onStopJob(params: JobParameters): Boolean {
        work?.cancel()
        return Inbox.all(applicationContext).any { it.state == Inbox.NEW }
    }

    companion object {
        private const val ID = 7

        /**
         * Before a share is written to disk, [laterMs] ahead: should the process end the moment after, the job is already
         * there to take it up, and it cannot run before the share is. After a try that found no network to use, a minute.
         */
        fun schedule(context: Context, laterMs: Long = 0) {
            val wifiOnly = Engine.status.value == Engine.Status.Ready && Engine.settings.value.excludeMetered
            val job = JobInfo.Builder(ID, ComponentName(context, ShareJob::class.java))
                .setPersisted(true)
                .setRequiredNetworkType(if (wifiOnly) JobInfo.NETWORK_TYPE_UNMETERED else JobInfo.NETWORK_TYPE_ANY)
                .setBackoffCriteria(30_000, JobInfo.BACKOFF_POLICY_EXPONENTIAL)
                .apply { if (laterMs > 0) setMinimumLatency(laterMs) }
                .build()
            runCatching { context.getSystemService(JobScheduler::class.java).schedule(job) }.onFailure { Log.w("VoltGet-Share", "The share job was not scheduled", it) }
        }
    }
}

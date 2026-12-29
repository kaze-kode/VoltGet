// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.work

import android.app.job.JobParameters
import android.app.job.JobService
import android.os.Build
import android.util.Log
import androidx.annotation.RequiresApi
import com.voltget.android.core.Engine

/**
 * Android 14 and later: the downloads as one user-initiated data transfer. On every Android also the ordinary job that
 * takes over when nothing better may start ([Transfers]). Android may run both at once, on this one object.
 */
class TransferJob : JobService() {
    private val running = HashMap<Int, Run>()

    private inner class Run(val params: JobParameters) : Transfers.Holder {
        override val lasting = Transfers.isLasting(params)

        override fun update(summary: Transfers.Summary) {
            if (Transfers.holds(this)) post(params, summary)
        }

        override fun finish() {
            if (!running.remove(params.jobId, this)) return
            Transfers.letGo(this)
            unpost()
            jobFinished(params, false)
        }
    }

    override fun onStartJob(p: JobParameters): Boolean {
        val run = Run(p)
        if (!Transfers.hold(this, run)) return false
        running[p.jobId] = run
        // Android wants the notification within ten seconds, before the engine of a new process has read its list.
        post(p, Transfers.summary(Engine.downloads.value.values))
        // A process started for this job alone: the engine takes up what ran before. If nothing did, the job is over.
        Transfers.endIfIdle(applicationContext, run)
        return true
    }

    /**
     * The network went, or Android wants the job to stop. The engine keeps what it has and waits for a network by
     * itself; `true` asks Android to start the job again when its conditions are met.
     */
    override fun onStopJob(p: JobParameters): Boolean {
        Log.i("VoltGet", "Transfer job ${p.jobId} was stopped, reason ${if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) p.stopReason else "unknown"}")
        running.remove(p.jobId)?.let {
            Transfers.letGo(it)
            unpost()
        }
        return Transfers.summary(Engine.downloads.value.values).run { any || parked }
    }

    /** The engine follows the networks by itself ([com.voltget.android.core.Networks]). */
    @RequiresApi(Build.VERSION_CODES.UPSIDE_DOWN_CAKE)
    override fun onNetworkChanged(p: JobParameters) {
        Log.i("VoltGet", "The transfer job is on network ${p.network}")
    }

    /** From Android 14 on the notification is the job's, which takes it away itself. */
    private fun unpost() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.UPSIDE_DOWN_CAKE) Notifications.cancel(this, Notifications.TRANSFER)
    }

    private fun post(p: JobParameters, summary: Transfers.Summary) {
        val n = Notifications.transfer(this, summary)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) setNotification(p, Notifications.TRANSFER, n, JOB_END_NOTIFICATION_POLICY_REMOVE) else Notifications.post(this, Notifications.TRANSFER, n)
    }
}

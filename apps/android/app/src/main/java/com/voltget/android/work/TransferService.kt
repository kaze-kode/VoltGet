// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.work

import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.util.Log
import androidx.core.app.ServiceCompat
import com.voltget.android.core.Engine

/**
 * The downloads as a foreground service of type `dataSync`: on Android 8 to 13, and from 14 on only when the schedule's
 * alarm starts them, which a user-initiated job may not.
 */
class TransferService : Service(), Transfers.Holder {
    override val lasting = Build.VERSION.SDK_INT < Build.VERSION_CODES.UPSIDE_DOWN_CAKE

    /**
     * The service keeps the app, not the processor: with the screen off a phone would sleep in the middle of a file. (A
     * job is kept awake by Android.) Let go as soon as nothing is under way, and by itself if nothing is heard for long.
     */
    private val awake by lazy {
        getSystemService(PowerManager::class.java).newWakeLock(PowerManager.PARTIAL_WAKE_LOCK, "VoltGet:downloads").apply { setReferenceCounted(false) }
    }

    private fun stayAwake(summary: Transfers.Summary) = if (summary.busy) awake.acquire(AWAKE_MS) else awake.release()

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val mine = Transfers.hold(this, this)
        try {
            show(Transfers.summary(Engine.downloads.value.values))
        } catch (e: RuntimeException) {
            // `ForegroundServiceStartNotAllowedException`: the start was allowed and the service is not. Unanswered, it
            // ends the app, and after a restart of the phone again and again.
            Log.w("VoltGet", "Android refused the running service: ${e.javaClass.simpleName}")
            Transfers.letGo(this)
            stopSelf()
            Transfers.refused(this)
            return START_NOT_STICKY
        }
        if (!mine) {
            finish()
            return START_NOT_STICKY
        }
        // The engine of a new process has yet to read its list; the first word of it decides.
        awake.acquire(Transfers.GRACE_MS)
        Transfers.endIfIdle(applicationContext, this)
        // Ended for its memory, the service comes back, and the engine takes up what ran.
        return START_STICKY
    }

    private fun show(summary: Transfers.Summary) {
        val type = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) ServiceInfo.FOREGROUND_SERVICE_TYPE_DATA_SYNC else 0
        ServiceCompat.startForeground(this, Notifications.TRANSFER, Notifications.transfer(this, summary), type)
    }

    override fun update(summary: Transfers.Summary) {
        if (!Transfers.holds(this)) return
        stayAwake(summary)
        Notifications.post(this, Notifications.TRANSFER, Notifications.transfer(this, summary))
    }

    override fun finish() {
        Transfers.letGo(this)
        awake.release()
        ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    /** Android 15 gives this type six hours a day, then a few seconds to end; unanswered, it ends the app. */
    override fun onTimeout(startId: Int, type: Int) {
        Log.i("VoltGet", "The service's time is over")
        finish()
        Transfers.retryBegin(this)
    }

    override fun onDestroy() {
        Transfers.letGo(this)
        awake.release()
        super.onDestroy()
    }

    private companion object {
        const val AWAKE_MS = 5 * 60_000L
    }
}

// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.work

import android.app.AlarmManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.util.Log
import com.voltget.android.core.Engine
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.filter
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull

/**
 * Wakes VoltGet when its schedule starts a queue. The engine keeps the schedule and acts on it; asleep or ended it
 * cannot, so Android is asked to start VoltGet at that time.
 */
object Alarms {
    /** Whether Android wakes VoltGet to the minute. Without it a start may come some minutes late, or later in deep sleep. */
    fun exact(context: Context) = Build.VERSION.SDK_INT < Build.VERSION_CODES.S || context.getSystemService(AlarmManager::class.java).canScheduleExactAlarms()

    fun watch(context: Context) {
        val app = context.applicationContext
        // Armed when the engine becomes ready and at every change of the rules after: the engine reads the rules before it
        // says it is ready, so a watch of the rules alone missed the first arming of every start (B-29).
        Engine.scope.launch { whenReady(Engine.schedule, Engine.status).collect { arm(app) } }
        Engine.scope.launch {
            // After a restart of the phone VoltGet is started only if there is something for it to do.
            combine(Engine.downloads.map { Transfers.summary(it.values).run { any || parked } }, Engine.schedule.map { r -> r.any { it.enabled } }, Engine.status) { any, rules, status -> (any || rules) to status }
                .distinctUntilChanged().collect { (needed, status) -> if (status == Engine.Status.Ready) listen(app, needed) }
        }
        // Switched on before the engine hears of a start, not when it reports one: a phone restarted in that second
        // must find the receiver on (B-17). Whether it stays on is the watch's to say, a little later.
        Engine.beforeStart = { _ ->
            listen(app, true)
            Engine.scope.launch {
                delay(SETTLE_MS)
                if (Engine.status.value == Engine.Status.Ready) listen(app, needed())
            }
        }
    }

    private const val SETTLE_MS = 30_000L

    /** [rules] each time they change while the engine is ready, and once when it becomes ready with them (B-29). */
    internal fun <R> whenReady(rules: Flow<R>, status: Flow<Engine.Status>): Flow<R> =
        combine(rules, status) { r, s -> r to s }.filter { it.second == Engine.Status.Ready }.map { it.first }

    private fun needed() = Transfers.summary(Engine.downloads.value.values).run { any || parked } || Engine.schedule.value.any { it.enabled }

    /** On API 30 and later the switch is written to disk before the call returns; before, Android writes it some seconds later. */
    @Synchronized
    private fun listen(app: Context, needed: Boolean) {
        val want = if (needed) PackageManager.COMPONENT_ENABLED_STATE_ENABLED else PackageManager.COMPONENT_ENABLED_STATE_DEFAULT
        val receiver = ComponentName(app, Restart::class.java)
        if (app.packageManager.getComponentEnabledSetting(receiver) != want) app.packageManager.setComponentEnabledSetting(receiver, want, restartFlags(Build.VERSION.SDK_INT, needed))
    }

    /**
     * Android keeps a switched component in memory and writes it to disk about ten seconds later, unless asked to write
     * it at once ([PackageManager.SYNCHRONOUS], API 30). A phone that restarts in those seconds without shutting down
     * (a crash, a battery taken out, `adb reboot`) forgets it, and VoltGet is not started again. Switching off may wait:
     * forgetting that only starts VoltGet once for nothing.
     */
    internal fun restartFlags(sdk: Int, on: Boolean): Int =
        PackageManager.DONT_KILL_APP or if (on && sdk >= Build.VERSION_CODES.R) PackageManager.SYNCHRONOUS else 0

    suspend fun arm(context: Context) {
        val manager = context.getSystemService(AlarmManager::class.java)
        val alarm = PendingIntent.getBroadcast(context, 0, Intent(context, Wake::class.java), PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
        val at = runCatching { Engine.call("next_wake") as? Number }.getOrNull()?.toLong()
        if (at == null) return manager.cancel(alarm)
        try {
            if (exact(context)) manager.setExactAndAllowWhileIdle(AlarmManager.RTC_WAKEUP, at * 1000, alarm) else manager.setAndAllowWhileIdle(AlarmManager.RTC_WAKEUP, at * 1000, alarm)
        } catch (e: SecurityException) {
            Log.w("VoltGet", "The alarm was refused", e)
            manager.setAndAllowWhileIdle(AlarmManager.RTC_WAKEUP, at * 1000, alarm)
        }
    }

    /** The engine acts by itself; here it only gets the time for it, and Android's leave to go on. */
    internal fun answer(receiver: BroadcastReceiver, context: Context, scheduled: Boolean) {
        val app = context.applicationContext
        val result = receiver.goAsync()
        Engine.scope.launch {
            try {
                val armed = withTimeoutOrNull(8_000) {
                    if (scheduled) withContext(Dispatchers.Main) { Transfers.wake(app) }
                    Engine.ready()
                    arm(app)
                }
                // A receiver has seconds; an engine started on a slow phone may need more, and once the receiver is done
                // Android may freeze the process before it is ready. A job then waits for it and arms the alarm (B-29).
                if (armed == null) ArmJob.ask(app)
            } finally {
                result.finish()
            }
        }
    }
}

/**
 * Sets the next alarm once the engine is ready, for a receiver whose time ran out first (B-29). Android runs it in a
 * process of its own if need be, and keeps that process going while it waits.
 */
class ArmJob : android.app.job.JobService() {
    override fun onStartJob(p: android.app.job.JobParameters): Boolean {
        val app = applicationContext
        Engine.start(app)
        Engine.scope.launch {
            try {
                Engine.ready()
                if (Engine.status.value == Engine.Status.Ready) Alarms.arm(app)
            } finally {
                jobFinished(p, false)
            }
        }
        return true
    }

    override fun onStopJob(p: android.app.job.JobParameters) = true

    companion object {
        private const val ID = 3

        fun ask(context: Context) {
            val job = android.app.job.JobInfo.Builder(ID, ComponentName(context, ArmJob::class.java)).setOverrideDeadline(0).build()
            context.getSystemService(android.app.job.JobScheduler::class.java).schedule(job)
        }
    }
}

/** The alarm. Not exported: only VoltGet's own pending intent reaches it. */
class Wake : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) = Alarms.answer(this, context, scheduled = true)
}

/**
 * The phone started, VoltGet was updated, or the clock was set: alarms are gone or wrong, and what ran goes on.
 * Switched off in the manifest and on only while there is something to do ([Alarms.watch]).
 */
class Restart : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action in ANSWERED) Alarms.answer(this, context, scheduled = false)
    }

    private companion object {
        val ANSWERED = setOf(
            Intent.ACTION_BOOT_COMPLETED, Intent.ACTION_MY_PACKAGE_REPLACED, Intent.ACTION_TIME_CHANGED, Intent.ACTION_TIMEZONE_CHANGED,
            "android.app.action.SCHEDULE_EXACT_ALARM_PERMISSION_STATE_CHANGED",
        )
    }
}

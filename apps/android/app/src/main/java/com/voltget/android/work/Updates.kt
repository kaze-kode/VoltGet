// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.work

import android.app.PendingIntent
import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.BroadcastReceiver
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.pm.PackageInstaller
import android.net.Uri
import android.os.Build
import android.provider.Settings
import android.util.Log
import androidx.core.content.IntentCompat
import com.voltget.android.BuildConfig
import com.voltget.android.core.Engine
import com.voltget.android.core.Update
import java.io.File
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONObject

/**
 * VoltGet's own updates (docs/UPDATER.md). The engine finds, downloads and verifies them; here is what only Android can
 * do: install one, with the person's consent wherever Android asks for it, and look once a day while VoltGet is not
 * running.
 */
object Updates {
    /** Stores that update what they installed. A copy from one of them never looks. */
    private val STORES = setOf("com.android.vending", "com.amazon.venezia", "com.sec.android.app.samsungapps", "com.huawei.appmarket", "com.xiaomi.mipicks", "org.fdroid.fdroid")

    private const val QUIET_MS = 5_000L

    /** Pressed "Update now": the download on its way is to be installed when it is here. */
    @Volatile
    private var thenInstall = false

    /** Android had a question and nobody was there: not a failure, it is asked again when the person is back. */
    @Volatile
    internal var putOff = false

    /** VoltGet's window is in front. */
    @Volatile
    var front = false
        private set

    private fun installer(context: Context): String? = runCatching {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) context.packageManager.getInstallSourceInfo(context.packageName).installingPackageName
        else @Suppress("DEPRECATION") context.packageManager.getInstallerPackageName(context.packageName)
    }.getOrNull()

    /** Whether VoltGet updates itself here at all. */
    fun offered(context: Context) = !BuildConfig.STORE && installer(context) !in STORES

    /** Whether the person has let VoltGet install packages: Android's own page asks for it. */
    fun allowed(context: Context) = Build.VERSION.SDK_INT < Build.VERSION_CODES.O || context.packageManager.canRequestPackageInstalls()

    fun askPermission(context: Context) {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
        runCatching { context.startActivity(Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.fromParts("package", context.packageName, null))) }
    }

    /** Android 12 and later let an app that may install packages replace itself without asking. */
    private val canBeQuiet = Build.VERSION.SDK_INT >= Build.VERSION_CODES.S
    private fun unattended(context: Context) = canBeQuiet && allowed(context)

    /** The version a "ready to install" notification was about: not again each time VoltGet leaves the screen. */
    @Volatile
    private var toldReady: String? = null

    /** What the engine is told at its start. */
    internal fun config(context: Context, into: JSONObject) {
        if (!offered(context)) return
        into.put("versionCode", BuildConfig.VERSION_CODE).put("unattended", canBeQuiet)
        if (BuildConfig.DEBUG) File(context.filesDir, "qa-update.json").takeIf(File::exists)?.let { into.put("qaUpdate", JSONObject(it.readText())) }
    }

    fun watch(context: Context) {
        val app = context.applicationContext
        if (!offered(app)) return
        Engine.scope.launch {
            var last: Update? = null
            Engine.update.collect { u ->
                if (u == null) return@collect
                if (last?.mode != u.mode) schedule(app, u)
                last = u
                when {
                    u.state == Update.State.Ready && thenInstall -> {
                        thenInstall = false
                        // With downloads under way the page asks what to do with them.
                        if (front && idle()) install(app)
                    }
                    u.state == Update.State.Failed -> thenInstall = false
                }
                if (u.notice != null && !front) Notifications.update(app, u, ready = putOff && u.state == Update.State.Ready)
                if (u.notice != null) putOff = false
                if (u.state != Update.State.Available && u.state != Update.State.Ready && u.state != Update.State.Failed) Notifications.cancel(app, Notifications.UPDATE)
                if (u.waiting) quiet(app)
            }
        }
    }

    fun setFront(context: Context, now: Boolean) {
        front = now
        if (now) Notifications.cancel(context, Notifications.UPDATE) else Engine.scope.launch { quiet(context.applicationContext) }
    }

    /** "Update now". */
    suspend fun now() {
        thenInstall = true
        Engine.call("update_download")
    }

    private suspend fun idle(): Boolean = (Engine.call("active_work") as? JSONObject)?.let { o -> o.keys().asSequence().all { o.optLong(it) == 0L } } ?: false

    /**
     * An update that may be installed by itself, or when the transfers are done: now, if nothing runs and nobody looks.
     * Looked at when VoltGet leaves the screen, when a download ends and in the daily job; nothing polls.
     */
    internal suspend fun quiet(context: Context) {
        if (Engine.update.value?.waiting != true) return
        delay(QUIET_MS)
        if (Engine.update.value?.waiting != true || !idle()) return
        // Chosen by the person for when the transfers end: Android's question may come while they look. By itself: never.
        if (front && Engine.update.value?.mode == Update.AUTOMATIC) return
        if (!front && !unattended(context)) {
            val u = Engine.update.value ?: return
            if (toldReady != u.version) Notifications.update(context, u, ready = true)
            toldReady = u.version
            return
        }
        install(context)
    }

    /** Hand the verified package to Android. It asks the person where it must, and ends VoltGet when it replaces it. */
    suspend fun install(context: Context) {
        val app = context.applicationContext
        val installer = app.packageManager.packageInstaller
        val p = Engine.call("update_prepare") as? JSONObject ?: return
        withContext(Dispatchers.IO) {
            var id = -1
            try {
                val file = File(p.getString("path"))
                val params = PackageInstaller.SessionParams(PackageInstaller.SessionParams.MODE_FULL_INSTALL).apply {
                    // Android refuses a package with any other name.
                    setAppPackageName(app.packageName)
                    setSize(file.length())
                    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) setRequireUserAction(PackageInstaller.SessionParams.USER_ACTION_NOT_REQUIRED)
                }
                // What an earlier try left.
                installer.mySessions.forEach { runCatching { installer.abandonSession(it.sessionId) } }
                id = installer.createSession(params)
                installer.openSession(id).use { s ->
                    s.openWrite("base.apk", 0, file.length()).use { out ->
                        file.inputStream().use { it.copyTo(out, 1 shl 16) }
                        s.fsync(out)
                    }
                    // Android writes its answer into the intent, so it has to be a mutable one; it names its receiver.
                    val answer = Intent(app, Installed::class.java).setAction(Installed.ANSWER)
                    val flags = PendingIntent.FLAG_UPDATE_CURRENT or (if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) PendingIntent.FLAG_MUTABLE else 0)
                    s.commit(PendingIntent.getBroadcast(app, id, answer, flags).intentSender)
                }
            } catch (e: Exception) {
                Log.w("VoltGet", "The update could not be handed to Android", e)
                if (id >= 0) runCatching { installer.abandonSession(id) }
                failed(e.javaClass.simpleName)
            }
        }
    }

    internal suspend fun failed(why: String) {
        runCatching { Engine.call("update_install_failed", "why" to why) }
    }

    /** Once a day, on any network, while VoltGet looks by itself at all. The engine decides whether a look is due. */
    private fun schedule(context: Context, u: Update) {
        val jobs = context.getSystemService(JobScheduler::class.java)
        if (!u.configured || u.mode == Update.MANUAL) return jobs.cancel(UpdateJob.ID)
        if (jobs.getPendingJob(UpdateJob.ID) != null) return
        val day = 24 * 60 * 60_000L
        jobs.schedule(
            JobInfo.Builder(UpdateJob.ID, ComponentName(context, UpdateJob::class.java))
                .setPeriodic(day).setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY).setPersisted(true).build(),
        )
    }
}

/** The daily look while VoltGet is not running. It ends when the look has, and a download that belongs to it. */
class UpdateJob : JobService() {
    override fun onStartJob(p: JobParameters): Boolean {
        val app = applicationContext
        Engine.start(app)
        Engine.scope.launch {
            try {
                Engine.ready()
                if (Engine.status.value != Engine.Status.Ready) return@launch
                Engine.call("update_due")
                withTimeoutOrNull(LONGEST_MS) { Engine.update.first { it == null || !it.busy } }
                Updates.quiet(app)
            } catch (e: Exception) {
                Log.w("VoltGet", "The daily look for updates", e)
            } finally {
                jobFinished(p, false)
            }
        }
        return true
    }

    /** What was downloaded stays, and goes on with the next look. */
    override fun onStopJob(p: JobParameters) = false

    companion object {
        const val ID = 4
        private const val LONGEST_MS = 9 * 60_000L
    }
}

/** Android's answer to an installation. Not exported: only the pending intent VoltGet made reaches it. */
class Installed : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action != ANSWER) return
        val session = intent.getIntExtra(PackageInstaller.EXTRA_SESSION_ID, -1)
        when (val status = intent.getIntExtra(PackageInstaller.EXTRA_STATUS, PackageInstaller.STATUS_FAILURE)) {
            PackageInstaller.STATUS_PENDING_USER_ACTION -> {
                val ask = IntentCompat.getParcelableExtra(intent, Intent.EXTRA_INTENT, Intent::class.java)
                if (Updates.front && ask != null) {
                    context.startActivity(ask.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                } else {
                    // Nobody is there to answer. Android then reports the session as given up, below.
                    Updates.putOff = true
                    runCatching { context.packageManager.packageInstaller.abandonSession(session) }
                }
            }
            // The process that asked is usually gone by now.
            PackageInstaller.STATUS_SUCCESS -> Unit
            else -> {
                val result = goAsync()
                Engine.start(context)
                Engine.scope.launch {
                    try {
                        withTimeoutOrNull(8_000) { Engine.ready(); Updates.failed("Android's answer: $status") }
                    } finally {
                        result.finish()
                    }
                }
            }
        }
    }

    internal companion object {
        const val ANSWER = "com.voltget.android.INSTALLED"
    }
}

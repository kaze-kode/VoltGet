// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.work

import android.Manifest
import android.app.Notification
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import androidx.core.app.NotificationChannelCompat
import androidx.core.app.NotificationCompat
import androidx.core.app.NotificationManagerCompat
import com.voltget.android.MainActivity
import com.voltget.android.R
import com.voltget.android.core.Download
import com.voltget.android.core.Engine
import com.voltget.android.core.State
import com.voltget.android.core.Storage
import com.voltget.android.core.withLatinFigures
import com.voltget.android.ui.EXPIRED
import com.voltget.android.ui.Format
import com.voltget.android.ui.allowance
import com.voltget.android.ui.errorText
import com.voltget.android.ui.kindNameOf
import com.voltget.android.share.ShareWork
import com.voltget.android.ui.restText
import com.voltget.android.ui.waitText
import kotlinx.coroutines.launch

object Notifications {
    const val TRANSFER = 1
    private const val RUNNING = "running"
    private const val FINISHED = "finished"
    private const val FAILED = "failed"
    private const val ALLOWANCE = "allowance"
    private const val ADDED = "added"
    private const val PAUSED = 2
    internal const val DATA = 3
    internal const val UPDATE = 4
    private const val UPDATES = "updates"

    fun createChannels(context: Context) {
        val manager = NotificationManagerCompat.from(context)
        manager.createNotificationChannelsCompat(
            listOf(
                NotificationChannelCompat.Builder(RUNNING, NotificationManagerCompat.IMPORTANCE_LOW).setName(context.getString(R.string.channel_running)).setShowBadge(false).build(),
                NotificationChannelCompat.Builder(FINISHED, NotificationManagerCompat.IMPORTANCE_DEFAULT).setName(context.getString(R.string.channel_finished)).build(),
                NotificationChannelCompat.Builder(FAILED, NotificationManagerCompat.IMPORTANCE_DEFAULT).setName(context.getString(R.string.channel_failed)).build(),
                NotificationChannelCompat.Builder(ALLOWANCE, NotificationManagerCompat.IMPORTANCE_DEFAULT).setName(context.getString(R.string.set_allowance)).build(),
                // What a share to VoltGet became when no window was opened: quiet, it answers what the person just did.
                NotificationChannelCompat.Builder(ADDED, NotificationManagerCompat.IMPORTANCE_LOW).setName(context.getString(R.string.channel_added)).build(),
                NotificationChannelCompat.Builder(UPDATES, NotificationManagerCompat.IMPORTANCE_DEFAULT).setName(context.getString(R.string.updates)).build(),
            ),
        )
    }

    fun transfer(from: Context, s: Transfers.Summary): Notification {
        val context = from.withLatinFigures()
        val one = s.running.singleOrNull()
        val title = when {
            one != null -> one.name
            s.running.isNotEmpty() -> context.resources.getQuantityString(R.plurals.downloading_count, s.running.size, s.running.size) + " · " + Format.rate(context, s.bps)
            Power.rest.value != Power.Rest.None -> context.restText(Power.rest.value)
            s.waiting > 0 -> context.getString(R.string.waiting_for_network_or_slot)
            else -> context.getString(R.string.app_name)
        }
        val builder = NotificationCompat.Builder(context, RUNNING)
            .setSmallIcon(R.drawable.ic_stat_volt)
            .setColor(context.getColor(R.color.volt))
            .setContentTitle(title)
            .setSubText(context.getString(R.string.channel_running))
            .setOngoing(true)
            .setOnlyAlertOnce(true)
            .setSilent(true)
            .setCategory(NotificationCompat.CATEGORY_PROGRESS)
            .setForegroundServiceBehavior(NotificationCompat.FOREGROUND_SERVICE_IMMEDIATE)
            // A lock screen others can read says that something downloads, not what.
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .setContentIntent(open(context, one?.id))
        if (s.running.isNotEmpty()) {
            val rate = Format.rate(context, s.bps)
            // One: how fast, how long and over what (v17). Several: the first of them (r21-share-09); the speed of all is the title's.
            builder.setContentText(
                if (one != null) listOfNotNull(one.etaSecs?.let { context.getString(R.string.rate_and_left, rate, Format.eta(context, it)) } ?: rate, networks(context, one)).joinToString(" · ")
                else s.running.first().let { d -> listOfNotNull(d.name, d.fraction?.let { Format.percent(context, it) }, d.etaSecs?.let { Format.eta(context, it) }).joinToString(" · ") },
            )
            val f = s.fraction
            builder.setProgress(1000, ((f ?: 0f) * 1000).toInt(), f == null)
            builder.addAction(0, context.getString(if (one != null && s.waiting == 0) R.string.pause else R.string.pause_all), Actions.pending(context, Actions.PAUSE_ALL))
            // A live stream may have no end: it is stopped, and what was recorded kept, from here too.
            if (one != null && one.recording) builder.addAction(0, context.getString(R.string.stop_keep), Actions.pending(context, Actions.STOP_KEEP, longArrayOf(one.id)))
        }
        return builder.build()
    }

    /** VoltGet's own update: there is one, it is ready, or it failed. [ready]: it waits for the person after all. */
    fun update(from: Context, u: com.voltget.android.core.Update, ready: Boolean = false) {
        val context = from.withLatinFigures()
        val title = when (if (ready) "ready" else u.notice) {
            "ready" -> R.string.update_ready_title
            "failed" -> R.string.update_failed_title
            else -> R.string.update_available_title
        }
        val open = PendingIntent.getActivity(
            context, UPDATE, Intent(context, MainActivity::class.java).setAction(MainActivity.UPDATE).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        )
        val text = com.voltget.android.ui.title(context, u)
        post(
            context, UPDATE,
            NotificationCompat.Builder(context, UPDATES).setSmallIcon(R.drawable.ic_stat_volt).setColor(context.getColor(R.color.volt))
                .setContentTitle(context.getString(title)).setContentText(text).setStyle(NotificationCompat.BigTextStyle().bigText(text))
                .setAutoCancel(true).setContentIntent(open).addAction(0, context.getString(R.string.update_view), open).build(),
        )
    }

    /** The networks that carry it now: "Wi-Fi + Mobile data". */
    private fun networks(context: Context, d: Download): String? = d.links.filter { it.bps > 0 }
        .map { l -> Engine.adapters.value.firstOrNull { it.id == l.id }?.kind?.let { kindNameOf(context, it) } ?: l.name }
        .filter { it.isNotEmpty() }.distinct().takeIf { it.isNotEmpty() }?.joinToString(" + ")

    /** After "Pause" in the notification: the way back, in the same place. */
    fun paused(from: Context, ids: LongArray) {
        val context = from.withLatinFigures()
        if (ids.isEmpty()) return
        val one = ids.singleOrNull()?.let { Engine.downloads.value[it] }
        val n = NotificationCompat.Builder(context, RUNNING)
            .setSmallIcon(R.drawable.ic_stat_volt).setColor(context.getColor(R.color.volt))
            .setContentTitle(one?.name ?: context.getString(R.string.state_paused))
            .setContentText(if (one != null) context.getString(R.string.state_paused) else context.resources.getQuantityString(R.plurals.downloads_count, ids.size, ids.size))
            .setSilent(true).setAutoCancel(true).setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .setContentIntent(open(context, one?.id))
            .addAction(0, context.getString(R.string.resume), Actions.pending(context, Actions.RESUME, ids))
        post(context, PAUSED, n.build())
    }

    fun cancel(context: Context, id: Int) = NotificationManagerCompat.from(context).cancel(id)
    fun resumed(context: Context) = cancel(context, PAUSED)

    fun finished(from: Context, notice: Engine.Notice) {
        val context = from.withLatinFigures()
        val id: Long
        // What a tap on it does: a whole file opens by itself, anything else is shown in VoltGet.
        var tap: PendingIntent? = null
        val builder = when (notice) {
            // The answer to a press in the window, and said there.
            is Engine.Notice.FilesKept -> return
            is Engine.Notice.Completed -> {
                id = notice.id
                tap = Storage.opening(context, notice.path)?.let { PendingIntent.getActivity(context, 10_000 + id.toInt(), it, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT) }
                val size = Engine.downloads.value[id]?.let { it.total ?: it.done }?.takeIf { it > 0 }?.let { Format.size(context, it) }
                NotificationCompat.Builder(context, FINISHED)
                    .setSubText(context.getString(R.string.channel_finished))
                    .setContentTitle(notice.path.substringAfterLast('/'))
                    .setContentText(listOfNotNull(size, context.getString(if (tap != null) R.string.tap_to_open else R.string.state_completed)).joinToString(" · "))
                    .also { b ->
                        tap?.let { b.addAction(0, context.getString(R.string.open), it) }
                        Storage.sharing(context, notice.path)?.let { b.addAction(0, context.getString(R.string.share), PendingIntent.getActivity(context, 20_000 + id.toInt(), it, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)) }
                    }
            }
            is Engine.Notice.Allowance -> return post(
                context, DATA,
                NotificationCompat.Builder(context, ALLOWANCE).setSmallIcon(R.drawable.ic_stat_volt).setColor(context.getColor(R.color.volt))
                    .setContentTitle(context.getString(if (notice.reached) R.string.allowance_reached else R.string.allowance_near))
                    .setContentText(context.getString(R.string.allowance_used, Format.size(context, notice.used), Format.size(context, notice.limit)))
                    .setStyle(NotificationCompat.BigTextStyle().bigText(context.getString(R.string.allowance_used, Format.size(context, notice.used), Format.size(context, notice.limit)) + "\n" + context.getString(R.string.allowance_explained)))
                    // Only once it is used up, as on its own page: before that nothing is held back.
                    .also { if (notice.reached) it.addAction(0, context.getString(R.string.allowance_more), Actions.pending(context, Actions.ALLOW)) }
                    .setAutoCancel(true).setContentIntent(open(context, null)).build(),
            )
            is Engine.Notice.Failed -> {
                // The engine tries again by itself: nothing for the person to do yet.
                if (Engine.downloads.value[notice.id]?.underWay == true) return
                id = notice.id
                val d = Engine.downloads.value[notice.id]
                val address = notice.error.code in EXPIRED && d?.torrent == null && d?.media != true
                NotificationCompat.Builder(context, FAILED)
                    .setSubText(context.getString(R.string.channel_failed))
                    .setContentTitle(d?.name ?: context.getString(R.string.state_failed))
                    .setContentText(if (address) context.getString(R.string.link_dead) + " · " + context.getString(R.string.row_new_address) else context.errorText(notice.error))
            }
        }
        builder.setSmallIcon(R.drawable.ic_stat_volt)
            .setColor(context.getColor(R.color.volt))
            .setAutoCancel(true)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .setContentIntent(tap ?: open(context, id))
        post(context, 1000 + id.toInt(), builder.build())
    }

    // ── shares ("When a link is shared") ────────────────────────────────────────────────────────────────────────────

    private fun sharedId(share: String) = 5000 + (share.hashCode() and 0x3ff)

    fun cancelShared(context: Context, share: String) = cancel(context, sharedId(share))

    /** One line: what was added, whether it started or why it waits, and what was left out. */
    fun addedText(from: Context, a: ShareWork.Outcome.Added): String {
        val context = from.withLatinFigures()
        val r = context.resources
        val first = a.ids.firstOrNull()?.let { Engine.downloads.value[it] }
        val parts = ArrayList<String>()
        when {
            a.ids.isEmpty() && a.duplicates > 0 && a.failed == null -> parts += context.getString(R.string.share_none_new)
            a.ids.isEmpty() -> {}
            a.waiting != null -> parts += context.getString(R.string.share_waits, context.waitText(a.waiting))
            a.item.start -> parts += context.getString(R.string.share_started)
            else -> parts += context.getString(R.string.share_added)
        }
        if (a.ids.isNotEmpty() && a.duplicates > 0) parts += r.getQuantityString(R.plurals.share_known, a.duplicates, a.duplicates)
        a.failed?.let { parts += context.getString(R.string.share_refused, it) }
        val what = if (a.ids.size > 1) r.getQuantityString(R.plurals.share_added_count, a.ids.size, a.ids.size) else first?.name?.takeIf { it.isNotEmpty() }
        return listOfNotNull(what, parts.joinToString(" · ")).filter { it.isNotEmpty() }.joinToString(": ")
    }

    /** The same in two: what it is now and of what, then why it waits, how large it is, or which ones they are (r21-share-09). */
    private fun addedParts(context: Context, a: ShareWork.Outcome.Added): Pair<String, String> {
        val r = context.resources
        val all = a.ids.mapNotNull { Engine.downloads.value[it] }
        val state = context.getString(if (a.ids.isEmpty()) R.string.channel_added else if (a.item.start && a.waiting == null) R.string.share_started else R.string.share_added)
        val known = if (a.ids.isNotEmpty() && a.duplicates > 0) r.getQuantityString(R.plurals.share_known, a.duplicates, a.duplicates) else null
        val names = all.map { it.name }.filter { it.isNotEmpty() }
        val title = if (a.ids.size > 1) r.getQuantityString(R.plurals.share_added_count, a.ids.size, a.ids.size) else listOfNotNull(state, names.firstOrNull()).joinToString(" · ")
        val text = listOfNotNull(
            a.waiting?.takeIf { a.ids.isNotEmpty() }?.let { context.waitText(it) },
            if (a.ids.size > 1) names.take(3).joinToString(", ") + (if (names.size > 3) ", …" else "") else all.firstOrNull()?.total?.let { Format.size(context, it) },
            known, a.failed?.takeIf { a.ids.isNotEmpty() }?.let { context.getString(R.string.share_refused, it) },
        ).filter { it.isNotEmpty() }.joinToString(" · ")
        return title to text.ifEmpty { if (a.ids.isEmpty()) addedText(context, a) else "" }
    }

    /** Added, waiting for the person (web pages), or to be looked at in the add sheet. */
    fun shared(from: Context, outcome: ShareWork.Outcome) {
        val context = from.withLatinFigures()
        val share = outcome.item.id
        val b = NotificationCompat.Builder(context, ADDED).setSmallIcon(R.drawable.ic_stat_volt).setColor(context.getColor(R.color.volt))
            .setAutoCancel(true).setVisibility(NotificationCompat.VISIBILITY_PRIVATE).setCategory(NotificationCompat.CATEGORY_STATUS)
            .setSubText(context.getString(R.string.channel_added))
        when (outcome) {
            is ShareWork.Outcome.Added -> {
                val one = outcome.ids.singleOrNull()
                val (title, text) = addedParts(context, outcome)
                b.setContentTitle(title)
                    .setContentText(text)
                    .setStyle(NotificationCompat.BigTextStyle().bigText(text))
                    .setContentIntent(open(context, one))
                if (outcome.ids.isNotEmpty()) {
                    b.addAction(0, context.getString(R.string.open), open(context, one))
                    b.addAction(0, context.getString(R.string.undo), Actions.pending(context, Actions.UNDO, outcome.ids.toLongArray(), share))
                    if (outcome.waiting == "quota") b.addAction(0, context.getString(R.string.allowance_more), Actions.pending(context, Actions.ALLOW))
                }
            }
            is ShareWork.Outcome.Pages -> {
                outcome.added?.let { shared(context, it.copy(item = it.item.copy(id = it.item.id + "+"))) }
                val pages = outcome.item.links
                b.setContentTitle(if (pages.size == 1) context.getString(R.string.web_page_title) else context.resources.getQuantityString(R.plurals.web_pages_title, pages.size, pages.size))
                    .setContentText(pages.first())
                    .setContentIntent(kept(context, share))
                if (pages.size == 1) b.addAction(0, context.getString(R.string.web_page_open), browse(context, share, pages.first()))
                b.addAction(0, context.getString(if (pages.size == 1) R.string.web_page_anyway else R.string.web_pages_anyway), Actions.pending(context, Actions.ANYWAY, null, share))
            }
            is ShareWork.Outcome.Ask -> b.setContentTitle(context.getString(R.string.share_check_title)).setContentText(outcome.item.reason)
                .setStyle(NotificationCompat.BigTextStyle().bigText(outcome.item.reason)).setContentIntent(kept(context, share))
            is ShareWork.Outcome.Later -> b.setContentTitle(context.getString(R.string.share_target)).setContentText(outcome.item.reason ?: context.waitText("offline")).setContentIntent(open(context, null))
        }
        post(context, sharedId(share), b.build())
    }

    /** VoltGet, opened on a kept share: the web page question, or the add sheet. */
    private fun kept(context: Context, share: String): PendingIntent = PendingIntent.getActivity(
        context, sharedId(share),
        Intent(context, MainActivity::class.java).setAction(MainActivity.KEPT).putExtra(MainActivity.SHARE, share).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )

    private fun browse(context: Context, share: String, url: String): PendingIntent = PendingIntent.getActivity(
        context, sharedId(share) + 1,
        Intent(context, MainActivity::class.java).setAction(MainActivity.BROWSE).putExtra(MainActivity.URL, url).putExtra(MainActivity.SHARE, share).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )

    fun allowed(context: Context) =
        Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU || context.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) == PackageManager.PERMISSION_GRANTED

    @Suppress("MissingPermission")
    fun post(context: Context, id: Int, n: Notification) {
        if (allowed(context)) NotificationManagerCompat.from(context).notify(id, n)
    }

    private fun open(context: Context, id: Long?): PendingIntent = PendingIntent.getActivity(
        context,
        id?.toInt() ?: 0,
        Intent(context, MainActivity::class.java).setAction(MainActivity.SHOW).putExtra(MainActivity.ID, id ?: -1L).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )
}

/** The notification's buttons. Not exported: only VoltGet's own notification can send these. */
class Actions : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action !in setOf(PAUSE_ALL, STOP_KEEP, RESUME, UNDO, ANYWAY, ALLOW)) return
        val result = goAsync()
        Engine.scope.launch {
            try {
                Engine.ready()
                val share = intent.getStringExtra(SHARE)
                if (intent.action == UNDO) {
                    share?.let { Notifications.cancelShared(context, it) }
                    ShareWork.undo(intent.getLongArrayExtra(IDS) ?: longArrayOf())
                } else if (intent.action == ANYWAY) {
                    if (share != null) ShareWork.anyway(context.applicationContext, share)
                } else if (intent.action == ALLOW) {
                    allowance()?.takeIf { it.exhausted }?.let { Engine.call("allow_quota_overrun", "quota_id" to it.id) }
                    Notifications.cancel(context, Notifications.DATA)
                } else if (intent.action == PAUSE_ALL) {
                    val ids = Engine.downloads.value.values.filter { it.underWay }.map { it.id }.toLongArray()
                    Engine.call("pause_all")
                    Notifications.paused(context, ids)
                } else if (intent.action == STOP_KEEP) {
                    for (id in intent.getLongArrayExtra(IDS) ?: longArrayOf()) Engine.call("stop_capture", "id" to id)
                } else {
                    Notifications.resumed(context)
                    for (id in intent.getLongArrayExtra(IDS) ?: longArrayOf()) if (Engine.downloads.value[id]?.state == State.Paused) Engine.call("resume", "id" to id)
                }
            } catch (e: Exception) {
                android.util.Log.w("VoltGet", "The notification's button failed", e)
            } finally {
                result.finish()
            }
        }
    }

    companion object {
        const val PAUSE_ALL = "com.voltget.android.PAUSE_ALL"

        /** The one live recording under way is ended and kept. */
        const val STOP_KEEP = "com.voltget.android.STOP_KEEP"

        const val RESUME = "com.voltget.android.RESUME"

        /** A share's additions taken back; a share's web pages downloaded after all. */
        const val UNDO = "com.voltget.android.UNDO"
        const val ANYWAY = "com.voltget.android.ANYWAY"

        /** "Allow more until then", when the allowance is used up: the same as on its page. */
        const val ALLOW = "com.voltget.android.ALLOW"
        private const val IDS = "ids"
        private const val SHARE = "share"

        /** One for each share ([share]): the buttons of two shares must not answer for each other. */
        fun pending(context: Context, action: String, ids: LongArray? = null, share: String? = null): PendingIntent =
            PendingIntent.getBroadcast(context, share?.hashCode() ?: 0, intent(context, action).putExtra(IDS, ids).putExtra(SHARE, share), PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)

        fun intent(context: Context, action: String): Intent = Intent(context, Actions::class.java).setAction(action)
    }
}

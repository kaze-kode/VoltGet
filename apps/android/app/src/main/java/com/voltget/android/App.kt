// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.app.Application
import android.content.Intent
import androidx.core.content.pm.ShortcutInfoCompat
import androidx.core.content.pm.ShortcutManagerCompat
import androidx.core.graphics.drawable.IconCompat
import com.voltget.android.core.Engine
import com.voltget.android.core.Storage
import com.voltget.android.share.ShareWork
import com.voltget.android.ui.refusal
import com.voltget.android.work.Alarms
import com.voltget.android.work.Notifications
import com.voltget.android.work.Power
import com.voltget.android.work.Transfers
import com.voltget.android.work.Updates
import kotlinx.coroutines.launch

class App : Application() {
    override fun onCreate() {
        super.onCreate()
        Notifications.createChannels(this)
        Power.watch(this)
        Engine.start(this)
        Transfers.watch(this)
        Alarms.watch(this)
        Updates.watch(this)
        // A share accepted before the process ended, and not yet in the engine's list.
        ShareWork.explain = { context, e -> context.refusal(e) }
        ShareWork.takeUpLater(this)
        Engine.scope.launch {
            Engine.notices.collect { notice ->
                if (notice is Engine.Notice.Completed) Storage.announce(this@App, notice.path)
                Notifications.finished(this@App, notice)
                if (notice is Engine.Notice.Completed) Engine.scope.launch { Updates.quiet(this@App) }
            }
        }
        Engine.scope.launch { runCatching { shortcuts() } }
    }

    /** On the app's icon, pressed for long. From code: in a resource file the package would be one for every build. */
    private fun shortcuts() {
        fun one(id: String, label: Int, icon: Int, action: String) = ShortcutInfoCompat.Builder(this, id)
            .setShortLabel(getString(label)).setIcon(IconCompat.createWithResource(this, icon))
            .setIntent(Intent(this, MainActivity::class.java).setAction(action)).build()
        ShortcutManagerCompat.setDynamicShortcuts(
            this,
            listOf(
                one("paste", R.string.paste_link, R.drawable.ic_shortcut_paste, MainActivity.PASTE),
                one("browser", R.string.nav_browser, R.drawable.ic_shortcut_browser, MainActivity.BROWSE),
            ),
        )
    }
}

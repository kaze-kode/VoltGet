// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.work

import android.annotation.SuppressLint
import android.app.PendingIntent
import android.content.Intent
import android.os.Build
import android.service.quicksettings.Tile
import android.service.quicksettings.TileService
import com.voltget.android.MainActivity
import com.voltget.android.R
import com.voltget.android.core.Engine
import com.voltget.android.core.withLatinFigures
import com.voltget.android.ui.Format
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.FlowPreview
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.flow.sample
import kotlinx.coroutines.launch

/** In the quick settings: how many run, and the speed now. A tap pauses everything, or opens VoltGet when nothing runs. */
class SpeedTile : TileService() {
    private var watching: Job? = null

    @OptIn(FlowPreview::class)
    override fun onStartListening() {
        show(Transfers.summary(Engine.downloads.value.values))
        watching = CoroutineScope(Dispatchers.Main).launch { Engine.downloads.map { Transfers.summary(it.values) }.sample(1000).collect(::show) }
    }

    override fun onStopListening() {
        watching?.cancel()
    }

    private fun show(s: Transfers.Summary) {
        val tile = qsTile ?: return
        tile.state = if (s.running.isEmpty()) Tile.STATE_INACTIVE else Tile.STATE_ACTIVE
        tile.label = getString(R.string.app_name)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) tile.subtitle = if (s.running.isEmpty()) null else withLatinFigures().let { c -> c.resources.getQuantityString(R.plurals.overview_running, s.running.size, s.running.size) + " · " + Format.rate(c, s.bps) }
        tile.contentDescription = getString(if (s.running.isEmpty()) R.string.tile_open else R.string.pause_all)
        tile.updateTile()
    }

    /** The old form is for Android 13 and before, where the new one does not exist. */
    @SuppressLint("StartActivityAndCollapseDeprecated")
    override fun onClick() {
        if (Transfers.summary(Engine.downloads.value.values).running.isNotEmpty()) return sendBroadcast(Actions.intent(this, Actions.PAUSE_ALL))
        val open = Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.UPSIDE_DOWN_CAKE) startActivityAndCollapse(PendingIntent.getActivity(this, 0, open, PendingIntent.FLAG_IMMUTABLE))
        else @Suppress("DEPRECATION") startActivityAndCollapse(open)
    }
}

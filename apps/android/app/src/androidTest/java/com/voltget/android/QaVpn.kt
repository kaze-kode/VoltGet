// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.content.Intent
import android.net.VpnService
import android.os.ParcelFileDescriptor
import android.util.Log

/**
 * A VPN as Android sees one, through which nothing goes: only a private range is routed to it, the rest takes the
 * network below. Every app's default network is then the VPN, which is what a transfer job must be able to start on.
 */
class QaVpn : VpnService() {
    private var tunnel: ParcelFileDescriptor? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        prepare(this) // The consent under-vpn.sh gave counts from here on.
        tunnel = Builder().setSession("test").addAddress("10.99.0.2", 32).addRoute("10.99.0.0", 24).establish()
        Log.i("VoltGet", "The test's VPN is ${if (tunnel == null) "refused" else "up"}")
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        tunnel?.close()
        super.onDestroy()
    }
}

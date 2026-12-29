// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import android.content.Context
import android.net.ConnectivityManager
import android.net.LinkProperties
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.util.Log
import com.voltget.android.work.Power
import org.json.JSONArray
import org.json.JSONObject
import java.net.NetworkInterface

/**
 * Tells the engine which networks the device has, and asks for mobile data beside Wi-Fi when the person turned that on.
 *
 * The engine cannot ask Android itself (`voltget_core::android`), so every change is passed on as a whole list.
 */
internal class Networks(private val context: Context, private val publish: (String) -> Unit) {
    private class Known {
        var caps: NetworkCapabilities? = null
        var link: LinkProperties? = null
    }

    private val manager = context.getSystemService(ConnectivityManager::class.java)
    private val known = LinkedHashMap<Network, Known>()
    private var default: Network? = null
    private var last: String? = null
    private var extra: ConnectivityManager.NetworkCallback? = null

    private inner class Watch(private val isDefault: Boolean) : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = change {
            if (isDefault) default = network
            known.getOrPut(network) { Known() }
        }

        override fun onCapabilitiesChanged(network: Network, caps: NetworkCapabilities) = change {
            if (isDefault) default = network
            known.getOrPut(network) { Known() }.caps = caps
        }

        override fun onLinkPropertiesChanged(network: Network, link: LinkProperties) = change {
            known.getOrPut(network) { Known() }.link = link
        }

        override fun onLost(network: Network) = change {
            if (default == network) default = null
            // The default callback says a network stopped being the default, not that it went.
            if (!isDefault) known.remove(network)
        }
    }

    fun start() {
        // A request leaves VPNs out unless told otherwise, and the engine has to know of one: it then uses nothing else.
        val every = NetworkRequest.Builder()
            .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
            .removeCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN)
            .build()
        // What is there now, at once: a download resumed at start must not find an empty list.
        synchronized(this) {
            default = manager.activeNetwork
            default?.let { n ->
                known[n] = Known().apply {
                    caps = manager.getNetworkCapabilities(n)
                    link = manager.getLinkProperties(n)
                }
            }
        }
        change { }
        manager.registerNetworkCallback(every, Watch(false))
        manager.registerDefaultNetworkCallback(Watch(true))
    }

    /** Hold mobile data up beside Wi-Fi (Android turns it off otherwise) while [on]. */
    @Synchronized
    fun holdMobileData(on: Boolean) {
        val held = extra
        if (on && held == null) {
            val request = NetworkRequest.Builder()
                .addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
                .addTransportType(NetworkCapabilities.TRANSPORT_CELLULAR)
                .build()
            // The general callback reports the network; this one only keeps it wanted.
            val callback = ConnectivityManager.NetworkCallback()
            try {
                manager.requestNetwork(request, callback)
                extra = callback
            } catch (e: RuntimeException) {
                Log.w("VoltGet", "Mobile data could not be asked for: ${e.javaClass.simpleName}")
            }
        } else if (!on && held != null) {
            manager.unregisterNetworkCallback(held)
            extra = null
        }
    }

    fun tellAgain() = change { }

    private inline fun change(edit: () -> Unit) {
        val json = synchronized(this) {
            edit()
            val list = describe()
            if (list == last) return
            last = list
            list
        }
        publish(json)
    }

    companion object {
        /**
         * Whether the engine must not take a network by itself. Beside the phone's own choice one is only for who asked
         * for both: many phones keep mobile data up beside Wi-Fi, and an unlimited plan calls it unmetered.
         */
        fun held(metered: Boolean, isDefault: Boolean, both: Boolean) = metered || (!both && !isDefault)
    }

    private fun describe(): String {
        val out = JSONArray()
        val both = Prefs.of(context).bothNetworks
        // Resting for the battery's sake: to the engine, no network is there.
        if (Power.rest.value != Power.Rest.None) return out.toString()
        // The phone's own choice first: the engine takes the first where it may use only one that costs.
        for ((network, k) in known.entries.sortedBy { it.key != default }) {
            val caps = k.caps ?: continue
            val link = k.link ?: continue
            val name = link.interfaceName ?: continue
            // 0 where Java is not told (some emulators): the engine then asks the system itself.
            val index = runCatching { NetworkInterface.getByName(name)?.index }.getOrNull() ?: 0
            // A network the device keeps for itself (a carrier's own services) is not the app's to use.
            if (!caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_RESTRICTED)) continue
            out.put(
                JSONObject()
                    .put("handle", network.networkHandle)
                    .put("ifIndex", index)
                    .put("interface", name)
                    .put(
                        "transport",
                        when {
                            caps.hasTransport(NetworkCapabilities.TRANSPORT_VPN) -> "vpn"
                            caps.hasTransport(NetworkCapabilities.TRANSPORT_WIFI) -> "wifi"
                            caps.hasTransport(NetworkCapabilities.TRANSPORT_CELLULAR) -> "cellular"
                            caps.hasTransport(NetworkCapabilities.TRANSPORT_ETHERNET) -> "ethernet"
                            else -> "other"
                        },
                    )
                    .put("addresses", JSONArray(link.linkAddresses.mapNotNull { it.address.hostAddress?.substringBefore('%') }))
                    .put("dns", JSONArray(link.dnsServers.mapNotNull { it.hostAddress?.substringBefore('%') }))
                    .put(
                        "internet",
                        caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) &&
                            !caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_CAPTIVE_PORTAL),
                    )
                    .put("metered", held(!caps.hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_METERED), network == default, both))
                    .put("isDefault", network == default)
                    .put("downstreamKbps", caps.linkDownstreamBandwidthKbps.takeIf { it > 0 } ?: JSONObject.NULL),
            )
        }
        return out.toString()
    }
}

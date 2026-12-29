// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import android.content.Context

/** The Rust engine's door (`crates/voltget-android`). Only [Engine] uses it. */
internal object Native {
    init {
        System.loadLibrary("voltget")
    }

    /** Called from the engine's own threads. Must return quickly and must not throw. */
    interface Listener {
        fun onEvents(json: String)
        fun onResult(call: Long, ok: Boolean, json: String)

        /** Copy or read tracks ([MediaTool]): on a thread that may wait, for as long as it takes. */
        fun onMedia(job: Long, json: String): String
    }

    @JvmStatic external fun init(context: Context, listener: Listener)
    @JvmStatic external fun start(config: String, key: ByteArray?, call: Long)
    @JvmStatic external fun setNetworks(json: String)
    @JvmStatic external fun call(method: String, args: String, call: Long)
    @JvmStatic external fun shutdown(call: Long)

    /** Whether the engine wants the copy it asked for to stop. */
    @JvmStatic external fun mediaStopped(job: Long): Boolean
}

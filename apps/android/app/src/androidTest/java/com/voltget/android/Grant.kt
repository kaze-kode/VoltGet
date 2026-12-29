// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android

import android.os.Build
import android.os.ParcelFileDescriptor
import androidx.test.platform.app.InstrumentationRegistry

/** What a person allows at the first download, on whichever Android this is. */
fun allowEverything() {
    val instrumentation = InstrumentationRegistry.getInstrumentation()
    val permissions = when {
        Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU -> listOf("android.permission.POST_NOTIFICATIONS")
        Build.VERSION.SDK_INT < Build.VERSION_CODES.R -> listOf("android.permission.READ_EXTERNAL_STORAGE", "android.permission.WRITE_EXTERNAL_STORAGE")
        else -> return
    }
    for (p in permissions) {
        val out = instrumentation.uiAutomation.executeShellCommand("pm grant ${instrumentation.targetContext.packageName} $p")
        // Read to its end: the command has finished then.
        ParcelFileDescriptor.AutoCloseInputStream(out).use { it.readBytes() }
    }
}

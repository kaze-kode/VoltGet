// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class NetworksTest {
    @Test
    fun anUnmeteredPlanIsNoLeaveToUseMobileDataBesideWifi() {
        assertTrue(Networks.held(metered = false, isDefault = false, both = false))
        assertFalse(Networks.held(metered = false, isDefault = false, both = true))
    }

    @Test
    fun thePhonesOwnChoiceIsWhatAndroidSaysItIs() {
        for (both in listOf(false, true)) {
            assertFalse(Networks.held(metered = false, isDefault = true, both = both))
            assertTrue(Networks.held(metered = true, isDefault = true, both = both))
        }
        assertTrue(Networks.held(metered = true, isDefault = false, both = true))
    }
}

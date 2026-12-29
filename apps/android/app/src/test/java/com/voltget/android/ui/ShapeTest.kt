// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import androidx.compose.ui.unit.dp
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/** How each window of round 2.1 is divided (heights without the status bar). */
class ShapeTest {
    @Test
    fun anUprightPhoneHasTheFullRailAndTheInspectorUnderTheList() {
        val s = shapeOf(411.dp, 867.dp)
        assertNull(s.pane)
        assertFalse(s.reduced || s.low || s.panel)
    }

    @Test
    fun aSmallPhoneHasTheReducedRail() = assertTrue(shapeOf(320.dp, 616.dp).reduced)

    @Test
    fun aPhoneOnItsSideHasTheInspectorBesideTheList() {
        val s = shapeOf(867.dp, 387.dp)
        assertTrue(s.low && s.reduced)
        assertEquals(330.dp, s.pane)
    }

    @Test
    fun anUnfoldedPhoneIsDividedAtItsHinge() = assertEquals(388.dp, shapeOf(776.dp, 824.dp).pane)

    @Test
    fun aTabletHasTheLabelledPanelLyingAndTheRailUpright() {
        assertTrue(shapeOf(1280.dp, 776.dp).run { panel && pane == 380.dp })
        val upright = shapeOf(800.dp, 1256.dp)
        assertNull(upright.pane)
        assertTrue(upright.wide && !upright.panel)
    }

    @Test
    fun theListKeepsTheWidthOfAPhoneBesideAPane() {
        for (w in 320..1600 step 8) for (h in listOf(360, 640, 800, 1200)) {
            val s = shapeOf(w.dp, h.dp)
            val list = w.dp - s.rail - (s.pane ?: 0.dp)
            assertTrue("$w x $h: $list", list >= 240.dp)
            assertNotNull(s)
        }
    }
}

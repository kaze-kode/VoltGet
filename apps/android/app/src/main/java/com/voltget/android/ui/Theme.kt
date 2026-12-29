// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.ui

import android.content.Context
import android.graphics.Typeface
import android.os.Build
import androidx.annotation.RequiresApi
import androidx.compose.foundation.isSystemInDarkTheme
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.ColorScheme
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Shapes
import androidx.compose.material3.Typography
import androidx.compose.material3.darkColorScheme
import androidx.compose.material3.lightColorScheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.Immutable
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.font.AndroidFont
import androidx.compose.ui.text.font.Font
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontLoadingStrategy
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontVariation
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.compose.ui.text.style.LineHeightStyle
import androidx.compose.ui.unit.em
import androidx.compose.ui.unit.sp
import com.voltget.android.R

/**
 * What Material has no role for. Values: Design/tokens/android.tokens.json (round 2.1, approved 2026-12-17), the
 * Android-only tokens. The desktop apps keep voltget.tokens.json; nothing here is shared with them but the yellow.
 */
@Immutable
data class Volt(
    /** The yellow as text or a thin mark: darkened on the light theme, where the yellow itself cannot be read. */
    val accentText: Color,
    val ok: Color,
    val warn: Color,
    val error: Color,
    val info: Color,
    val okMark: Color,
    val warnMark: Color,
    val errorMark: Color,
    /** Blocks not yet written. */
    val track: Color,
    /** Blocks written. */
    val committed: Color,
    /** Blocks of a download that is not moving (waiting, paused, failed). */
    val held: Color,
    /** The tick where a connection writes now. */
    val writing: Color,
    /** The light theme's edge around yellow blocks, which alone are 1.1:1 on the light track. */
    val edge: Color,
    val panel: Color,
    val raised: Color,
    val selected: Color,
    val subtle: Color,
    val flowPrimary: Color,
    val flowSecondary: Color,
    val flowTrunk: Color,
    val flowIdle: Color,
    val textTertiary: Color,
    val disabled: Color,
    /** The edge of a sheet, and between panes. */
    val strong: Color,
    /** A menu over a sheet. */
    val menu: Color,
    val input: Color,
    /** Volt Flow's axis. */
    val grid: Color,
    /** The yellow as an icon's stroke, and the edge of a yellow button. */
    val accentEdge: Color,
    val infoMark: Color,
)

private val Yellow = Color(0xFFFFD60A)
private val Ink = Color(0xFF111214)

private val darkVolt = Volt(
    accentText = Yellow, ok = Color(0xFF4ADE80), warn = Color(0xFFFF9F43), error = Color(0xFFFF6B6B), info = Color(0xFF7AB0FF),
    okMark = Color(0xFF34C26A), warnMark = Color(0xFFF28C28), errorMark = Color(0xFFF0484F),
    track = Color(0xFF2A2C31), committed = Yellow, held = Color(0xFF7A7D84), writing = Ink, edge = Color.Transparent,
    panel = Color(0xFF151619), raised = Color(0xFF1C1D21), selected = Color(0xFF26282C), subtle = Color(0xFF1F2024),
    flowPrimary = Yellow, flowSecondary = Color(0xFF6E7178), flowTrunk = Yellow, flowIdle = Color(0xFF3A3C42), textTertiary = Color(0xFF8F9299),
    disabled = Color(0xFF55575D), strong = Color(0xFF3A3C42), menu = Color(0xFF24262A), input = Color(0xFF0E0F11), grid = Color(0x12FFFFFF), accentEdge = Yellow, infoMark = Color(0xFF5B9BFF),
)
private val lightVolt = Volt(
    accentText = Color(0xFF735A00), ok = Color(0xFF13703A), warn = Color(0xFF9A4F00), error = Color(0xFFBD2229), info = Color(0xFF1D5BB8),
    okMark = Color(0xFF188A44), warnMark = Color(0xFFB45F00), errorMark = Color(0xFFDC2F36),
    track = Color(0xFFE2E2DE), committed = Yellow, held = Color(0xFF7E7E79), writing = Ink, edge = Color(0xFF8C6C00),
    panel = Color(0xFFECECE9), raised = Color.White, selected = Color(0xFFE6E6E2), subtle = Color(0xFFE7E7E3),
    flowPrimary = Color(0xFFD9B200), flowSecondary = Color(0xFF8F908C), flowTrunk = Color(0xFF8C6C00), flowIdle = Color(0xFFC9C9C4), textTertiary = Color(0xFF5E6067),
    disabled = Color(0xFFA8A9A6), strong = Color(0xFFDCDCD8), menu = Color.White, input = Color.White, grid = Color(0x1416171A), accentEdge = Color(0xFF8C6C00), infoMark = Color(0xFF2F6FD6),
)

// The tokens' platform mapping: primary = accent.fill, background/surface = surface.bg, surfaceContainerLow = panel,
// surfaceContainer = raised, surfaceContainerHighest = raised-2, outline = border.control, outlineVariant = border.default,
// secondaryContainer = selected.
private val dark = darkColorScheme(
    primary = Yellow, onPrimary = Ink, primaryContainer = Color(0xFF2E2A12), onPrimaryContainer = Yellow,
    secondary = Color(0xFFB5B7BC), onSecondary = Ink, secondaryContainer = Color(0xFF26282C), onSecondaryContainer = Color(0xFFF4F4F5),
    tertiary = Yellow, onTertiary = Ink,
    background = Color(0xFF0E0F11), onBackground = Color(0xFFF4F4F5), surface = Color(0xFF0E0F11), onSurface = Color(0xFFF4F4F5),
    surfaceVariant = Color(0xFF1C1D21), onSurfaceVariant = Color(0xFFB5B7BC), surfaceTint = Color.Transparent,
    surfaceContainerLowest = Color(0xFF0E0F11), surfaceContainerLow = Color(0xFF151619), surfaceContainer = Color(0xFF1C1D21), surfaceContainerHigh = Color(0xFF1C1D21), surfaceContainerHighest = Color(0xFF24262A),
    outline = Color(0xFF75787F), outlineVariant = Color(0xFF2A2C31), error = Color(0xFFFF6B6B), onError = Ink,
    inverseSurface = Color(0xFFF4F4F5), inverseOnSurface = Ink, inversePrimary = Color(0xFF735A00), scrim = Color(0xA3000000),
)

private val light = lightColorScheme(
    primary = Yellow, onPrimary = Ink, primaryContainer = Color(0xFFFFF3B0), onPrimaryContainer = Ink,
    secondary = Color(0xFF4A4C52), onSecondary = Color.White, secondaryContainer = Color(0xFFE6E6E2), onSecondaryContainer = Color(0xFF16171A),
    tertiary = Color(0xFF735A00), onTertiary = Color.White,
    background = Color(0xFFF5F5F3), onBackground = Color(0xFF16171A), surface = Color(0xFFF5F5F3), onSurface = Color(0xFF16171A),
    surfaceVariant = Color(0xFFECECE9), onSurfaceVariant = Color(0xFF4A4C52), surfaceTint = Color.Transparent,
    surfaceContainerLowest = Color.White, surfaceContainerLow = Color(0xFFECECE9), surfaceContainer = Color.White, surfaceContainerHigh = Color.White, surfaceContainerHighest = Color.White,
    outline = Color(0xFF7B7C80), outlineVariant = Color(0xFFDCDCD8), error = Color(0xFFBD2229), onError = Color.White,
    inverseSurface = Color(0xFF16171A), inverseOnSurface = Color(0xFFF4F4F5), inversePrimary = Yellow, scrim = Color(0x5216171A),
)

private fun inter(weight: Int): Font =
    if (Build.VERSION.SDK_INT >= 29) Weighted(FontWeight(weight)) else Font(R.font.inter, FontWeight(weight), variationSettings = FontVariation.Settings(FontVariation.weight(weight)))

/** IBM Plex Sans Arabic in the weight nearest to [w]: it comes in 400, 500, 600 and 700 only. */
private fun plex(w: Int) = when {
    w < 450 -> R.font.plex_arabic_400
    w < 550 -> R.font.plex_arabic_500
    w < 650 -> R.font.plex_arabic_600
    else -> R.font.plex_arabic_700
}

/**
 * Inter in one weight, made so that Android knows the weight, with IBM Plex Sans Arabic for Arabic and Persian letters.
 * What neither has (Hindi, Chinese, Japanese, Korean) comes from the system's fonts. Before Android 10 there is no
 * custom fallback: Arabic then comes from the system's Arabic font.
 */
@RequiresApi(29)
private class Weighted(override val weight: FontWeight) : AndroidFont(FontLoadingStrategy.Blocking, Loader, FontVariation.Settings()) {
    override val style = FontStyle.Normal

    private object Loader : TypefaceLoader {
        override fun loadBlocking(context: Context, font: AndroidFont): Typeface {
            val w = font.weight.weight
            val one = android.graphics.fonts.Font.Builder(context.resources, R.font.inter).setWeight(w).setFontVariationSettings("'wght' $w").build()
            val arabic = android.graphics.fonts.Font.Builder(context.resources, plex(w)).setWeight(w).build()
            return Typeface.CustomFallbackBuilder(android.graphics.fonts.FontFamily.Builder(one).build())
                .addCustomFallback(android.graphics.fonts.FontFamily.Builder(arabic).build())
                .setStyle(android.graphics.fonts.FontStyle(w, android.graphics.fonts.FontStyle.FONT_SLANT_UPRIGHT))
                .setSystemFallback("sans-serif")
                .build()
        }

        override suspend fun awaitLoad(context: Context, font: AndroidFont) = loadBlocking(context, font)
    }
}

/** Inter, with IBM Plex Sans Arabic for what Inter has no letters for (Android 10 and later). */
val Inter = FontFamily(inter(400), inter(500), inter(600), inter(650), inter(700))

/** A whole line's height around the letters, the first and the last line too: as the design measures. */
private val whole = LineHeightStyle(LineHeightStyle.Alignment.Center, LineHeightStyle.Trim.None)

private fun text(size: Int, line: Int, weight: Int, spacing: Double = 0.0) =
    TextStyle(fontFamily = Inter, fontWeight = FontWeight(weight), fontSize = size.sp, lineHeight = line.sp, letterSpacing = spacing.sp, lineHeightStyle = whole)

/** The exact sizes of the approved round 2.1 drawings (Design/android-redesign/r2/src/r21.js): [spacing] in em, as there. */
fun r21(size: Double, line: Double, weight: Int = 400, spacing: Double = 0.0) =
    TextStyle(fontFamily = Inter, fontWeight = FontWeight(weight), fontSize = size.sp, lineHeight = line.sp, letterSpacing = spacing.em, lineHeightStyle = whole, fontFeatureSettings = "tnum")

object Type21 {
    val page = r21(20.0, 24.0, 650, -.015)
    val name = r21(15.0, 20.0, 600)
    val head = r21(16.0, 21.0, 650)
    val setting = r21(15.5, 21.0, 600)
    val value = r21(13.5, 18.0)
    val button = r21(14.0, 20.0, 600)
    val small = r21(13.0, 18.0)
    val tiny = r21(12.5, 16.0)
    val note = r21(12.0, 16.0)
    val text = r21(14.0, 20.0)
}

// Roles of the Android tokens (font.role): figure-xl, figure, title-lg, title, title-sm, body, body-sm, label, caption.
private val typography = Typography(
    displayLarge = text(56, 60, 600, -1.6), displayMedium = text(44, 48, 600, -1.2), displaySmall = text(34, 38, 600, -0.8),
    headlineLarge = text(28, 34, 600, -0.5), headlineMedium = text(24, 28, 600, -0.4), headlineSmall = text(22, 28, 600, -0.3),
    titleLarge = text(22, 28, 600, -0.3), titleMedium = text(18, 24, 600, -0.1), titleSmall = text(15, 20, 600),
    bodyLarge = text(15, 22, 400), bodyMedium = text(14, 20, 400), bodySmall = text(13, 18, 400),
    labelLarge = text(14, 20, 600), labelMedium = text(12, 16, 500), labelSmall = text(11, 14, 600, 0.6),
)

/** Figures of one width, so that a number that changes does not shake. */
val TextStyle.tabular get() = copy(fontFeatureSettings = "tnum")

val LocalVolt = staticCompositionLocalOf { darkVolt }
val volt: Volt @Composable get() = LocalVolt.current
val colors: ColorScheme @Composable get() = MaterialTheme.colorScheme
val type: Typography @Composable get() = MaterialTheme.typography

@Composable
fun isDark(theme: String) = when (theme) {
    "dark" -> true
    "light" -> false
    else -> isSystemInDarkTheme()
}

@Composable
fun VoltGetTheme(theme: String, content: @Composable () -> Unit) {
    val night = isDark(theme)
    CompositionLocalProvider(LocalVolt provides if (night) darkVolt else lightVolt) {
        MaterialTheme(
            colorScheme = if (night) dark else light,
            typography = typography,
            shapes = Shapes(RoundedCornerShape(2.dp), RoundedCornerShape(4.dp), RoundedCornerShape(6.dp), RoundedCornerShape(8.dp), RoundedCornerShape(12.dp)),
            content = content,
        )
    }
}

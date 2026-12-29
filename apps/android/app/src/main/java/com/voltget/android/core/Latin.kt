// SPDX-License-Identifier: AGPL-3.0-only
package com.voltget.android.core

import android.content.Context
import android.content.res.Configuration
import java.util.Locale

/*
 * Arabic with Western figures (round 2.1, r21-13 and 14: "digits stay Western"). Android writes the numbers in an Arabic
 * text (a count, a date, a percent) in Arabic-Indic figures unless the language itself asks for Latin ones, which is
 * what "ar-u-nu-latn" does. Nothing else of the language changes.
 */

/** The languages of [from] with Western figures for Arabic; `null` when there is nothing to change. */
fun latinFigures(from: Configuration): Configuration? {
    val list = from.locales
    if (list.isEmpty || list[0].language != "ar" || list[0].getUnicodeLocaleType("nu") != null) return null
    val all = Array(list.size()) { i -> list[i].let { if (it.language == "ar") Locale.Builder().setLocale(it).setUnicodeLocaleKeyword("nu", "latn").build() else it } }
    return Configuration().apply { setLocales(android.os.LocaleList(*all)) }
}

/** For what is written outside a window: a notification, the tile. */
fun Context.withLatinFigures(): Context = latinFigures(resources.configuration)?.let(::createConfigurationContext) ?: this

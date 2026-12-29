// SPDX-License-Identifier: AGPL-3.0-only
buildscript {
    dependencies {
        // AGP brings its own, older Kotlin; the Compose compiler must match the one in use.
        classpath("org.jetbrains.kotlin:kotlin-gradle-plugin:2.4.21")
    }
}

plugins {
    id("com.android.application") version "9.5.3" apply false
    id("org.jetbrains.kotlin.plugin.compose") version "2.4.21" apply false
}

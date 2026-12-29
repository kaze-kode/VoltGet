// SPDX-License-Identifier: AGPL-3.0-only
import org.gradle.api.tasks.testing.logging.TestExceptionFormat

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

/** A value from the command line (`-Pname=value`) or the environment. */
fun setting(name: String): String? = providers.gradleProperty(name).orElse(providers.environmentVariable(name)).orNull?.takeIf { it.isNotBlank() }

/**
 * A debug build for a 32-bit x86 emulator with Android 7.1, the only kind that runs at full speed on a PC without
 * hardware virtualization. For looking at the app and driving it, never for anyone to install.
 */
val qaX86 = setting("VOLTGET_QA_X86") == "true"

/** A debug build with a higher version code, for trying VoltGet's own update. No other kind of build is made with it. */
val qaCode = setting("VOLTGET_QA_VERSION_CODE")?.toInt()

/** The bundle for a store, which updates it: without VoltGet's own updates and the permission to install them. */
val store = setting("VOLTGET_STORE") == "true"

android {
    namespace = "com.voltget.android"
    compileSdk { version = release(37) { minorApiLevel = 1 } }
    // The NDK the native libraries are built with (packaging/android/build.sh); Gradle uses it only to strip them.
    ndkVersion = "27.2.12479018"

    defaultConfig {
        applicationId = "com.voltget.android"
        minSdk = if (qaX86) 25 else 26
        targetSdk = 36
        // Higher in every package given to anyone: it alone tells an installed VoltGet what is newer.
        versionCode = qaCode ?: 8
        versionName = "1.0.0"
        buildConfigField("boolean", "STORE", "$store")
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
        ndk { abiFilters += if (qaX86) listOf("x86") else listOf("arm64-v8a", "x86_64") }
        androidResources.localeFilters += listOf("en", "ar", "de", "es", "fa", "fr", "hi", "in", "it", "ja", "ko", "pl", "pt-rBR", "ru", "tr", "uk", "vi", "zh-rCN")
    }

    if (store) sourceSets.getByName("release").manifest.srcFile("src/store/AndroidManifest.xml")

    signingConfigs {
        // Only when the release key is handed over from outside; no key and no password is ever in the repository.
        setting("VOLTGET_KEYSTORE")?.let { path ->
            // A key given by half stops the build here, and not at its last step.
            fun needed(name: String) = setting(name) ?: error("VOLTGET_KEYSTORE is set and $name is not")
            create("release") {
                storeFile = file(path)
                storePassword = needed("VOLTGET_KEYSTORE_PASSWORD")
                keyAlias = needed("VOLTGET_KEY_ALIAS")
                keyPassword = needed("VOLTGET_KEY_PASSWORD")
            }
        }
    }

    buildTypes {
        debug {
            applicationIdSuffix = if (qaX86) ".qa" else ".debug"
            versionNameSuffix = if (qaX86) "-qa-x86" else "-debug"
        }
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
            signingConfig = signingConfigs.findByName("release")
        }
        // The release build exactly, signed with this machine's debug key, because no release key exists yet. Its name
        // keeps the suffix of the previews: it is what lets 1.0.0 install over them. Never published.
        create("preview") {
            initWith(getByName("release"))
            applicationIdSuffix = ".preview"
            signingConfig = signingConfigs.getByName("debug")
            matchingFallbacks += "release"
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures {
        compose = true
        buildConfig = true
    }

    packaging {
        // Libraries stay uncompressed in the APK and are mapped from it: no second copy on the device.
        jniLibs.useLegacyPackaging = false
        resources.excludes += listOf("META-INF/*.version", "META-INF/**/LICENSE*", "kotlin/**", "DebugProbesKt.bin")
    }

    // One APK for each ABI and one for both: the engine is most of the size.
    splits.abi {
        isEnable = setting("VOLTGET_SPLIT_ABIS") == "true"
        reset()
        include("arm64-v8a", "x86_64")
        isUniversalApk = true
    }

    lint {
        abortOnError = true
        checkReleaseBuilds = true
        warningsAsErrors = false
        disable += listOf("GradleDependency", "NewerVersionAvailable", "AndroidGradlePluginVersion")
    }

    testOptions {
        unitTests.isIncludeAndroidResources = false
        animationsDisabled = true
    }

    dependenciesInfo {
        // The encrypted dependency list is readable only by Google and differs between builds.
        includeInApk = false
        includeInBundle = true
    }
}

androidComponents.beforeVariants { if (qaCode != null && it.buildType != "debug") it.enable = false }

dependencies {
    implementation(platform("androidx.compose:compose-bom:2026.12.00"))
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.activity:activity-compose:1.13.0")
    implementation("androidx.core:core-ktx:1.19.1")
    // Cookies of their own for private tabs (WebView profiles).
    implementation("androidx.webkit:webkit:1.18.0")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.11.1")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.11.0")
    implementation("rustls:rustls-platform-verifier:0.1.1")

    testImplementation("junit:junit:4.13.2")
    testImplementation("org.json:json:20250517")

    androidTestImplementation("androidx.test:runner:1.7.0")
    androidTestImplementation("androidx.test:core:1.7.0")
    androidTestImplementation("androidx.test.ext:junit:1.3.0")
    androidTestImplementation("androidx.test.uiautomator:uiautomator:2.3.0")
}

tasks.withType<Test>().configureEach { testLogging { exceptionFormat = TestExceptionFormat.FULL } }

/** What the release build puts in the app, for packaging/android/notices.py: each library with its POM's licence. */
tasks.register("releaseComponents") {
    val out = layout.buildDirectory.file("releaseComponents.json")
    val libraries = configurations.named("releaseRuntimeClasspath").flatMap { it.incoming.artifacts.resolvedArtifacts }
    // A plain resolver: the POMs are not on the class path.
    val found = libraries.map { set ->
        set.mapNotNull { a -> (a.id.componentIdentifier as? org.gradle.api.artifacts.component.ModuleComponentIdentifier)?.let { id -> id to a.file } }.distinctBy { it.first }
    }
    val poms = found.map { list ->
        val query = dependencies.createArtifactResolutionQuery().forComponents(list.map { it.first }).withArtifacts(org.gradle.maven.MavenModule::class.java, org.gradle.maven.MavenPomArtifact::class.java).execute()
        query.resolvedComponents.associate { c ->
            c.id.displayName to c.getArtifacts(org.gradle.maven.MavenPomArtifact::class.java).filterIsInstance<org.gradle.api.artifacts.result.ResolvedArtifactResult>().firstOrNull()?.file
        }
    }
    outputs.file(out)
    outputs.upToDateWhen { false }
    doLast {
        val rows = found.get().sortedBy { it.first.displayName }.map { (id, file) ->
            val pom = poms.get()[id.displayName]?.let { groovy.xml.XmlSlurper(false, false).parse(it) }
            fun text(vararg path: String): String? {
                var node: groovy.xml.slurpersupport.GPathResult = pom ?: return null
                for (p in path) node = node.getProperty(p) as groovy.xml.slurpersupport.GPathResult
                return node.text().trim().ifEmpty { null }
            }
            mapOf("group" to id.group, "name" to id.module, "version" to id.version, "file" to file.path, "licence" to text("licenses", "license", "name"), "url" to text("url"))
        }
        out.get().asFile.apply { parentFile.mkdirs() }.writeText(groovy.json.JsonOutput.toJson(rows))
    }
}

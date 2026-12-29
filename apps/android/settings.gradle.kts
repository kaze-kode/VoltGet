// SPDX-License-Identifier: AGPL-3.0-only
pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

// The certificate verifier's Kotlin half is published inside its Rust crate, so it comes from the same checked
// download as the Rust half (Cargo.lock pins it), never from a web repository.
fun verifierRepository(): java.io.File {
    val out = providers.exec {
        workingDir = rootDir.resolve("../..")
        commandLine("cargo", "metadata", "--format-version", "1", "--locked", "--offline", "--filter-platform", "aarch64-linux-android", "--manifest-path", "crates/voltget-android/Cargo.toml")
    }.standardOutput.asText.get()
    @Suppress("UNCHECKED_CAST")
    val packages = (groovy.json.JsonSlurper().parseText(out) as Map<String, Any>)["packages"] as List<Map<String, Any>>
    val manifest = packages.first { it["name"] == "rustls-platform-verifier-android" }["manifest_path"] as String
    return java.io.File(manifest).parentFile.resolve("maven")
}

dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral()
        maven {
            url = uri(verifierRepository())
            metadataSources.artifact()
            metadataSources.mavenPom()
            content { includeGroup("rustls") }
        }
    }
}

rootProject.name = "VoltGet"
include(":app")

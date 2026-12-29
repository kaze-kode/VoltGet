# Building VoltGet for Android

## What is needed

| Part | Version |
|---|---|
| Rust | 1.98.1 made these packages (no toolchain file pins it); targets `aarch64-linux-android` and `x86_64-linux-android` |
| Android SDK | platform 37.1, build tools as Gradle asks for them |
| NDK | 27.2.12479018 exactly (the script checks) |
| JDK | 17 |
| Gradle, Android Gradle plugin, Kotlin | 9.6.1, 9.5.3, 2.4.21: the wrapper and the build files bring them |
| Sources | OpenSSL 3.6.5; libtorrent 2.1.2 with the patches of `native/ports/libtorrent` and `deps/try_signal` at 105cce5; Boost 1.92.0 headers |
| Python | 3.11 or later, for the notices |

Works on Linux, macOS and Git Bash on Windows.

## Steps

```sh
export ANDROID_HOME=<sdk> ANDROID_NDK_HOME=<sdk>/ndk/27.2.12479018 JAVA_HOME=<jdk 17> LT_ROOT=<any folder>
export ANDROID_NDK_ROOT=$ANDROID_NDK_HOME

# 1. OpenSSL and libtorrent, once for each ABI
for abi in arm64-v8a x86_64; do
  packaging/android/native/build-openssl.sh <openssl source> $abi $LT_ROOT/$abi
  packaging/android/native/build-libtorrent.sh <patched libtorrent source> <boost headers> $abi $LT_ROOT/$abi
done

# 2. The engine, put into apps/android/app/src/main/jniLibs
packaging/android/build-native.sh arm64-v8a x86_64

# 3. Notices in the app, and the SBOM
python packaging/android/notices.py --sbom sbom.json

# 4. The packages
cd apps/android
./gradlew :app:testDebugUnitTest :app:lintRelease
./gradlew :app:assemblePreview -PVOLTGET_SPLIT_ABIS=true   # APKs: one for each ABI and one for both
./gradlew :app:bundleRelease                               # the AAB for Google Play; not in the same run as split APKs
```

The read-me lines at the top of each script name its other settings.

## Signing

`release` is signed only if `VOLTGET_KEYSTORE`, `VOLTGET_KEYSTORE_PASSWORD`, `VOLTGET_KEY_ALIAS` and
`VOLTGET_KEY_PASSWORD` are given from outside; otherwise it is left unsigned. `preview` is the same build, signed with
the machine's debug key, under the name `com.voltget.android.preview`. **An installed app can only be updated by one
with the same key**, so a preview is never the start of a release.

The packages for the public are the `release` build type under the final name `com.voltget.android`. With the four values
in the environment, the engine built (step 2) and everything committed:

```sh
packaging/android/release.sh <new folder>
```

It stops without the key, and it refuses the machine's debug key. The passwords belong in the environment, never on the
command line. The three APKs carry the owner's key; for Google Play the bundle carries it as the upload key. Decide on
Play App Signing before the first public file: if Google makes the app's key, an APK from the web site and the app from
Play can never update each other.

## Tests

```sh
cargo test -p voltget-android                                   # the door, on the build machine
cargo run --release -p voltget-testserver --example android_origin   # the test server; leave it running
cd apps/android && ./gradlew :app:assembleDebug :app:assembleDebugAndroidTest   # then install both, and:
adb shell am instrument -w com.voltget.android.debug.test/androidx.test.runner.AndroidJUnitRunner
packaging/android/qa/process-death.sh <serial> com.voltget.android.debug
packaging/android/qa/phone-restart.sh <serial> com.voltget.android.debug
packaging/android/qa/under-vpn.sh <serial>                      # needs root
python apps/android/tools/check_strings.py                      # every language has every sentence and the same blanks
python apps/android/tools/engine_strings.py --check             # the desktop's translations are the ones in the app
```

`TourTest` does nothing unless asked: `-e class com.voltget.android.TourTest -e tour <name>` opens every screen and
leaves a picture of each in the app's external files folder `tour/<name>`. The language, the dark theme, the text size and the window size are the device's
(`cmd locale`, `cmd uimode night`, `settings put system font_scale`, `wm size`).

On an emulator without hardware virtualization: compile the app first (`adb shell cmd package compile -m speed -f
com.voltget.android.debug`), or Android stops the transfer job because the interpreted app answers too late; and go
through `adb reverse` with `-e origin 127.0.0.1` for `EngineTest`, because such an emulator's own network loses bytes.
Such an emulator needs three more things: `-e patience 240` (seconds a test waits for the screen), `setprop
debug.hwui.drawing_enabled 1` on an `aosp_atd` image or every picture is black, and a WebView without its one checksum
of V8's start data, which the calculated processor gets wrong (SECURITY and TEST-RESULTS say what that means).
`-PVOLTGET_QA_X86=true` builds a 32-bit app for Android 7.1 emulators; it is for tests only.

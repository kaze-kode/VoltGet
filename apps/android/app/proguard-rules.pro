# Called from Rust by name.
-keep class com.voltget.android.core.Native { *; }
-keep interface com.voltget.android.core.Native$Listener { *; }
-keepclassmembers class * implements com.voltget.android.core.Native$Listener { *; }
-keep, includedescriptorclasses class org.rustls.platformverifier.** { *; }
-dontwarn org.rustls.platformverifier.BuildConfig
# Stack traces stay readable without keeping the sources' names.
-keepattributes SourceFile,LineNumberTable
-renamesourcefileattribute SourceFile

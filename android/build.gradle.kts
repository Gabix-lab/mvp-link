// Gyökér build-fájl: csak a pluginok verzióját rögzíti.
// AGP 8.4.2 + Gradle 8.6 + Kotlin 1.9.24 (compileSdk 34) – ez a kombó a gépen
// cache-elt, és az android-34 platformhoz / 34.0.0 build-tools-hoz illik.
plugins {
    id("com.android.application") version "8.4.2" apply false
    id("org.jetbrains.kotlin.android") version "1.9.24" apply false
}

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "com.mvp_link"
    compileSdk = 34

    defaultConfig {
        applicationId = "com.mvp_link"
        minSdk = 26
        targetSdk = 34
        versionCode = 1
        versionName = "0.1.0"
    }

    buildTypes {
        release {
            isMinifyEnabled = false
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    kotlinOptions {
        jvmTarget = "17"
    }

    // A natív könyvtárat (libmvp_link_mobile_ffi.so) nem a Gradle fordítja:
    // a cargo-ndk teszi be az alapértelmezett src/main/jniLibs/<ABI>/ mappába,
    // ahonnan az AGP automatikusan a csomagba másolja. Lásd README.
}

dependencies {
    // Szándékosan nincs külső függőség: csak framework osztályok (Activity,
    // Service, Notification, Handler) és a platform org.json.
}

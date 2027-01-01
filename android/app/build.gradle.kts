plugins {
    id("com.android.application")
}

android {
    namespace = "com.tutorial.recomp"
    compileSdk = 34

    defaultConfig {
        applicationId = "com.tutorial.recomp"
        minSdk = 26
        targetSdk = 34
        versionCode = 1
        versionName = "0.1.0"
        ndk {
            abiFilters.add("arm64-v8a")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildTypes {
        release {
            isMinifyEnabled = false
        }
    }
}

plugins {
    id("com.android.library") version "9.2.1"
}

android {
    namespace = "io.github.bompus.talonsearch"
    compileSdk = 36
    ndkVersion = "27.1.12297006"

    defaultConfig {
        minSdk = 24
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
    }
}

kotlin {
    explicitApi()
}

dependencies {
    androidTestImplementation("androidx.test:runner:1.7.0")
}

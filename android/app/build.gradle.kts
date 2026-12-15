plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.compose")
}

android {
    namespace = "bzh.v.cleanroom"
    compileSdk = 36
    buildToolsVersion = "37.0.0"

    defaultConfig {
        applicationId = "bzh.v.cleanroom"
        minSdk = 30
        targetSdk = 36
        // One more per commit, so that a phone sees each build as an update (build.sh sets it).
        versionCode = System.getenv("CLEANROOM_VERSION_CODE")?.toIntOrNull() ?: 1
        versionName = "3.0.0 ($versionCode)"
    }

    signingConfigs {
        // A release key of your own: CLEANROOM_KEYSTORE (path), CLEANROOM_KEYSTORE_PASSWORD, CLEANROOM_KEY_ALIAS,
        // CLEANROOM_KEY_PASSWORD. Without them, release builds are signed with the debug key (fine for your phone).
        System.getenv("CLEANROOM_KEYSTORE")?.let { path ->
            create("release") {
                storeFile = file(path)
                storePassword = System.getenv("CLEANROOM_KEYSTORE_PASSWORD")
                keyAlias = System.getenv("CLEANROOM_KEY_ALIAS")
                keyPassword = System.getenv("CLEANROOM_KEY_PASSWORD")
            }
        }
    }

    buildTypes {
        release {
            signingConfig = signingConfigs.findByName("release") ?: signingConfigs.getByName("debug")
            isMinifyEnabled = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures { compose = true }
}

kotlin {
    compilerOptions { jvmTarget.set(org.jetbrains.kotlin.gradle.dsl.JvmTarget.JVM_17) }
}

dependencies {
    implementation(platform("androidx.compose:compose-bom:2025.12.01"))
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.foundation:foundation")
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.material:material-icons-core")
    implementation("androidx.activity:activity-compose:1.12.4")
    implementation("androidx.work:work-runtime-ktx:2.11.2")
    // OpenStreetMap map as a native Android view (Apache 2.0).
    implementation("org.osmdroid:osmdroid-android:6.1.20")
}

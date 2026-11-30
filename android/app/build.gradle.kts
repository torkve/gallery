plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.compose)
    alias(libs.plugins.kotlin.serialization)
    alias(libs.plugins.ksp)
    alias(libs.plugins.room)
}

// Release signing comes from Gradle properties (e.g. in $GRADLE_USER_HOME/gradle.properties):
//   gallery.signing.storeFile, gallery.signing.storePassword,
//   gallery.signing.keyAlias, gallery.signing.keyPassword
// Without them release builds are signed with the debug key (fine for a personal
// Magisk install, not for distribution).
val releaseStoreFile: String? = providers.gradleProperty("gallery.signing.storeFile").orNull

android {
    namespace = "org.gallery.android"
    compileSdk {
        version = release(37) { minorApiLevel = 2 }
    }

    defaultConfig {
        applicationId = "org.gallery.android"
        minSdk = 26
        targetSdk = 37
        versionCode = 1
        versionName = "0.1.0"
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
    }

    flavorDimensions += "install"
    productFlavors {
        // Ordinary user-installed APK: WorkManager jobs + a dataSync foreground service
        // while uploading, battery-optimisation exemption prompt.
        create("standard") {
            dimension = "install"
            isDefault = true
            buildConfigField("boolean", "SYSTEM_INSTALL", "false")
        }
        // Privileged system app (/system/priv-app via Magisk or a ROM build):
        // android:persistent="true" from src/system/AndroidManifest.xml.
        create("system") {
            dimension = "install"
            buildConfigField("boolean", "SYSTEM_INSTALL", "true")
        }
    }

    signingConfigs {
        if (releaseStoreFile != null) {
            create("release") {
                storeFile = file(releaseStoreFile)
                storePassword = providers.gradleProperty("gallery.signing.storePassword").get()
                keyAlias = providers.gradleProperty("gallery.signing.keyAlias").get()
                keyPassword = providers.gradleProperty("gallery.signing.keyPassword").get()
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            signingConfig = signingConfigs.getByName(if (releaseStoreFile != null) "release" else "debug")
        }
    }

    buildFeatures {
        compose = true
        buildConfig = true
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    lint {
        abortOnError = true
        checkReleaseBuilds = true
        lintConfig = file("lint.xml")
    }

    packaging {
        resources.excludes += setOf("/META-INF/{AL2.0,LGPL2.1}", "/META-INF/versions/9/OSGI-INF/MANIFEST.MF")
    }
}

room {
    schemaDirectory("$projectDir/schemas")
}

// ---- verification and packaging ------------------------------------------------------

// With product flavours AGP has no plain `testDebugUnitTest`; this runs both flavours.
tasks.register("testDebugUnitTest") {
    group = "verification"
    description = "Runs the debug unit tests of every install flavour."
    dependsOn("testStandardDebugUnitTest", "testSystemDebugUnitTest")
}

val privappXml = rootProject.layout.projectDirectory
    .file("system-module/template/system/etc/permissions/privapp-permissions-org.gallery.android.xml")

androidComponents {
    onVariants(selector().withFlavor("install" to "system")) { variant ->
        val cap = variant.name.replaceFirstChar { it.uppercase() }
        val verify = tasks.register<VerifyPrivappPermissions>("verify${cap}PrivappPermissions") {
            mergedManifest.set(variant.artifacts.get(com.android.build.api.artifact.SingleArtifact.MERGED_MANIFEST))
            whitelist.set(privappXml)
            ownPermissionPrefix.set("org.gallery.android.")
            report.set(layout.buildDirectory.file("reports/privapp/${variant.name}.txt"))
        }
        tasks.matching { it.name == "assemble$cap" }.configureEach { dependsOn(verify) }
    }
}

// Magisk module: the systemRelease APK as /system/priv-app/GalleryBackup plus the
// permission whitelist, sysconfig and default-permissions XMLs (system-module/README.md).
tasks.register<Zip>("magiskModule") {
    group = "distribution"
    description = "Builds the Magisk module that installs the system flavour as a privileged app."
    dependsOn("assembleSystemRelease")
    val version = android.defaultConfig.versionName ?: "0"
    val code = (android.defaultConfig.versionCode ?: 1).toString()
    archiveFileName.set("gallery-backup-magisk-$version.zip")
    destinationDirectory.set(layout.buildDirectory.dir("outputs/magisk"))
    val template = rootProject.layout.projectDirectory.dir("system-module/template")
    from(template) { exclude("module.prop") }
    from(template.file("module.prop")) {
        filter<org.apache.tools.ant.filters.ReplaceTokens>("tokens" to mapOf("VERSION" to version, "VERSION_CODE" to code))
    }
    from(layout.buildDirectory.dir("outputs/apk/system/release")) {
        include("*.apk")
        rename { "GalleryBackup.apk" }
        into("system/priv-app/GalleryBackup")
    }
}

/**
 * Fails the build when the system flavour requests a permission that is privileged but
 * missing from the privapp-permissions whitelist (that would stop an enforcing device
 * from booting), or a permission this check does not know how to classify.
 */
abstract class VerifyPrivappPermissions : DefaultTask() {
    @get:InputFile abstract val mergedManifest: RegularFileProperty
    @get:InputFile abstract val whitelist: RegularFileProperty
    @get:Input abstract val ownPermissionPrefix: Property<String>
    @get:OutputFile abstract val report: RegularFileProperty

    @TaskAction
    fun verify() {
        val requested = Regex("""<uses-permission[^>]*android:name="([^"]+)"""")
            .findAll(mergedManifest.get().asFile.readText()).map { it.groupValues[1] }.toSortedSet()
        val listed = Regex("""<permission\s+name="([^"]+)"""")
            .findAll(whitelist.get().asFile.readText()).map { it.groupValues[1] }.toSortedSet()
        val privileged = requested.filter { it in PRIVILEGED }
        val unknown = requested.filter { it !in PRIVILEGED && it !in NOT_PRIVILEGED && !it.startsWith(ownPermissionPrefix.get()) }
        val missing = privileged.filter { it !in listed }
        val extra = listed.filter { it !in requested }
        report.get().asFile.apply {
            parentFile.mkdirs()
            writeText("requested=$requested\nprivileged=$privileged\nwhitelisted=$listed\n")
        }
        if (unknown.isNotEmpty()) throw GradleException("Unclassified permissions (add them to VerifyPrivappPermissions): $unknown")
        if (missing.isNotEmpty()) throw GradleException("Privileged permissions missing from ${whitelist.get().asFile.name}: $missing")
        if (extra.isNotEmpty()) throw GradleException("Whitelisted but not requested (remove them): $extra")
    }

    private companion object {
        val PRIVILEGED = setOf("android.permission.START_FOREGROUND_SERVICES_FROM_BACKGROUND")
        val NOT_PRIVILEGED = setOf(
            "android.permission.INTERNET", "android.permission.ACCESS_NETWORK_STATE",
            "android.permission.ACCESS_WIFI_STATE", "android.permission.RECEIVE_BOOT_COMPLETED",
            "android.permission.FOREGROUND_SERVICE", "android.permission.FOREGROUND_SERVICE_DATA_SYNC",
            "android.permission.POST_NOTIFICATIONS", "android.permission.READ_EXTERNAL_STORAGE",
            "android.permission.READ_MEDIA_IMAGES", "android.permission.READ_MEDIA_VIDEO",
            "android.permission.READ_MEDIA_VISUAL_USER_SELECTED", "android.permission.ACCESS_MEDIA_LOCATION",
            "android.permission.CAMERA", "android.permission.ACCESS_FINE_LOCATION",
            "android.permission.ACCESS_COARSE_LOCATION", "android.permission.ACCESS_BACKGROUND_LOCATION",
            "android.permission.WAKE_LOCK", "android.permission.REQUEST_IGNORE_BATTERY_OPTIMIZATIONS",
        )
    }
}

dependencies {
    implementation(libs.androidx.core)
    implementation(libs.androidx.activity.compose)
    implementation(libs.androidx.lifecycle.runtime.compose)
    implementation(libs.androidx.lifecycle.viewmodel.compose)
    implementation(platform(libs.compose.bom))
    implementation(libs.compose.ui)
    implementation(libs.compose.material3)
    implementation(libs.work.runtime)
    implementation(libs.room.runtime)
    implementation(libs.room.ktx)
    ksp(libs.room.compiler)
    implementation(libs.camera.camera2)
    implementation(libs.camera.lifecycle)
    implementation(libs.camera.view)
    implementation(libs.zxing.core)
    implementation(libs.okhttp)
    implementation(libs.kotlinx.coroutines.android)
    implementation(libs.kotlinx.serialization.json)

    testImplementation(libs.junit)
    testImplementation(libs.okhttp.mockwebserver)

    androidTestImplementation(libs.androidx.test.runner)
    androidTestImplementation(libs.androidx.test.ext.junit)
}

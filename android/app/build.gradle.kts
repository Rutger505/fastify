import com.android.build.api.variant.ApplicationVariant
import javax.inject.Inject

plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.compose)
    alias(libs.plugins.kotlin.serialization)
}

val gitDescribe = providers.exec {
    commandLine("git", "describe", "--always", "--dirty")
    isIgnoreExitValue = true
}.standardOutput.asText.map { it.trim().ifEmpty { "dev" } }

// Each release is the previous release tag + 1 (scripts/version-code), so the in-app updater sees every
// published build as newer and versions count releases, not commits.
val releaseVersion = providers.exec {
    commandLine("bash", rootProject.layout.projectDirectory.file("scripts/version-code").asFile.absolutePath)
}.standardOutput.asText.map { it.trim().toInt() }

// Where the in-app updater looks for version.json (android/scripts/publish). Debug builds only
// update when FASTIFY_UPDATE_URL is set, so emulator builds never pull the arm64 release.
val releaseUpdateUrl = "https://cdn.rutgerpronk.com/artifacts/fastify/"
val debugUpdateUrl = providers.environmentVariable("FASTIFY_UPDATE_URL").orElse("")

// Write-only S3 key for the log upload (diag/LogUpload.kt, README "Log upload"). Never in git (public repo): read at
// build time from ~/.config/fastify-logs/env (FASTIFY_LOGS_ACCESS_KEY/_SECRET_KEY/_BUCKET; FASTIFY_LOGS_ENV overrides
// the path), else workstation-connect's ~/.config/wsconnect-logs/env (WSCONNECT_LOGS_*, same bucket). Missing key =
// upload off. Never print the values.
val home = System.getProperty("user.home")
fun readEnv(path: String): Map<String, String> =
    // fileContents: the configuration cache notices a changed or new env file.
    providers.fileContents(layout.projectDirectory.file(path)).asText.orNull.orEmpty()
        .lines()
        .map { it.trim().removePrefix("export ").trim() }
        .filter { !it.startsWith("#") && it.contains('=') }
        .associate { it.substringBefore('=').trim() to it.substringAfter('=').trim().removeSurrounding("\"").removeSurrounding("'") }
val logsSources = listOf(
    providers.environmentVariable("FASTIFY_LOGS_ENV").orElse("$home/.config/fastify-logs/env").get() to "FASTIFY_LOGS_",
    "$home/.config/wsconnect-logs/env" to "WSCONNECT_LOGS_",
)
data class LogsKey(val path: String, val access: String, val secret: String, val bucket: String)
val logsKey = logsSources.firstNotNullOfOrNull { (path, prefix) ->
    val env = readEnv(path)
    val access = env["${prefix}ACCESS_KEY"].orEmpty()
    val secret = env["${prefix}SECRET_KEY"].orEmpty()
    if (access.isEmpty() || secret.isEmpty()) null
    else LogsKey(path, access, secret, env["${prefix}BUCKET"]?.takeIf { it.isNotEmpty() } ?: "wsconnect-logs")
}
fun javaString(value: String) = "\"" + value.replace("\\", "\\\\").replace("\"", "\\\"") + "\""
logger.lifecycle("fastify: log upload key " + (logsKey?.let { "found (${it.path})" } ?: "MISSING, upload off (${logsSources.joinToString { it.first }})"))

android {
    namespace = "com.rutger.fastify"
    compileSdk = 37

    defaultConfig {
        applicationId = "com.rutger.fastify"
        minSdk = 35
        targetSdk = 37
        versionCode = releaseVersion.get()
        // Version is just v<versionCode>; the hash only goes to Diagnostics. -dirty
        // stays in the name so scripts/publish refuses uncommitted builds.
        versionName = "v${releaseVersion.get()}" + (if (gitDescribe.get().endsWith("-dirty")) "-dirty" else "")
        buildConfigField("String", "GIT_HASH", "\"${gitDescribe.get()}\"")
        buildConfigField("String", "LOGS_ACCESS_KEY", javaString(logsKey?.access.orEmpty()))
        buildConfigField("String", "LOGS_SECRET_KEY", javaString(logsKey?.secret.orEmpty()))
        buildConfigField("String", "LOGS_BUCKET", javaString(logsKey?.bucket ?: "wsconnect-logs"))
        ndk { abiFilters += (providers.environmentVariable("FASTIFY_ABIS").orNull ?: "arm64-v8a").split(" ") }
    }

    buildTypes {
        debug {
            buildConfigField("String", "UPDATE_URL", "\"${debugUpdateUrl.get()}\"")
        }
        release {
            buildConfigField("String", "UPDATE_URL", "\"$releaseUpdateUrl\"")
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "proguard-rules.pro")
            // Sideloaded build: sign with the debug key so it installs without a keystore.
            signingConfig = signingConfigs.getByName("debug")
        }
    }

    // lintVital on every release costs ~30 s; run ./gradlew lint by hand when needed.
    lint { checkReleaseBuilds = false }

    buildFeatures {
        compose = true
        buildConfig = true
    }
}

/** Builds the Rust core with cargo-ndk and generates its UniFFI Kotlin bindings. */
abstract class CargoBuildTask : DefaultTask() {
    @get:Inject abstract val execOps: ExecOperations
    @get:InputFiles @get:PathSensitive(PathSensitivity.RELATIVE) abstract val rustSources: ConfigurableFileCollection
    @get:Internal abstract val rustDir: DirectoryProperty
    @get:Input abstract val abis: Property<String>
    @get:OutputDirectory abstract val jniLibsDir: DirectoryProperty
    @get:OutputDirectory abstract val kotlinDir: DirectoryProperty

    @TaskAction
    fun build() {
        execOps.exec {
            workingDir = rustDir.get().asFile
            environment("FASTIFY_ABIS", abis.get())
            commandLine(
                "bash", "build-android.sh",
                jniLibsDir.get().asFile.absolutePath,
                kotlinDir.get().asFile.absolutePath,
            )
        }
    }
}

/**
 * Bundles scripts/release-notes' JSON (every release's notes, newest first) as assets/release-notes.json:
 * the What's new card, Settings → About and scripts/publish (notes in version.json) read it.
 */
abstract class ReleaseNotesTask : DefaultTask() {
    @get:Inject abstract val execOps: ExecOperations
    @get:InputFile @get:PathSensitive(PathSensitivity.NONE) abstract val script: RegularFileProperty
    @get:Internal abstract val repoDir: DirectoryProperty
    /** HEAD + release tags: the notes only change with these, so this keeps the task up to date correctly. */
    @get:Input abstract val gitState: Property<String>
    @get:OutputDirectory abstract val outputDir: DirectoryProperty

    @TaskAction
    fun generate() {
        val out = outputDir.get().file("release-notes.json").asFile
        out.parentFile.mkdirs()
        out.outputStream().use { stream ->
            execOps.exec {
                workingDir = repoDir.get().asFile
                commandLine("bash", script.get().asFile.absolutePath)
                standardOutput = stream
            }
        }
        logger.lifecycle("release notes: ${out.length()} bytes for ${gitState.get().lineSequence().first()}")
    }
}

val rustRoot = rootProject.layout.projectDirectory.dir("../rust")

val releaseGitState = providers.exec { commandLine("git", "rev-parse", "HEAD") }.standardOutput.asText
    .zip(providers.exec { commandLine("git", "tag", "-l", "v*") }.standardOutput.asText) { head, tags -> head + tags }

androidComponents {
    onVariants { variant: ApplicationVariant ->
        val name = variant.name.replaceFirstChar { it.uppercase() }
        val cargo = tasks.register<CargoBuildTask>("cargoBuild$name") {
            rustDir.set(rustRoot)
            rustSources.from(
                rustRoot.file("Cargo.toml"),
                rustRoot.file("Cargo.lock"),
                rustRoot.file("build-android.sh"),
                rustRoot.dir("core"),
                rustRoot.dir("bindgen"),
            )
            abis.set(providers.environmentVariable("FASTIFY_ABIS").orElse("arm64-v8a"))
        }
        variant.sources.jniLibs?.addGeneratedSourceDirectory(cargo, CargoBuildTask::jniLibsDir)
        variant.sources.kotlin?.addGeneratedSourceDirectory(cargo, CargoBuildTask::kotlinDir)
        // One task per variant: addGeneratedSourceDirectory points its outputDir at a variant dir.
        val notes = tasks.register<ReleaseNotesTask>("releaseNotes$name") {
            script.set(rootProject.layout.projectDirectory.file("scripts/release-notes"))
            repoDir.set(rootProject.layout.projectDirectory)
            gitState.set(releaseGitState)
        }
        variant.sources.assets?.addGeneratedSourceDirectory(notes, ReleaseNotesTask::outputDir)
    }
}

dependencies {
    implementation(libs.androidx.core.ktx)
    implementation(libs.androidx.activity.compose)
    implementation(libs.androidx.lifecycle.runtime.compose)
    implementation(libs.androidx.lifecycle.viewmodel.compose)
    implementation(libs.androidx.navigation.compose)
    implementation(platform(libs.androidx.compose.bom))
    implementation(libs.androidx.ui)
    implementation(libs.androidx.ui.tooling.preview)
    implementation(libs.androidx.material3)
    implementation(libs.androidx.material.icons.extended)
    implementation(libs.androidx.media3.exoplayer)
    implementation(libs.androidx.media3.session)
    implementation(libs.androidx.browser)
    implementation(libs.androidx.work.runtime)
    implementation(libs.coil.compose)
    implementation(libs.coil.network.okhttp)
    implementation(libs.okhttp)
    implementation(libs.zxing.core)
    implementation(libs.androidx.camera.camera2)
    implementation(libs.androidx.camera.lifecycle)
    implementation(libs.androidx.camera.view)
    implementation(libs.kotlinx.serialization.json)
    implementation(libs.kotlinx.coroutines.android)
    implementation("net.java.dev.jna:jna:${libs.versions.jna.get()}@aar")
    debugImplementation(libs.androidx.ui.tooling)
}

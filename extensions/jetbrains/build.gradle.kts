import org.jetbrains.intellij.platform.gradle.TestFrameworkType

plugins {
    id("java")
    kotlin("jvm") version "2.1.0"
    kotlin("plugin.serialization") version "2.1.0"
    id("org.jetbrains.intellij.platform") version "2.2.1"
}

group = providers.gradleProperty("pluginGroup").get()
version = providers.gradleProperty("pluginVersion").get()

kotlin {
    jvmToolchain(21)
}

repositories {
    mavenCentral()
    intellijPlatform {
        defaultRepositories()
    }
}

dependencies {
    implementation("org.jetbrains.kotlinx:kotlinx-serialization-json:1.7.3")

    intellijPlatform {
        intellijIdeaCommunity(providers.gradleProperty("platformVersion").get())
        pluginVerifier()
        testFramework(TestFrameworkType.Platform)
    }

    testImplementation(kotlin("test"))
    testImplementation(platform("org.junit:junit-bom:5.11.4"))
    testImplementation("org.junit.jupiter:junit-jupiter")
    // Required by the IntelliJ Platform test framework (TestFrameworkType.Platform) at runtime.
    testImplementation("junit:junit:4.13.2")
    // Gradle 9+ no longer bundles the JUnit Platform launcher on the test runtime classpath.
    testRuntimeOnly("org.junit.platform:junit-platform-launcher")
}

intellijPlatform {
    pluginConfiguration {
        id = "dev.wtradar.jetbrains"
        name = providers.gradleProperty("pluginName").get()
        version = providers.gradleProperty("pluginVersion").get()
        description = """
            Zero-code real-time Git worktree and AI agent collision alerts for JetBrains IDEs
            (IntelliJ IDEA, WebStorm, RustRover, GoLand, PyCharm). Connects directly to the
            local wt-radar daemon over NDJSON Unix domain sockets or Windows named pipes.
        """.trimIndent()

        ideaVersion {
            sinceBuild = providers.gradleProperty("pluginSinceBuild").get()
        }

        vendor {
            name = "Graham Richards"
            url = "https://github.com/rxxusp/wt-radar"
        }
    }
}

tasks {
    test {
        useJUnitPlatform()
    }
}

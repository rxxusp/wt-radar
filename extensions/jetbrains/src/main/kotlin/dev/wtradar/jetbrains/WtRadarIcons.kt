package dev.wtradar.jetbrains

import com.intellij.openapi.util.IconLoader
import javax.swing.Icon

object WtRadarIcons {
    @JvmField
    val CollisionInfo: Icon = IconLoader.getIcon("/icons/collisionInfo.svg", WtRadarIcons::class.java)

    @JvmField
    val CollisionWarn: Icon = IconLoader.getIcon("/icons/collisionWarn.svg", WtRadarIcons::class.java)

    @JvmField
    val CollisionBlock: Icon = IconLoader.getIcon("/icons/collisionBlock.svg", WtRadarIcons::class.java)

    @JvmField
    val RadarClean: Icon = IconLoader.getIcon("/icons/radarClean.svg", WtRadarIcons::class.java)

    fun forSeverity(severity: Severity): Icon = when (severity) {
        Severity.INFO -> CollisionInfo
        Severity.WARN -> CollisionWarn
        Severity.BLOCK -> CollisionBlock
    }
}

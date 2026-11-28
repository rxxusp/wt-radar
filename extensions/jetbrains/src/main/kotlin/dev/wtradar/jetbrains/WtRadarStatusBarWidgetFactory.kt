package dev.wtradar.jetbrains

import com.intellij.openapi.components.service
import com.intellij.openapi.fileEditor.OpenFileDescriptor
import com.intellij.openapi.project.Project
import com.intellij.openapi.ui.popup.JBPopupFactory
import com.intellij.openapi.ui.popup.PopupStep
import com.intellij.openapi.ui.popup.util.BaseListPopupStep
import com.intellij.openapi.wm.StatusBar
import com.intellij.openapi.wm.StatusBarWidget
import com.intellij.openapi.wm.StatusBarWidgetFactory
import com.intellij.ui.awt.RelativePoint
import com.intellij.util.Consumer
import java.awt.Component
import java.awt.event.MouseEvent
import javax.swing.Icon

/**
 * Registers the `wt-radar` status bar widget (`wt:3 ⚡1` or `wt:3 ✓`) with an
 * interactive collision list popup to jump directly to colliding files.
 */
class WtRadarStatusBarWidgetFactory : StatusBarWidgetFactory {

    override fun getId(): String = WtRadarStatusBarWidget.ID

    override fun getDisplayName(): String = "wt-radar"

    override fun isAvailable(project: Project): Boolean = true

    override fun createWidget(project: Project): StatusBarWidget = WtRadarStatusBarWidget(project)
}

class WtRadarStatusBarWidget(private val project: Project) :
    StatusBarWidget,
    StatusBarWidget.TextPresentation {

    private var statusBar: StatusBar? = null

    override fun ID(): String = ID

    override fun getPresentation(): StatusBarWidget.WidgetPresentation = this

    override fun install(statusBar: StatusBar) {
        this.statusBar = statusBar
    }

    override fun dispose() {
        this.statusBar = null
    }

    override fun getText(): String {
        val svc = project.service<WtRadarProjectService>()
        return formatWidgetText(
            connected = svc.isConnected,
            reconnecting = svc.reconnecting,
            activeWorktrees = svc.activeWorktreeCount,
            collisionCount = svc.activeCollisions().size,
        )
    }

    override fun getTooltipText(): String {
        val svc = project.service<WtRadarProjectService>()
        if (!svc.isConnected) {
            return if (svc.reconnecting) {
                "wt-radar daemon disconnected — attempting to reconnect. Click to reconnect now."
            } else {
                "wt-radar local daemon offline. Click to reconnect."
            }
        }
        val collisions = svc.activeCollisions()
        val hubLabel = if (svc.hubConnected) "Hub connected" else "Local-only mode"
        return if (collisions.isEmpty()) {
            "wt-radar: ${svc.activeWorktreeCount} active worktree(s), no collisions ($hubLabel)"
        } else {
            val maxSev = svc.highestSeverity()?.wireName?.uppercase() ?: "INFO"
            "wt-radar: ${svc.activeWorktreeCount} active worktree(s), ${collisions.size} collision(s) " +
                "[max: $maxSev] ($hubLabel). Click to jump to colliding files."
        }
    }

    override fun getAlignment(): Float = Component.LEFT_ALIGNMENT

    override fun getClickConsumer(): Consumer<MouseEvent> = Consumer { event ->
        showCollisionPopup(event)
    }

    private fun showCollisionPopup(event: MouseEvent) {
        val svc = project.service<WtRadarProjectService>()
        val entries: List<PopupEntry> = when {
            !svc.isConnected -> listOf(PopupEntry.Reconnect)
            svc.activeCollisions().isEmpty() -> listOf(PopupEntry.Refresh(svc.activeWorktreeCount))
            else -> svc.activeCollisions().map { PopupEntry.Collision(it) } + PopupEntry.Refresh(svc.activeWorktreeCount)
        }

        val title = when {
            !svc.isConnected -> "wt-radar — Daemon Offline"
            svc.activeCollisions().isEmpty() -> "wt-radar — All Clear"
            else -> "wt-radar — ${svc.activeCollisions().size} Active Collision(s)"
        }

        val step = object : BaseListPopupStep<PopupEntry>(title, entries) {
            override fun getTextFor(value: PopupEntry): String = value.label()

            override fun getIconFor(value: PopupEntry): Icon? = value.icon()

            override fun onChosen(selectedValue: PopupEntry, finalChoice: Boolean): PopupStep<*>? {
                when (selectedValue) {
                    PopupEntry.Reconnect -> svc.reconnectAsync()
                    is PopupEntry.Refresh -> svc.refreshAsync()
                    is PopupEntry.Collision -> navigateToCollision(svc, selectedValue.event)
                }
                return FINAL_CHOICE
            }
        }

        JBPopupFactory.getInstance()
            .createListPopup(step)
            .show(RelativePoint(event))
    }

    private fun navigateToCollision(service: WtRadarProjectService, collision: CollisionEvent) {
        val vFile = service.resolveCollisionFile(collision) ?: return
        val lineZeroBased = collision.overlappingRanges.firstOrNull()?.let { r ->
            (minOf(r.startLine, r.endLine) - 1).coerceAtLeast(0)
        } ?: 0
        OpenFileDescriptor(project, vFile, lineZeroBased, 0).navigate(true)
    }

    private sealed interface PopupEntry {
        fun label(): String
        fun icon(): Icon?

        data object Reconnect : PopupEntry {
            override fun label(): String = "Reconnect to local wt-radar daemon"
            override fun icon(): Icon = WtRadarIcons.CollisionInfo
        }

        data class Refresh(val worktrees: Int) : PopupEntry {
            override fun label(): String = "Refresh status ($worktrees active worktree(s))"
            override fun icon(): Icon = WtRadarIcons.RadarClean
        }

        data class Collision(val event: CollisionEvent) : PopupEntry {
            override fun label(): String {
                val file = event.localPath ?: "hash:${event.pathHash.take(12)}"
                val ranges = formatLineRanges(event.overlappingRanges)
                val peer = event.remoteAgentId?.let { "${event.remoteDeveloperId}/$it" }
                    ?: event.remoteDeveloperId
                return "$file ($ranges) · ${event.tier.displayLabel()} · ${event.remoteWorktreeId} ($peer)"
            }

            override fun icon(): Icon = WtRadarIcons.forSeverity(event.severity)
        }
    }

    companion object {
        const val ID: String = "WtRadarStatusBarWidget"

        fun formatWidgetText(
            connected: Boolean,
            reconnecting: Boolean,
            activeWorktrees: Int,
            collisionCount: Int,
        ): String {
            if (!connected) {
                return if (reconnecting) "wt-radar: reconnecting…" else "wt-radar: offline"
            }
            return if (collisionCount == 0) {
                "wt:$activeWorktrees ✓"
            } else {
                "wt:$activeWorktrees ⚡$collisionCount"
            }
        }
    }
}

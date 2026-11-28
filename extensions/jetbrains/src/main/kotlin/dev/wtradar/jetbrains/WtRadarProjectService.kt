package dev.wtradar.jetbrains

import com.intellij.codeInsight.daemon.DaemonCodeAnalyzer
import com.intellij.notification.NotificationGroupManager
import com.intellij.notification.NotificationType
import com.intellij.openapi.Disposable
import com.intellij.openapi.application.ApplicationManager
import com.intellij.openapi.components.Service
import com.intellij.openapi.components.service
import com.intellij.openapi.diagnostic.Logger
import com.intellij.openapi.project.Project
import com.intellij.openapi.startup.ProjectActivity
import com.intellij.openapi.vfs.LocalFileSystem
import com.intellij.openapi.vfs.VirtualFile
import com.intellij.openapi.wm.WindowManager
import java.nio.file.Path
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.Executors

/**
 * Project-scoped cache of active worktrees and live collisions from the local
 * `wt-radar` daemon, dispatching UI refreshes to gutter markers and status bar.
 */
@Service(Service.Level.PROJECT)
class WtRadarProjectService(private val project: Project) : Disposable {

    private val logger = Logger.getInstance(WtRadarProjectService::class.java)
    private val worker = Executors.newSingleThreadExecutor { r ->
        Thread(r, "wt-radar-project-${project.name}").apply { isDaemon = true }
    }

    private val client: WtRadarIpcClient
    private val collisionsById = ConcurrentHashMap<String, CollisionEvent>()
    private val worktrees = CopyOnWriteArrayList<WorktreeState>()
    private val stateListeners = CopyOnWriteArrayList<() -> Unit>()

    @Volatile
    var activeWorktreeCount: Int = 0
        private set

    @Volatile
    var hubConnected: Boolean = false
        private set

    @Volatile
    var reconnecting: Boolean = false
        private set

    val isConnected: Boolean
        get() = client.isConnected

    init {
        val settings = WtRadarSettingsState.getInstance().state
        client = WtRadarIpcClient(
            socketPathOverride = settings.socketPath.ifBlank { null },
            autoReconnect = settings.autoReconnect,
        )
        client.addListener(object : WtRadarClientListener {
            override fun onConnected(pong: IpcResponse.Pong) {
                reconnecting = false
                logger.info(
                    "Connected to wt-radar daemon v${pong.daemonVersion} " +
                        "(protocol v${pong.protocolVersion}, uptime ${pong.uptimeSecs}s)",
                )
                worker.execute {
                    runCatching {
                        val minSev = WtRadarSettingsState.getInstance().minimumSeverity
                        client.subscribe(minSeverity = minSev)
                    }.onFailure { logger.warn("wt-radar subscribe failed", it) }
                    fetchStatusSync()
                }
            }

            override fun onDisconnected(reason: Throwable?) {
                logger.info("Disconnected from local wt-radar daemon", reason)
                notifyUiUpdated(restartAnalyzer = false)
            }

            override fun onReconnecting(attempt: Int, delayMs: Long) {
                reconnecting = true
                logger.debug("Reconnecting to wt-radar daemon (attempt #$attempt in ${delayMs}ms)")
                notifyUiUpdated(restartAnalyzer = false)
            }

            override fun onStatusUpdate(event: IpcEvent.StatusUpdate) {
                activeWorktreeCount = event.activeWorktrees
                hubConnected = event.hubConnected
                notifyUiUpdated(restartAnalyzer = false)
            }

            override fun onCollisionNotification(event: IpcEvent.CollisionNotification) {
                collisionsById[event.collision.eventId] = event.collision
                notifyUiUpdated(restartAnalyzer = true)

                val minSev = WtRadarSettingsState.getInstance().minimumSeverity
                if (event.collision.severity == Severity.BLOCK &&
                    event.collision.severity.meetsMinimum(minSev)
                ) {
                    showBlockNotification(event.collision)
                }
            }

            override fun onCollisionResolved(event: IpcEvent.CollisionResolved) {
                if (collisionsById.remove(event.eventId) != null) {
                    notifyUiUpdated(restartAnalyzer = true)
                }
            }

            override fun onError(error: Throwable) {
                logger.debug("wt-radar IPC error: ${error.message}")
            }
        })
    }

    fun start() {
        client.start()
    }

    fun addStateListener(listener: () -> Unit) {
        stateListeners.add(listener)
    }

    fun removeStateListener(listener: () -> Unit) {
        stateListeners.remove(listener)
    }

    fun refreshAsync() {
        worker.execute {
            if (!client.isConnected) {
                reconnectSync()
            } else {
                fetchStatusSync()
            }
        }
    }

    fun reconnectAsync() {
        worker.execute { reconnectSync() }
    }

    fun applySettings() {
        val settings = WtRadarSettingsState.getInstance().state
        client.updateOptions(
            socketPath = settings.socketPath.ifBlank { null },
            autoReconnect = settings.autoReconnect,
        )
        notifyUiUpdated(restartAnalyzer = true)
        reconnectAsync()
    }

    fun activeWorktrees(): List<WorktreeState> = worktrees.toList()

    fun activeCollisions(): List<CollisionEvent> {
        val minSev = WtRadarSettingsState.getInstance().minimumSeverity
        return collisionsById.values
            .filter { it.severity.meetsMinimum(minSev) }
            .sortedWith(compareByDescending<CollisionEvent> { it.severity.rank }.thenBy { it.localPath.orEmpty() })
    }

    fun highestSeverity(): Severity? =
        activeCollisions().maxByOrNull { it.severity.rank }?.severity

    fun collisionsForVirtualFile(file: VirtualFile): List<CollisionEvent> {
        val filePath = normalizePathForMatch(file.path)
        val basePath = project.basePath
        val relPath = if (!basePath.isNullOrBlank()) {
            runCatching {
                normalizePathForMatch(Path.of(basePath).relativize(Path.of(file.path)).toString())
            }.getOrNull()
        } else {
            null
        }

        return activeCollisions().filter { collision ->
            val localPath = collision.localPath ?: return@filter false
            val target = normalizePathForMatch(localPath)
            (relPath != null && target == relPath) ||
                filePath == target ||
                filePath.endsWith("/$target")
        }
    }

    fun resolveCollisionFile(collision: CollisionEvent): VirtualFile? {
        val localPath = collision.localPath ?: return null
        val pathObj = Path.of(localPath)
        val resolved = if (pathObj.isAbsolute) {
            pathObj
        } else {
            val matchingWt = worktrees.firstOrNull {
                it.worktreeId == collision.localWorktreeId && !it.localRoot.isNullOrBlank()
            }
            val root = matchingWt?.localRoot ?: project.basePath ?: return null
            Path.of(root).resolve(localPath)
        }
        return LocalFileSystem.getInstance().findFileByNioFile(resolved)
    }

    private fun fetchStatusSync() {
        runCatching {
            val status = client.getStatus()
            worktrees.clear()
            worktrees.addAll(status.activeWorktrees)
            activeWorktreeCount = status.activeWorktrees.size
            hubConnected = status.hubConnected
            collisionsById.clear()
            for (collision in status.activeCollisions) {
                collisionsById[collision.eventId] = collision
            }
            notifyUiUpdated(restartAnalyzer = true)
        }.onFailure { err ->
            logger.warn("wt-radar get_status failed", err)
        }
    }

    private fun reconnectSync() {
        reconnecting = true
        notifyUiUpdated(restartAnalyzer = false)
        runCatching {
            client.reconnect()
        }.onFailure { err ->
            reconnecting = false
            logger.info("wt-radar reconnect failed: ${err.message}")
            notifyUiUpdated(restartAnalyzer = false)
        }
    }

    private fun showBlockNotification(collision: CollisionEvent) {
        ApplicationManager.getApplication().invokeLater {
            if (project.isDisposed) return@invokeLater
            val peer = collision.remoteAgentId?.let { "${collision.remoteDeveloperId}/$it" }
                ?: collision.remoteDeveloperId
            NotificationGroupManager.getInstance()
                .getNotificationGroup("wt-radar")
                .createNotification(
                    "wt-radar BLOCK collision",
                    "${collision.summary} (${collision.remoteWorktreeId} · $peer)",
                    NotificationType.WARNING,
                )
                .notify(project)
        }
    }

    private fun notifyUiUpdated(restartAnalyzer: Boolean) {
        for (listener in stateListeners) {
            runCatching { listener() }
        }
        ApplicationManager.getApplication().invokeLater {
            if (project.isDisposed) return@invokeLater
            WindowManager.getInstance().getStatusBar(project)?.updateWidget(WtRadarStatusBarWidget.ID)
            if (restartAnalyzer) {
                DaemonCodeAnalyzer.getInstance(project).restart()
            }
        }
    }

    override fun dispose() {
        client.close()
        worker.shutdownNow()
        stateListeners.clear()
    }
}

/** Starts the `wt-radar` local IPC client automatically when a project opens. */
class WtRadarStartupActivity : ProjectActivity {
    override suspend fun execute(project: Project) {
        if (!project.isDisposed) {
            project.service<WtRadarProjectService>().start()
        }
    }
}

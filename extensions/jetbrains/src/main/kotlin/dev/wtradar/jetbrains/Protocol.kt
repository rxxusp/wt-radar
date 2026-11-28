package dev.wtradar.jetbrains

import kotlinx.serialization.ExperimentalSerializationApi
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.Json
import java.nio.file.Path

/** Frozen IPC protocol version negotiated via `ping`/`pong`. */
const val PROTOCOL_VERSION: Int = 1

/** Environment variable overriding the default local IPC socket/pipe path. */
const val SOCKET_PATH_ENV: String = "WT_RADAR_SOCKET"

/** Default Windows named pipe path. */
const val WINDOWS_PIPE_NAME: String = """\\.\pipe\wt-radar"""

@OptIn(ExperimentalSerializationApi::class)
val IpcJson: Json = Json {
    classDiscriminator = "type"
    ignoreUnknownKeys = true
    encodeDefaults = true
    explicitNulls = false
}

/** 1-indexed inclusive line range within a file. */
@Serializable
data class LineRange(
    @SerialName("start_line") val startLine: Int,
    @SerialName("end_line") val endLine: Int,
)

/** Kind of modification observed on a file in a worktree. */
@Serializable
enum class ChangeKind {
    @SerialName("added") ADDED,
    @SerialName("modified") MODIFIED,
    @SerialName("deleted") DELETED,
    @SerialName("renamed") RENAMED,
}

/** AST symbol category used for Tier 3 semantic collision detection. */
@Serializable
enum class SymbolKind {
    @SerialName("function") FUNCTION,
    @SerialName("method") METHOD,
    @SerialName("struct") STRUCT,
    @SerialName("class") CLASS,
    @SerialName("interface") INTERFACE,
    @SerialName("trait") TRAIT,
    @SerialName("enum") ENUM,
    @SerialName("type_alias") TYPE_ALIAS,
    @SerialName("constant") CONSTANT,
    @SerialName("module") MODULE,
    @SerialName("import") IMPORT,
    @SerialName("other") OTHER,
}

/** A hashed AST symbol extracted from a modified file. */
@Serializable
data class HashedSymbol(
    @SerialName("symbol_hash") val symbolHash: String,
    val kind: SymbolKind,
    val range: LineRange,
    @SerialName("signature_hash") val signatureHash: String,
    @SerialName("local_name") val localName: String? = null,
)

/** A single modified file within a worktree. */
@Serializable
data class FileChange(
    @SerialName("path_hash") val pathHash: String,
    @SerialName("local_path") val localPath: String? = null,
    val kind: ChangeKind,
    val hunks: List<LineRange> = emptyList(),
    val symbols: List<HashedSymbol> = emptyList(),
    @SerialName("is_critical_asset") val isCriticalAsset: Boolean = false,
    @SerialName("critical_rule_id") val criticalRuleId: String? = null,
    @SerialName("modified_at_ms") val modifiedAtMs: Long,
)

/** Snapshot of a single Git worktree's active uncommitted/in-flight state. */
@Serializable
data class WorktreeState(
    @SerialName("worktree_id") val worktreeId: String,
    @SerialName("repo_hash") val repoHash: String,
    @SerialName("branch_hash") val branchHash: String,
    @SerialName("local_branch") val localBranch: String? = null,
    @SerialName("local_root") val localRoot: String? = null,
    @SerialName("developer_id") val developerId: String,
    @SerialName("agent_id") val agentId: String? = null,
    @SerialName("base_commit_hash") val baseCommitHash: String,
    val changes: List<FileChange> = emptyList(),
    @SerialName("updated_at_ms") val updatedAtMs: Long,
    @SerialName("lease_ttl_secs") val leaseTtlSecs: Int,
)

/** Four-tier collision hierarchy ordered from lowest to highest precision/impact. */
@Serializable
enum class CollisionTier {
    @SerialName("tier1_path") TIER1_PATH,
    @SerialName("tier2_hunk") TIER2_HUNK,
    @SerialName("tier3_ast_semantic") TIER3_AST_SEMANTIC,
    @SerialName("tier4_critical_asset") TIER4_CRITICAL_ASSET;

    fun displayLabel(): String = when (this) {
        TIER1_PATH -> "Tier 1 · Path"
        TIER2_HUNK -> "Tier 2 · Line Hunk"
        TIER3_AST_SEMANTIC -> "Tier 3 · AST Semantic"
        TIER4_CRITICAL_ASSET -> "Tier 4 · Critical Asset"
    }
}

/** Policy enforcement severity level. */
@Serializable
enum class Severity(val rank: Int, val wireName: String) {
    @SerialName("info") INFO(1, "info"),
    @SerialName("warn") WARN(2, "warn"),
    @SerialName("block") BLOCK(3, "block");

    fun meetsMinimum(minSeverity: Severity): Boolean = rank >= minSeverity.rank

    companion object {
        fun fromWire(value: String?): Severity = when (value?.trim()?.lowercase()) {
            "warn" -> WARN
            "block" -> BLOCK
            else -> INFO
        }
    }
}

/** A collision detected between a local worktree and a peer worktree. */
@Serializable
data class CollisionEvent(
    @SerialName("event_id") val eventId: String,
    @SerialName("repo_hash") val repoHash: String,
    @SerialName("path_hash") val pathHash: String,
    @SerialName("local_path") val localPath: String? = null,
    val tier: CollisionTier,
    val severity: Severity,
    @SerialName("local_worktree_id") val localWorktreeId: String,
    @SerialName("remote_worktree_id") val remoteWorktreeId: String,
    @SerialName("remote_developer_id") val remoteDeveloperId: String,
    @SerialName("remote_agent_id") val remoteAgentId: String? = null,
    @SerialName("overlapping_ranges") val overlappingRanges: List<LineRange> = emptyList(),
    @SerialName("overlapping_symbol_hashes") val overlappingSymbolHashes: List<String> = emptyList(),
    @SerialName("rule_id") val ruleId: String? = null,
    val summary: String,
    @SerialName("detected_at_ms") val detectedAtMs: Long,
)

// ---------------------------------------------------------------------------
// IPC Requests (Client -> Daemon)
// ---------------------------------------------------------------------------

@Serializable
sealed interface IpcRequest {
    val requestId: String?

    @Serializable
    @SerialName("ping")
    data class Ping(
        @SerialName("request_id") override val requestId: String? = null,
    ) : IpcRequest

    @Serializable
    @SerialName("get_status")
    data class GetStatus(
        @SerialName("request_id") override val requestId: String? = null,
        @SerialName("repo_hash") val repoHash: String? = null,
    ) : IpcRequest

    @Serializable
    @SerialName("check_file")
    data class CheckFile(
        @SerialName("request_id") override val requestId: String? = null,
        val path: String,
        @SerialName("repo_root") val repoRoot: String? = null,
        @SerialName("worktree_id") val worktreeId: String? = null,
    ) : IpcRequest

    @Serializable
    @SerialName("subscribe")
    data class Subscribe(
        @SerialName("request_id") override val requestId: String? = null,
        @SerialName("repo_hash") val repoHash: String? = null,
        @SerialName("min_severity") val minSeverity: Severity? = null,
    ) : IpcRequest

    @Serializable
    @SerialName("unsubscribe")
    data class Unsubscribe(
        @SerialName("request_id") override val requestId: String? = null,
    ) : IpcRequest
}

// ---------------------------------------------------------------------------
// IPC Incoming Messages (Daemon -> Client Responses & Push Events)
// ---------------------------------------------------------------------------

@Serializable
sealed interface IpcIncomingMessage

@Serializable
sealed interface IpcResponse : IpcIncomingMessage {
    val requestId: String?

    @Serializable
    @SerialName("pong")
    data class Pong(
        @SerialName("request_id") override val requestId: String? = null,
        @SerialName("protocol_version") val protocolVersion: Int,
        @SerialName("daemon_version") val daemonVersion: String,
        @SerialName("uptime_secs") val uptimeSecs: Long,
    ) : IpcResponse

    @Serializable
    @SerialName("status")
    data class Status(
        @SerialName("request_id") override val requestId: String? = null,
        @SerialName("active_worktrees") val activeWorktrees: List<WorktreeState>,
        @SerialName("active_collisions") val activeCollisions: List<CollisionEvent>,
        @SerialName("hub_connected") val hubConnected: Boolean,
        @SerialName("rss_bytes") val rssBytes: Long,
    ) : IpcResponse

    @Serializable
    @SerialName("file_check_result")
    data class FileCheckResult(
        @SerialName("request_id") override val requestId: String? = null,
        val path: String,
        @SerialName("path_hash") val pathHash: String,
        val collisions: List<CollisionEvent>,
        @SerialName("highest_severity") val highestSeverity: Severity? = null,
        @SerialName("is_critical_asset") val isCriticalAsset: Boolean,
    ) : IpcResponse

    @Serializable
    @SerialName("subscribed")
    data class Subscribed(
        @SerialName("request_id") override val requestId: String? = null,
        @SerialName("subscription_id") val subscriptionId: String,
    ) : IpcResponse

    @Serializable
    @SerialName("unsubscribed")
    data class Unsubscribed(
        @SerialName("request_id") override val requestId: String? = null,
    ) : IpcResponse

    @Serializable
    @SerialName("error")
    data class ErrorResponse(
        @SerialName("request_id") override val requestId: String? = null,
        val code: String,
        val message: String,
    ) : IpcResponse
}

@Serializable
sealed interface IpcEvent : IpcIncomingMessage {
    @Serializable
    @SerialName("status_update")
    data class StatusUpdate(
        @SerialName("active_worktrees") val activeWorktrees: Int,
        @SerialName("collision_count") val collisionCount: Int,
        @SerialName("highest_severity") val highestSeverity: Severity? = null,
        @SerialName("hub_connected") val hubConnected: Boolean,
        @SerialName("timestamp_ms") val timestampMs: Long,
    ) : IpcEvent

    @Serializable
    @SerialName("collision_notification")
    data class CollisionNotification(
        val collision: CollisionEvent,
        @SerialName("timestamp_ms") val timestampMs: Long,
    ) : IpcEvent

    @Serializable
    @SerialName("collision_resolved")
    data class CollisionResolved(
        @SerialName("event_id") val eventId: String,
        @SerialName("path_hash") val pathHash: String,
        @SerialName("timestamp_ms") val timestampMs: Long,
    ) : IpcEvent
}

/** Encode an IPC request as a single `\n`-terminated UTF-8 NDJSON line. */
fun encodeNdjson(request: IpcRequest): String =
    IpcJson.encodeToString(IpcRequest.serializer(), request) + "\n"

/** Decode a single NDJSON line from the daemon into a response or push event. */
fun decodeNdjson(line: String): IpcIncomingMessage {
    val trimmed = line.trim()
    require(trimmed.isNotEmpty()) { "Empty IPC message line" }
    return IpcJson.decodeFromString(IpcIncomingMessage.serializer(), trimmed)
}

/**
 * Resolve the local daemon IPC endpoint path, matching Rust's
 * `wt_radar_proto::ipc::default_socket_path()` with an optional explicit
 * plugin settings override.
 */
fun resolveSocketPath(
    configOverride: String? = null,
    env: Map<String, String> = System.getenv(),
    osName: String = System.getProperty("os.name").orEmpty(),
    tmpDir: String = System.getProperty("java.io.tmpdir").orEmpty().ifEmpty { "/tmp" },
): String {
    if (!configOverride.isNullOrBlank()) {
        return configOverride.trim()
    }

    val envOverride = env[SOCKET_PATH_ENV]
    if (!envOverride.isNullOrBlank()) {
        return envOverride.trim()
    }

    if (osName.lowercase().startsWith("win")) {
        return WINDOWS_PIPE_NAME
    }

    val runtimeDir = env["XDG_RUNTIME_DIR"]
    if (!runtimeDir.isNullOrBlank()) {
        return Path.of(runtimeDir.trim(), "wt-radar.sock").toString()
    }

    val rawUser = env["USER"]?.takeIf { it.isNotEmpty() }
        ?: env["LOGNAME"]?.takeIf { it.isNotEmpty() }
        ?: "default"
    val sanitized = buildString(rawUser.length) {
        for (c in rawUser) {
            if (c in 'a'..'z' || c in 'A'..'Z' || c in '0'..'9' || c == '-' || c == '_') {
                append(c)
            }
        }
    }
    val suffix = sanitized.ifEmpty { "default" }
    return Path.of(tmpDir, "wt-radar-$suffix.sock").toString()
}

fun formatLineRanges(ranges: List<LineRange>): String {
    if (ranges.isEmpty()) {
        return "whole file"
    }
    return ranges.joinToString(", ") { r ->
        if (r.startLine == r.endLine) "L${r.startLine}" else "L${r.startLine}–L${r.endLine}"
    }
}

fun normalizePathForMatch(path: String): String {
    var normalized = path.replace('\\', '/')
    while (normalized.startsWith("./")) {
        normalized = normalized.removePrefix("./")
    }
    return normalized.trimStart('/')
}

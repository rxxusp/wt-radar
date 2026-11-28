package dev.wtradar.jetbrains

import org.junit.jupiter.api.Test
import org.junit.jupiter.api.io.TempDir
import java.io.BufferedReader
import java.io.InputStreamReader
import java.net.StandardProtocolFamily
import java.net.UnixDomainSocketAddress
import java.nio.ByteBuffer
import java.nio.channels.Channels
import java.nio.channels.ServerSocketChannel
import java.nio.channels.SocketChannel
import java.nio.charset.StandardCharsets
import java.nio.file.Path
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicReference
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith
import kotlin.test.assertIs
import kotlin.test.assertTrue

class ProtocolAndClientTest {

    private val sampleWorktree = WorktreeState(
        worktreeId = "wt-local",
        repoHash = "repo-abc",
        branchHash = "branch-123",
        localBranch = "feat/billing",
        localRoot = "/workspace/repo",
        developerId = "alice",
        agentId = "cursor",
        baseCommitHash = "deadbeef",
        changes = listOf(
            FileChange(
                pathHash = "path-lib-rs",
                localPath = "src/lib.rs",
                kind = ChangeKind.MODIFIED,
                hunks = listOf(LineRange(10, 22)),
                symbols = listOf(
                    HashedSymbol(
                        symbolHash = "sym-1",
                        kind = SymbolKind.FUNCTION,
                        range = LineRange(10, 22),
                        signatureHash = "sig-1",
                        localName = "calculate_total",
                    ),
                ),
                isCriticalAsset = false,
                modifiedAtMs = 1_700_000_000_000L,
            ),
        ),
        updatedAtMs = 1_700_000_000_100L,
        leaseTtlSecs = 60,
    )

    private val sampleCollision = CollisionEvent(
        eventId = "evt-1",
        repoHash = "repo-abc",
        pathHash = "path-lib-rs",
        localPath = "src/lib.rs",
        tier = CollisionTier.TIER2_HUNK,
        severity = Severity.WARN,
        localWorktreeId = "wt-local",
        remoteWorktreeId = "wt-peer",
        remoteDeveloperId = "bob",
        remoteAgentId = "claude-code",
        overlappingRanges = listOf(LineRange(12, 20)),
        overlappingSymbolHashes = emptyList(),
        ruleId = null,
        summary = "Overlapping hunk in src/lib.rs",
        detectedAtMs = 1_700_000_000_200L,
    )

    @Test
    fun `socket path resolution matches wt-radar-proto default_socket_path`() {
        assertEquals(
            "/custom/wt.sock",
            resolveSocketPath(
                configOverride = "/custom/wt.sock",
                env = mapOf(SOCKET_PATH_ENV to "/env/wt.sock"),
                osName = "Mac OS X",
                tmpDir = "/tmp",
            ),
        )
        assertEquals(
            "/env/wt.sock",
            resolveSocketPath(
                configOverride = "",
                env = mapOf(SOCKET_PATH_ENV to "/env/wt.sock"),
                osName = "Linux",
                tmpDir = "/tmp",
            ),
        )
        assertEquals(
            WINDOWS_PIPE_NAME,
            resolveSocketPath(
                configOverride = null,
                env = emptyMap(),
                osName = "Windows 11",
                tmpDir = "C:\\Temp",
            ),
        )
        assertEquals(
            Path.of("/run/user/1000", "wt-radar.sock").toString(),
            resolveSocketPath(
                configOverride = null,
                env = mapOf("XDG_RUNTIME_DIR" to "/run/user/1000", "USER" to "alice"),
                osName = "Linux",
                tmpDir = "/tmp",
            ),
        )
        assertEquals(
            Path.of("/tmp", "wt-radar-alicesmith.sock").toString(),
            resolveSocketPath(
                configOverride = null,
                env = mapOf("USER" to "alice.smith!"),
                osName = "Mac OS X",
                tmpDir = "/tmp",
            ),
        )
    }

    @Test
    fun `ndjson serialization and deserialization match frozen wt-radar-proto wire schema`() {
        val pingWire = encodeNdjson(IpcRequest.Ping(requestId = "r1"))
        assertTrue(pingWire.endsWith("\n"))
        assertTrue(pingWire.contains(""""type":"ping""""))
        assertTrue(pingWire.contains(""""request_id":"r1""""))

        val subWire = encodeNdjson(IpcRequest.Subscribe(requestId = "r2", minSeverity = Severity.WARN))
        assertTrue(subWire.contains(""""type":"subscribe""""))
        assertTrue(subWire.contains(""""min_severity":"warn""""))

        val pongMsg = decodeNdjson(
            """{"type":"pong","request_id":"r1","protocol_version":1,"daemon_version":"1.0.0","uptime_secs":42}""",
        )
        val pong = assertIs<IpcResponse.Pong>(pongMsg)
        assertEquals(1, pong.protocolVersion)
        assertEquals("1.0.0", pong.daemonVersion)
        assertEquals(42L, pong.uptimeSecs)

        val notifyMsg = decodeNdjson(
            """{"type":"collision_notification","collision":{"event_id":"c1","repo_hash":"repo","path_hash":"path","local_path":"src/lib.rs","tier":"tier4_critical_asset","severity":"block","local_worktree_id":"wt-a","remote_worktree_id":"wt-b","remote_developer_id":"bob","remote_agent_id":"codex","overlapping_ranges":[{"start_line":1,"end_line":5}],"overlapping_symbol_hashes":[],"rule_id":"lockfile","summary":"Lockfile conflict","detected_at_ms":1700000000000},"timestamp_ms":1700000000500}""",
        )
        val notify = assertIs<IpcEvent.CollisionNotification>(notifyMsg)
        assertEquals(CollisionTier.TIER4_CRITICAL_ASSET, notify.collision.tier)
        assertEquals(Severity.BLOCK, notify.collision.severity)
        assertEquals("lockfile", notify.collision.ruleId)

        val resolvedMsg = decodeNdjson(
            """{"type":"collision_resolved","event_id":"c1","path_hash":"path","timestamp_ms":1700000001000}""",
        )
        val resolved = assertIs<IpcEvent.CollisionResolved>(resolvedMsg)
        assertEquals("c1", resolved.eventId)

        assertFailsWith<IllegalArgumentException> {
            decodeNdjson("   \n")
        }
    }

    @Test
    fun `unix domain socket client performs handshake, status, check_file, and live push events`(
        @TempDir tempDir: Path,
    ) {
        val socketPath = tempDir.resolve("wt-radar-test.sock")
        val server = ServerSocketChannel.open(StandardProtocolFamily.UNIX)
        server.bind(UnixDomainSocketAddress.of(socketPath))

        val acceptedChannels = CopyOnWriteArrayList<SocketChannel>()
        val serverThread = Thread {
            try {
                while (server.isOpen) {
                    val channel = server.accept()
                    acceptedChannels.add(channel)
                    Thread {
                        serveClient(channel)
                    }.apply {
                        isDaemon = true
                        start()
                    }
                }
            } catch (_: Throwable) {
                // Server closed cleanly at end of test.
            }
        }.apply {
            isDaemon = true
            start()
        }

        val statusEvtLatch = CountDownLatch(1)
        val collisionEvtLatch = CountDownLatch(1)
        val resolvedEvtLatch = CountDownLatch(1)
        val observedCollision = AtomicReference<CollisionEvent>()

        val client = WtRadarIpcClient(
            socketPathOverride = socketPath.toString(),
            autoReconnect = false,
            requestTimeoutMs = 3_000L,
        )
        client.addListener(object : WtRadarClientListener {
            override fun onStatusUpdate(event: IpcEvent.StatusUpdate) {
                if (event.activeWorktrees == 3 && event.collisionCount == 1) {
                    statusEvtLatch.countDown()
                }
            }

            override fun onCollisionNotification(event: IpcEvent.CollisionNotification) {
                observedCollision.set(event.collision)
                collisionEvtLatch.countDown()
            }

            override fun onCollisionResolved(event: IpcEvent.CollisionResolved) {
                if (event.eventId == "evt-1") {
                    resolvedEvtLatch.countDown()
                }
            }
        })

        try {
            val pong = client.connect()
            assertEquals(PROTOCOL_VERSION, pong.protocolVersion)
            assertEquals("1.0.0", pong.daemonVersion)
            assertTrue(client.isConnected)

            val status = client.getStatus()
            assertEquals(1, status.activeWorktrees.size)
            assertEquals(1, status.activeCollisions.size)
            assertTrue(status.hubConnected)

            val check = client.checkFile("src/lib.rs", repoRoot = "/workspace/repo")
            assertEquals("src/lib.rs", check.path)
            assertEquals(Severity.WARN, check.highestSeverity)

            val sub = client.subscribe(minSeverity = Severity.INFO)
            assertEquals("sub-1", sub.subscriptionId)

            val peerChannel = acceptedChannels.first()
            writeLine(
                peerChannel,
                IpcJson.encodeToString(
                    IpcIncomingMessage.serializer(),
                    IpcEvent.StatusUpdate(
                        activeWorktrees = 3,
                        collisionCount = 1,
                        highestSeverity = Severity.WARN,
                        hubConnected = true,
                        timestampMs = 1_700_000_001_000L,
                    ),
                ),
            )
            writeLine(
                peerChannel,
                IpcJson.encodeToString(
                    IpcIncomingMessage.serializer(),
                    IpcEvent.CollisionNotification(
                        collision = sampleCollision,
                        timestampMs = 1_700_000_001_200L,
                    ),
                ),
            )
            writeLine(
                peerChannel,
                IpcJson.encodeToString(
                    IpcIncomingMessage.serializer(),
                    IpcEvent.CollisionResolved(
                        eventId = "evt-1",
                        pathHash = "path-lib-rs",
                        timestampMs = 1_700_000_001_500L,
                    ),
                ),
            )

            assertTrue(statusEvtLatch.await(3, TimeUnit.SECONDS))
            assertTrue(collisionEvtLatch.await(3, TimeUnit.SECONDS))
            assertTrue(resolvedEvtLatch.await(3, TimeUnit.SECONDS))
            assertEquals("bob", observedCollision.get().remoteDeveloperId)

            val unsub = client.unsubscribe()
            assertIs<IpcResponse.Unsubscribed>(unsub)
        } finally {
            client.close()
            acceptedChannels.forEach { runCatching { it.close() } }
            runCatching { server.close() }
            serverThread.interrupt()
        }
    }

    private fun serveClient(channel: SocketChannel) {
        val reader = BufferedReader(
            InputStreamReader(Channels.newInputStream(channel), StandardCharsets.UTF_8),
        )
        try {
            while (channel.isOpen) {
                val line = reader.readLine() ?: break
                if (line.isBlank()) continue
                val req = IpcJson.decodeFromString(IpcRequest.serializer(), line)
                val resp: IpcResponse = when (req) {
                    is IpcRequest.Ping -> IpcResponse.Pong(
                        requestId = req.requestId,
                        protocolVersion = PROTOCOL_VERSION,
                        daemonVersion = "1.0.0",
                        uptimeSecs = 77L,
                    )
                    is IpcRequest.GetStatus -> IpcResponse.Status(
                        requestId = req.requestId,
                        activeWorktrees = listOf(sampleWorktree),
                        activeCollisions = listOf(sampleCollision),
                        hubConnected = true,
                        rssBytes = 8_388_608L,
                    )
                    is IpcRequest.CheckFile -> IpcResponse.FileCheckResult(
                        requestId = req.requestId,
                        path = req.path,
                        pathHash = "path-lib-rs",
                        collisions = listOf(sampleCollision),
                        highestSeverity = Severity.WARN,
                        isCriticalAsset = false,
                    )
                    is IpcRequest.Subscribe -> IpcResponse.Subscribed(
                        requestId = req.requestId,
                        subscriptionId = "sub-1",
                    )
                    is IpcRequest.Unsubscribe -> IpcResponse.Unsubscribed(
                        requestId = req.requestId,
                    )
                }
                writeLine(channel, IpcJson.encodeToString(IpcIncomingMessage.serializer(), resp))
            }
        } catch (_: Throwable) {
            // Client closed connection.
        }
    }

    private fun writeLine(channel: SocketChannel, jsonLine: String) {
        val bytes = (jsonLine + "\n").toByteArray(StandardCharsets.UTF_8)
        val buf = ByteBuffer.wrap(bytes)
        synchronized(channel) {
            while (buf.hasRemaining()) {
                channel.write(buf)
            }
        }
    }
}

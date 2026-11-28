package dev.wtradar.jetbrains

import java.io.BufferedReader
import java.io.Closeable
import java.io.IOException
import java.io.InputStreamReader
import java.io.RandomAccessFile
import java.net.StandardProtocolFamily
import java.net.UnixDomainSocketAddress
import java.nio.ByteBuffer
import java.nio.channels.Channels
import java.nio.channels.SocketChannel
import java.nio.charset.StandardCharsets
import java.nio.file.Path
import java.util.concurrent.CompletableFuture
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.ConcurrentLinkedQueue
import java.util.concurrent.CopyOnWriteArrayList
import java.util.concurrent.Executors
import java.util.concurrent.ScheduledFuture
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.min

class DaemonIpcException(
    val code: String,
    val daemonMessage: String,
) : RuntimeException("wt-radar daemon error [$code]: $daemonMessage")

interface WtRadarClientListener {
    fun onConnected(pong: IpcResponse.Pong) {}
    fun onDisconnected(reason: Throwable?) {}
    fun onReconnecting(attempt: Int, delayMs: Long) {}
    fun onStatusUpdate(event: IpcEvent.StatusUpdate) {}
    fun onCollisionNotification(event: IpcEvent.CollisionNotification) {}
    fun onCollisionResolved(event: IpcEvent.CollisionResolved) {}
    fun onError(error: Throwable) {}
}

/**
 * Local NDJSON IPC client for `wt-radar` using Java 21 `UnixDomainSocketAddress` +
 * `SocketChannel` on macOS/Linux and a Windows named pipe (`\\.\pipe\wt-radar`) fallback.
 */
class WtRadarIpcClient(
    @Volatile private var socketPathOverride: String? = null,
    @Volatile private var autoReconnect: Boolean = true,
    private val initialBackoffMs: Long = 500L,
    private val maxBackoffMs: Long = 30_000L,
    private val requestTimeoutMs: Long = 5_000L,
) : Closeable {

    private interface IpcTransport : Closeable {
        fun readLine(): String?
        fun writeLine(line: String)
    }

    private class UnixDomainTransport(socketPath: String) : IpcTransport {
        private val channel: SocketChannel = SocketChannel.open(StandardProtocolFamily.UNIX).apply {
            configureBlocking(true)
            connect(UnixDomainSocketAddress.of(Path.of(socketPath)))
        }
        private val reader = BufferedReader(
            InputStreamReader(Channels.newInputStream(channel), StandardCharsets.UTF_8),
        )
        private val writeLock = Any()

        override fun readLine(): String? = reader.readLine()

        override fun writeLine(line: String) {
            val bytes = line.toByteArray(StandardCharsets.UTF_8)
            val buffer = ByteBuffer.wrap(bytes)
            synchronized(writeLock) {
                while (buffer.hasRemaining()) {
                    channel.write(buffer)
                }
            }
        }

        override fun close() {
            runCatching { channel.close() }
        }
    }

    private class WindowsNamedPipeTransport(pipePath: String) : IpcTransport {
        private val pipe = RandomAccessFile(pipePath, "rw")
        private val readLock = Any()
        private val writeLock = Any()

        override fun readLine(): String? {
            synchronized(readLock) {
                val bytes = java.io.ByteArrayOutputStream()
                while (true) {
                    val b = pipe.read()
                    if (b == -1) {
                        return if (bytes.size() == 0) null else bytes.toString(StandardCharsets.UTF_8)
                    }
                    if (b == '\n'.code) {
                        return bytes.toString(StandardCharsets.UTF_8)
                    }
                    if (b != '\r'.code) {
                        bytes.write(b)
                    }
                }
            }
        }

        override fun writeLine(line: String) {
            val bytes = line.toByteArray(StandardCharsets.UTF_8)
            synchronized(writeLock) {
                pipe.write(bytes)
            }
        }

        override fun close() {
            runCatching { pipe.close() }
        }
    }

    private val listeners = CopyOnWriteArrayList<WtRadarClientListener>()
    private val pending = ConcurrentHashMap<String, CompletableFuture<IpcResponse>>()
    private val pendingOrder = ConcurrentLinkedQueue<String>()
    private val requestCounter = AtomicLong(0)
    private val reconnectAttempt = AtomicInteger(0)
    private val connectedFlag = AtomicBoolean(false)
    private val closedFlag = AtomicBoolean(false)
    private val connectionLock = Any()

    private val scheduler = Executors.newSingleThreadScheduledExecutor { r ->
        Thread(r, "wt-radar-ipc-scheduler").apply { isDaemon = true }
    }

    @Volatile
    private var transport: IpcTransport? = null

    @Volatile
    private var readerThread: Thread? = null

    @Volatile
    private var reconnectTask: ScheduledFuture<*>? = null

    val isConnected: Boolean
        get() = connectedFlag.get()

    val resolvedSocketPath: String
        get() = resolveSocketPath(socketPathOverride)

    fun addListener(listener: WtRadarClientListener) {
        listeners.add(listener)
    }

    fun removeListener(listener: WtRadarClientListener) {
        listeners.remove(listener)
    }

    fun updateOptions(socketPath: String? = socketPathOverride, autoReconnect: Boolean = this.autoReconnect) {
        this.socketPathOverride = socketPath
        this.autoReconnect = autoReconnect
        if (!autoReconnect) {
            cancelReconnectTask()
        }
    }

    /**
     * Open the IPC transport, start the NDJSON reader loop, and perform the
     * `ping` -> `pong` protocol handshake (`PROTOCOL_VERSION == 1`).
     */
    fun connect(): IpcResponse.Pong = synchronized(connectionLock) {
        check(!closedFlag.get()) { "WtRadarIpcClient is closed" }
        cancelReconnectTask()
        closeTransportOnly(IOException("Replacing existing IPC connection"))

        val endpoint = resolvedSocketPath
        val newTransport = openTransport(endpoint)
        transport = newTransport

        val thread = Thread({ readLoop(newTransport) }, "wt-radar-ipc-reader").apply {
            isDaemon = true
            start()
        }
        readerThread = thread

        val pong = try {
            ping()
        } catch (ex: Throwable) {
            closeTransportOnly(ex)
            throw ex
        }

        if (pong.protocolVersion != PROTOCOL_VERSION) {
            val err = IllegalStateException(
                "Unsupported wt-radar IPC protocol version ${pong.protocolVersion} (expected $PROTOCOL_VERSION)",
            )
            closeTransportOnly(err)
            throw err
        }

        connectedFlag.set(true)
        reconnectAttempt.set(0)
        notifyListeners { it.onConnected(pong) }
        pong
    }

    /** Connect asynchronously and schedule exponential-backoff retries if daemon is offline. */
    fun start() {
        if (closedFlag.get()) return
        scheduler.execute {
            if (closedFlag.get()) return@execute
            try {
                connect()
            } catch (ex: Throwable) {
                notifyListeners { it.onError(ex) }
                if (autoReconnect && !closedFlag.get()) {
                    scheduleReconnect()
                }
            }
        }
    }

    /** Force an immediate reconnect with a reset backoff schedule. */
    fun reconnect(): IpcResponse.Pong {
        reconnectAttempt.set(0)
        return connect()
    }

    fun ping(): IpcResponse.Pong {
        val resp = sendRequest(IpcRequest.Ping())
        return resp as? IpcResponse.Pong
            ?: error("Expected pong response, received ${resp::class.simpleName}")
    }

    fun getStatus(repoHash: String? = null): IpcResponse.Status {
        val resp = sendRequest(IpcRequest.GetStatus(repoHash = repoHash))
        return resp as? IpcResponse.Status
            ?: error("Expected status response, received ${resp::class.simpleName}")
    }

    fun checkFile(
        path: String,
        repoRoot: String? = null,
        worktreeId: String? = null,
    ): IpcResponse.FileCheckResult {
        val resp = sendRequest(
            IpcRequest.CheckFile(path = path, repoRoot = repoRoot, worktreeId = worktreeId),
        )
        return resp as? IpcResponse.FileCheckResult
            ?: error("Expected file_check_result response, received ${resp::class.simpleName}")
    }

    fun subscribe(
        repoHash: String? = null,
        minSeverity: Severity? = null,
    ): IpcResponse.Subscribed {
        val resp = sendRequest(
            IpcRequest.Subscribe(repoHash = repoHash, minSeverity = minSeverity),
        )
        return resp as? IpcResponse.Subscribed
            ?: error("Expected subscribed response, received ${resp::class.simpleName}")
    }

    fun unsubscribe(): IpcResponse.Unsubscribed {
        val resp = sendRequest(IpcRequest.Unsubscribe())
        return resp as? IpcResponse.Unsubscribed
            ?: error("Expected unsubscribed response, received ${resp::class.simpleName}")
    }

    override fun close() {
        if (!closedFlag.compareAndSet(false, true)) {
            return
        }
        cancelReconnectTask()
        closeTransportOnly(IOException("WtRadarIpcClient closed"))
        scheduler.shutdownNow()
        listeners.clear()
    }

    private fun openTransport(endpoint: String): IpcTransport {
        val isWindowsPipe = endpoint.startsWith("""\\.\pipe\""") ||
            System.getProperty("os.name").orEmpty().lowercase().startsWith("win")
        return if (isWindowsPipe) {
            WindowsNamedPipeTransport(endpoint)
        } else {
            UnixDomainTransport(endpoint)
        }
    }

    private fun sendRequest(request: IpcRequest): IpcResponse {
        val activeTransport = transport ?: throw IOException("Not connected to wt-radar daemon")
        val reqId = "req-${requestCounter.incrementAndGet()}"
        val tagged = withRequestId(request, reqId)
        val future = CompletableFuture<IpcResponse>()
        pending[reqId] = future
        pendingOrder.add(reqId)

        try {
            activeTransport.writeLine(encodeNdjson(tagged))
            return future.get(requestTimeoutMs, TimeUnit.MILLISECONDS)
        } catch (ex: java.util.concurrent.ExecutionException) {
            throw ex.cause ?: ex
        } finally {
            pending.remove(reqId)
            pendingOrder.remove(reqId)
        }
    }

    private fun withRequestId(request: IpcRequest, requestId: String): IpcRequest = when (request) {
        is IpcRequest.Ping -> request.copy(requestId = requestId)
        is IpcRequest.GetStatus -> request.copy(requestId = requestId)
        is IpcRequest.CheckFile -> request.copy(requestId = requestId)
        is IpcRequest.Subscribe -> request.copy(requestId = requestId)
        is IpcRequest.Unsubscribe -> request.copy(requestId = requestId)
    }

    private fun readLoop(activeTransport: IpcTransport) {
        var disconnectCause: Throwable? = null
        try {
            while (!closedFlag.get() && transport === activeTransport) {
                val line = activeTransport.readLine() ?: break
                if (line.isBlank()) continue
                try {
                    handleIncoming(decodeNdjson(line))
                } catch (parseErr: Throwable) {
                    notifyListeners { it.onError(parseErr) }
                }
            }
        } catch (ioErr: Throwable) {
            disconnectCause = ioErr
        } finally {
            if (transport === activeTransport) {
                val wasConnected = connectedFlag.getAndSet(false)
                transport = null
                runCatching { activeTransport.close() }
                failAllPending(disconnectCause ?: IOException("IPC connection closed"))
                if (wasConnected) {
                    notifyListeners { it.onDisconnected(disconnectCause) }
                }
                if (autoReconnect && !closedFlag.get()) {
                    scheduleReconnect()
                }
            }
        }
    }

    private fun handleIncoming(message: IpcIncomingMessage) {
        when (message) {
            is IpcEvent.StatusUpdate -> notifyListeners { it.onStatusUpdate(message) }
            is IpcEvent.CollisionNotification -> notifyListeners { it.onCollisionNotification(message) }
            is IpcEvent.CollisionResolved -> notifyListeners { it.onCollisionResolved(message) }
            is IpcResponse -> {
                val key = message.requestId?.takeIf { pending.containsKey(it) }
                    ?: pendingOrder.poll()
                    ?: return
                pendingOrder.remove(key)
                val future = pending.remove(key) ?: return
                if (message is IpcResponse.ErrorResponse) {
                    future.completeExceptionally(DaemonIpcException(message.code, message.message))
                } else {
                    future.complete(message)
                }
            }
        }
    }

    private fun closeTransportOnly(reason: Throwable) {
        val existing = transport
        transport = null
        connectedFlag.set(false)
        failAllPending(reason)
        existing?.close()
    }

    private fun failAllPending(reason: Throwable) {
        val entries = pending.entries.toList()
        pending.clear()
        pendingOrder.clear()
        for ((_, future) in entries) {
            future.completeExceptionally(reason)
        }
    }

    private fun scheduleReconnect() {
        if (closedFlag.get() || !autoReconnect) return
        synchronized(this) {
            if (reconnectTask != null && !reconnectTask!!.isDone) return
            val attempt = reconnectAttempt.incrementAndGet()
            val shift = min(attempt - 1, 20)
            val delayMs = min(initialBackoffMs shl shift, maxBackoffMs)
            notifyListeners { it.onReconnecting(attempt, delayMs) }

            reconnectTask = scheduler.schedule(
                {
                    reconnectTask = null
                    if (closedFlag.get() || !autoReconnect) return@schedule
                    try {
                        connect()
                    } catch (ex: Throwable) {
                        notifyListeners { it.onError(ex) }
                        if (autoReconnect && !closedFlag.get()) {
                            scheduleReconnect()
                        }
                    }
                },
                delayMs,
                TimeUnit.MILLISECONDS,
            )
        }
    }

    private fun cancelReconnectTask() {
        synchronized(this) {
            reconnectTask?.cancel(false)
            reconnectTask = null
        }
    }

    private inline fun notifyListeners(action: (WtRadarClientListener) -> Unit) {
        for (listener in listeners) {
            runCatching { action(listener) }
        }
    }
}

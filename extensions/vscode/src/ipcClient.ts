import { EventEmitter } from 'events';
import * as net from 'net';
import {
  CheckFileRequest,
  CollisionNotificationEvent,
  CollisionResolvedEvent,
  decodeNdjson,
  encodeNdjson,
  FileCheckResultResponse,
  GetStatusRequest,
  IpcIncomingMessage,
  IpcRequest,
  IpcResponse,
  isIpcEvent,
  isIpcResponse,
  PingRequest,
  PongResponse,
  PROTOCOL_VERSION,
  resolveSocketPath,
  Severity,
  StatusResponse,
  StatusUpdateEvent,
  SubscribedResponse,
  SubscribeRequest,
  UnsubscribedResponse,
  UnsubscribeRequest,
} from './protocol';

export interface IpcClientOptions {
  /** Optional explicit socket/pipe path override. */
  socketPath?: string;
  /** Whether to reconnect automatically with exponential backoff. Default: true. */
  autoReconnect?: boolean;
  /** Initial reconnect delay in milliseconds. Default: 500. */
  initialBackoffMs?: number;
  /** Maximum reconnect delay in milliseconds. Default: 30000. */
  maxBackoffMs?: number;
  /** Per-request timeout in milliseconds. Default: 5000. */
  requestTimeoutMs?: number;
}

export class DaemonIpcError extends Error {
  public readonly code: string;

  constructor(code: string, message: string) {
    super(`wt-radar daemon error [${code}]: ${message}`);
    this.name = 'DaemonIpcError';
    this.code = code;
  }
}

interface PendingRequest {
  resolve: (response: IpcResponse) => void;
  reject: (err: Error) => void;
  timer: NodeJS.Timeout;
}

export interface WtRadarIpcClientEvents {
  connected: (pong: PongResponse) => void;
  disconnected: (reason?: Error) => void;
  reconnecting: (attempt: number, delayMs: number) => void;
  error: (err: Error) => void;
  status_update: (event: StatusUpdateEvent) => void;
  collision_notification: (event: CollisionNotificationEvent) => void;
  collision_resolved: (event: CollisionResolvedEvent) => void;
}

export declare interface WtRadarIpcClient {
  on<K extends keyof WtRadarIpcClientEvents>(event: K, listener: WtRadarIpcClientEvents[K]): this;
  once<K extends keyof WtRadarIpcClientEvents>(event: K, listener: WtRadarIpcClientEvents[K]): this;
  off<K extends keyof WtRadarIpcClientEvents>(event: K, listener: WtRadarIpcClientEvents[K]): this;
  emit<K extends keyof WtRadarIpcClientEvents>(
    event: K,
    ...args: Parameters<WtRadarIpcClientEvents[K]>
  ): boolean;
}

/**
 * Zero-dependency Node `net.Socket` NDJSON client for the local `wt-radar` daemon.
 *
 * Supports Unix domain sockets on macOS/Linux and named pipes (`\\.\pipe\wt-radar`)
 * on Windows, `request_id` correlation, streaming `IpcEvent` subscriptions, and
 * exponential-backoff auto-reconnect.
 */
export class WtRadarIpcClient extends EventEmitter {
  private socket: net.Socket | null = null;
  private buffer = '';
  private requestCounter = 0;
  private readonly pending = new Map<string, PendingRequest>();
  private readonly pendingOrder: string[] = [];
  private reconnectTimer: NodeJS.Timeout | null = null;
  private reconnectAttempt = 0;
  private isConnectedFlag = false;
  private manuallyClosed = false;
  private connectingPromise: Promise<PongResponse> | null = null;

  private socketPathOverride: string | undefined;
  private autoReconnect: boolean;
  private readonly initialBackoffMs: number;
  private readonly maxBackoffMs: number;
  private readonly requestTimeoutMs: number;

  constructor(options: IpcClientOptions = {}) {
    super();
    this.socketPathOverride = options.socketPath;
    this.autoReconnect = options.autoReconnect ?? true;
    this.initialBackoffMs = options.initialBackoffMs ?? 500;
    this.maxBackoffMs = options.maxBackoffMs ?? 30_000;
    this.requestTimeoutMs = options.requestTimeoutMs ?? 5_000;
  }

  public get connected(): boolean {
    return this.isConnectedFlag;
  }

  public get resolvedSocketPath(): string {
    return resolveSocketPath(this.socketPathOverride);
  }

  public updateOptions(options: { socketPath?: string; autoReconnect?: boolean }): void {
    if ('socketPath' in options) {
      this.socketPathOverride = options.socketPath;
    }
    if (typeof options.autoReconnect === 'boolean') {
      this.autoReconnect = options.autoReconnect;
      if (!this.autoReconnect) {
        this.clearReconnectTimer();
      }
    }
  }

  /**
   * Open the IPC socket and perform a `ping` -> `pong` handshake validating
   * `PROTOCOL_VERSION === 1`.
   */
  public async connect(): Promise<PongResponse> {
    if (this.connectingPromise) {
      return this.connectingPromise;
    }

    this.manuallyClosed = false;
    this.clearReconnectTimer();

    const promise = this.connectInternal();
    this.connectingPromise = promise;
    try {
      return await promise;
    } finally {
      if (this.connectingPromise === promise) {
        this.connectingPromise = null;
      }
    }
  }

  /**
   * Connect in the background, automatically scheduling exponential-backoff
   * retries if the local daemon is not yet running.
   */
  public start(): void {
    this.manuallyClosed = false;
    this.connect().catch((err: unknown) => {
      const error = err instanceof Error ? err : new Error(String(err));
      this.emitErrorSafe(error);
      if (this.autoReconnect && !this.manuallyClosed) {
        this.scheduleReconnect();
      }
    });
  }

  /** Force an immediate reconnect, resetting the backoff schedule. */
  public async reconnect(): Promise<PongResponse> {
    this.clearReconnectTimer();
    this.reconnectAttempt = 0;
    this.closeSocketOnly(new Error('Reconnecting to wt-radar daemon'));
    return this.connect();
  }

  /** Permanently disconnect and stop any pending auto-reconnect timers. */
  public disconnect(): void {
    this.manuallyClosed = true;
    this.clearReconnectTimer();
    this.closeSocketOnly(new Error('IPC client disconnected'));
  }

  public dispose(): void {
    this.disconnect();
    this.removeAllListeners();
  }

  public async ping(): Promise<PongResponse> {
    const req: PingRequest = { type: 'ping' };
    const resp = await this.sendRequest(req);
    if (resp.type !== 'pong') {
      throw new Error(`Expected "pong" response, received "${resp.type}"`);
    }
    return resp;
  }

  public async getStatus(repoHash?: string): Promise<StatusResponse> {
    const req: GetStatusRequest = {
      type: 'get_status',
      ...(repoHash ? { repo_hash: repoHash } : {}),
    };
    const resp = await this.sendRequest(req);
    if (resp.type !== 'status') {
      throw new Error(`Expected "status" response, received "${resp.type}"`);
    }
    return resp;
  }

  public async checkFile(
    filePath: string,
    repoRoot?: string,
    worktreeId?: string,
  ): Promise<FileCheckResultResponse> {
    const req: CheckFileRequest = {
      type: 'check_file',
      path: filePath,
      ...(repoRoot ? { repo_root: repoRoot } : {}),
      ...(worktreeId ? { worktree_id: worktreeId } : {}),
    };
    const resp = await this.sendRequest(req);
    if (resp.type !== 'file_check_result') {
      throw new Error(`Expected "file_check_result" response, received "${resp.type}"`);
    }
    return resp;
  }

  public async subscribe(options?: {
    repoHash?: string;
    minSeverity?: Severity;
  }): Promise<SubscribedResponse> {
    const req: SubscribeRequest = {
      type: 'subscribe',
      ...(options?.repoHash ? { repo_hash: options.repoHash } : {}),
      ...(options?.minSeverity ? { min_severity: options.minSeverity } : {}),
    };
    const resp = await this.sendRequest(req);
    if (resp.type !== 'subscribed') {
      throw new Error(`Expected "subscribed" response, received "${resp.type}"`);
    }
    return resp;
  }

  public async unsubscribe(): Promise<UnsubscribedResponse> {
    const req: UnsubscribeRequest = { type: 'unsubscribe' };
    const resp = await this.sendRequest(req);
    if (resp.type !== 'unsubscribed') {
      throw new Error(`Expected "unsubscribed" response, received "${resp.type}"`);
    }
    return resp;
  }

  private async connectInternal(): Promise<PongResponse> {
    this.closeSocketOnly(new Error('Replacing existing IPC connection'));

    const endpoint = this.resolvedSocketPath;
    const socket = net.createConnection(endpoint);
    socket.setEncoding('utf8');
    this.socket = socket;
    this.buffer = '';

    await new Promise<void>((resolve, reject) => {
      const onConnect = (): void => {
        cleanup();
        resolve();
      };
      const onError = (err: Error): void => {
        cleanup();
        reject(err);
      };
      const onClose = (): void => {
        cleanup();
        reject(new Error(`Socket closed before connect completed (${endpoint})`));
      };
      const cleanup = (): void => {
        socket.off('connect', onConnect);
        socket.off('error', onError);
        socket.off('close', onClose);
      };
      socket.once('connect', onConnect);
      socket.once('error', onError);
      socket.once('close', onClose);
    });

    socket.on('data', (chunk: string | Buffer) => {
      const text = typeof chunk === 'string' ? chunk : chunk.toString('utf8');
      this.onData(text);
    });

    socket.on('error', (err: Error) => {
      this.emitErrorSafe(err);
    });

    socket.on('close', () => {
      if (this.socket !== socket) {
        return;
      }
      const wasConnected = this.isConnectedFlag;
      this.socket = null;
      this.isConnectedFlag = false;
      this.buffer = '';
      this.rejectAllPending(new Error('IPC connection closed'));
      if (wasConnected) {
        this.emit('disconnected');
      }
      if (this.autoReconnect && !this.manuallyClosed) {
        this.scheduleReconnect();
      }
    });

    const pong = await this.ping();
    if (pong.protocol_version !== PROTOCOL_VERSION) {
      this.closeSocketOnly(
        new Error(
          `Unsupported wt-radar IPC protocol version ${pong.protocol_version} (expected ${PROTOCOL_VERSION})`,
        ),
      );
      throw new Error(
        `Unsupported wt-radar IPC protocol version ${pong.protocol_version} (expected ${PROTOCOL_VERSION})`,
      );
    }

    this.isConnectedFlag = true;
    this.reconnectAttempt = 0;
    this.emit('connected', pong);
    return pong;
  }

  private sendRequest(request: IpcRequest): Promise<IpcResponse> {
    const socket = this.socket;
    if (!socket || socket.destroyed) {
      return Promise.reject(new Error('Not connected to wt-radar daemon'));
    }

    const requestId = `req-${++this.requestCounter}`;
    const payload: IpcRequest = { ...request, request_id: requestId };
    const wire = encodeNdjson(payload);

    return new Promise<IpcResponse>((resolve, reject) => {
      const timer = setTimeout(() => {
        this.removePending(requestId);
        reject(new Error(`IPC request "${request.type}" (${requestId}) timed out after ${this.requestTimeoutMs}ms`));
      }, this.requestTimeoutMs);
      timer.unref?.();

      this.pending.set(requestId, { resolve, reject, timer });
      this.pendingOrder.push(requestId);

      socket.write(wire, 'utf8', (err?: Error | null) => {
        if (err) {
          const entry = this.removePending(requestId);
          if (entry) {
            entry.reject(err);
          }
        }
      });
    });
  }

  private onData(chunk: string): void {
    this.buffer += chunk;

    let newlineIndex = this.buffer.indexOf('\n');
    while (newlineIndex !== -1) {
      const rawLine = this.buffer.slice(0, newlineIndex);
      this.buffer = this.buffer.slice(newlineIndex + 1);
      newlineIndex = this.buffer.indexOf('\n');

      if (rawLine.trim().length === 0) {
        continue;
      }

      try {
        const msg = decodeNdjson(rawLine);
        this.handleMessage(msg);
      } catch (err: unknown) {
        const error = err instanceof Error ? err : new Error(String(err));
        this.emitErrorSafe(error);
      }
    }
  }

  private handleMessage(msg: IpcIncomingMessage): void {
    if (isIpcEvent(msg)) {
      switch (msg.type) {
        case 'status_update':
          this.emit('status_update', msg);
          break;
        case 'collision_notification':
          this.emit('collision_notification', msg);
          break;
        case 'collision_resolved':
          this.emit('collision_resolved', msg);
          break;
      }
      return;
    }

    if (isIpcResponse(msg)) {
      let pendingKey = msg.request_id;
      if (!pendingKey || !this.pending.has(pendingKey)) {
        pendingKey = this.pendingOrder[0];
      }
      if (!pendingKey) {
        return;
      }
      const entry = this.removePending(pendingKey);
      if (!entry) {
        return;
      }
      if (msg.type === 'error') {
        entry.reject(new DaemonIpcError(msg.code, msg.message));
      } else {
        entry.resolve(msg);
      }
    }
  }

  private removePending(requestId: string): PendingRequest | undefined {
    const entry = this.pending.get(requestId);
    if (!entry) {
      return undefined;
    }
    clearTimeout(entry.timer);
    this.pending.delete(requestId);
    const idx = this.pendingOrder.indexOf(requestId);
    if (idx !== -1) {
      this.pendingOrder.splice(idx, 1);
    }
    return entry;
  }

  private rejectAllPending(err: Error): void {
    for (const [, entry] of this.pending) {
      clearTimeout(entry.timer);
      entry.reject(err);
    }
    this.pending.clear();
    this.pendingOrder.length = 0;
  }

  private closeSocketOnly(reason: Error): void {
    const socket = this.socket;
    this.socket = null;
    this.isConnectedFlag = false;
    this.buffer = '';
    this.rejectAllPending(reason);
    if (socket && !socket.destroyed) {
      socket.destroy();
    }
  }

  private scheduleReconnect(): void {
    if (this.reconnectTimer || this.manuallyClosed || !this.autoReconnect) {
      return;
    }

    const attempt = ++this.reconnectAttempt;
    const delayMs = Math.min(
      this.initialBackoffMs * Math.pow(2, attempt - 1),
      this.maxBackoffMs,
    );

    this.emit('reconnecting', attempt, delayMs);

    this.reconnectTimer = setTimeout(() => {
      this.reconnectTimer = null;
      if (this.manuallyClosed || !this.autoReconnect) {
        return;
      }
      this.connect().catch((err: unknown) => {
        const error = err instanceof Error ? err : new Error(String(err));
        this.emitErrorSafe(error);
        if (this.autoReconnect && !this.manuallyClosed) {
          this.scheduleReconnect();
        }
      });
    }, delayMs);
    this.reconnectTimer.unref?.();
  }

  private clearReconnectTimer(): void {
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
  }

  private emitErrorSafe(err: Error): void {
    if (this.listenerCount('error') > 0) {
      this.emit('error', err);
    }
  }
}

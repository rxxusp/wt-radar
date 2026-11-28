import * as assert from 'node:assert/strict';
import * as fs from 'node:fs';
import * as net from 'node:net';
import * as os from 'node:os';
import * as path from 'node:path';
import { describe, it } from 'node:test';
import { DaemonIpcError, WtRadarIpcClient } from '../ipcClient';
import {
  CollisionEvent,
  CollisionNotificationEvent,
  CollisionResolvedEvent,
  decodeNdjson,
  encodeNdjson,
  IpcEvent,
  IpcRequest,
  IpcResponse,
  PROTOCOL_VERSION,
  resolveSocketPath,
  StatusUpdateEvent,
  WINDOWS_PIPE_NAME,
  WorktreeState,
} from '../protocol';

function makeTempSocketPath(prefix: string): { dir: string; socketPath: string } {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `${prefix}-`));
  return { dir, socketPath: path.join(dir, 'wt-radar.sock') };
}

function cleanupTempDir(dir: string): void {
  fs.rmSync(dir, { recursive: true, force: true });
}

interface MockDaemonHandle {
  server: net.Server;
  sockets: Set<net.Socket>;
  pushEvent: (event: IpcEvent, splitInChunks?: boolean) => Promise<void>;
  close: () => Promise<void>;
}

async function startMockDaemon(
  socketPath: string,
  handler: (req: IpcRequest, socket: net.Socket) => IpcResponse | null | Promise<IpcResponse | null>,
): Promise<MockDaemonHandle> {
  if (fs.existsSync(socketPath)) {
    fs.unlinkSync(socketPath);
  }
  const sockets = new Set<net.Socket>();

  const server = net.createServer((socket) => {
    sockets.add(socket);
    socket.setEncoding('utf8');
    let buf = '';

    socket.on('data', (chunk: string) => {
      buf += chunk;
      let idx = buf.indexOf('\n');
      while (idx !== -1) {
        const line = buf.slice(0, idx).trim();
        buf = buf.slice(idx + 1);
        idx = buf.indexOf('\n');
        if (!line) {
          continue;
        }
        const req = JSON.parse(line) as IpcRequest;
        Promise.resolve(handler(req, socket)).then((resp) => {
          if (resp && !socket.destroyed) {
            socket.write(`${JSON.stringify(resp)}\n`);
          }
        });
      }
    });

    socket.on('close', () => {
      sockets.delete(socket);
    });
  });

  await new Promise<void>((resolve, reject) => {
    server.once('error', reject);
    server.listen(socketPath, () => {
      server.off('error', reject);
      resolve();
    });
  });

  return {
    server,
    sockets,
    pushEvent(event: IpcEvent, splitInChunks = false): Promise<void> {
      const wire = `${JSON.stringify(event)}\n`;
      const pending: Promise<void>[] = [];
      for (const s of sockets) {
        if (s.destroyed) {
          continue;
        }
        if (splitInChunks) {
          const mid = Math.floor(wire.length / 2);
          s.write(wire.slice(0, mid));
          pending.push(
            new Promise<void>((resolve) => {
              setTimeout(() => {
                if (!s.destroyed) {
                  s.write(wire.slice(mid));
                }
                resolve();
              }, 10);
            }),
          );
        } else {
          s.write(wire);
        }
      }
      return Promise.all(pending).then(() => undefined);
    },
    async close(): Promise<void> {
      for (const s of sockets) {
        s.destroy();
      }
      sockets.clear();
      await new Promise<void>((resolve) => server.close(() => resolve()));
    },
  };
}

const SAMPLE_WORKTREE: WorktreeState = {
  worktree_id: 'wt-local',
  repo_hash: 'repo-abc',
  branch_hash: 'branch-123',
  local_branch: 'feat/auth',
  local_root: '/workspace/repo',
  developer_id: 'alice',
  agent_id: 'cursor-agent',
  base_commit_hash: 'deadbeef',
  changes: [
    {
      path_hash: 'path-lib-rs',
      local_path: 'src/lib.rs',
      kind: 'modified',
      hunks: [{ start_line: 10, end_line: 24 }],
      symbols: [],
      is_critical_asset: false,
      modified_at_ms: 1_700_000_000_000,
    },
  ],
  updated_at_ms: 1_700_000_000_100,
  lease_ttl_secs: 60,
};

const SAMPLE_COLLISION: CollisionEvent = {
  event_id: 'evt-1',
  repo_hash: 'repo-abc',
  path_hash: 'path-lib-rs',
  local_path: 'src/lib.rs',
  tier: 'tier2_hunk',
  severity: 'warn',
  local_worktree_id: 'wt-local',
  remote_worktree_id: 'wt-peer',
  remote_developer_id: 'bob',
  remote_agent_id: 'claude-code',
  overlapping_ranges: [{ start_line: 12, end_line: 20 }],
  overlapping_symbol_hashes: [],
  summary: 'Overlapping hunk in src/lib.rs',
  detected_at_ms: 1_700_000_000_200,
};

describe('protocol helpers', () => {
  it('resolves socket paths identically to wt-radar-proto default_socket_path()', () => {
    assert.equal(
      resolveSocketPath('/custom/override.sock', { WT_RADAR_SOCKET: '/env.sock' }, 'darwin', '/tmp'),
      '/custom/override.sock',
    );
    assert.equal(
      resolveSocketPath('', { WT_RADAR_SOCKET: '/env/wt.sock' }, 'linux', '/tmp'),
      '/env/wt.sock',
    );
    assert.equal(
      resolveSocketPath(undefined, {}, 'win32', 'C:\\Temp'),
      WINDOWS_PIPE_NAME,
    );
    assert.equal(
      resolveSocketPath(undefined, { XDG_RUNTIME_DIR: '/run/user/1000', USER: 'alice' }, 'linux', '/tmp'),
      '/run/user/1000/wt-radar.sock',
    );
    assert.equal(
      resolveSocketPath(undefined, { USER: 'alice.smith@acme!' }, 'darwin', '/tmp'),
      path.join('/tmp', 'wt-radar-alicesmithacme.sock'),
    );
    assert.equal(
      resolveSocketPath(undefined, { USER: '!!!' }, 'darwin', '/tmp'),
      path.join('/tmp', 'wt-radar-default.sock'),
    );
  });

  it('encodes and decodes NDJSON and rejects invalid lines', () => {
    const wire = encodeNdjson({ type: 'ping', request_id: 'r1' });
    assert.ok(wire.endsWith('\n'));
    assert.equal(wire.split('\n').length, 2);

    const decoded = decodeNdjson(
      '{"type":"pong","request_id":"r1","protocol_version":1,"daemon_version":"1.0.0","uptime_secs":42}\n',
    );
    assert.equal(decoded.type, 'pong');

    assert.throws(() => decodeNdjson('   \n'), /Empty IPC message line/);
    assert.throws(() => decodeNdjson('{"type":"bogus"}\n'), /Unknown IPC message type/);
  });
});

describe('WtRadarIpcClient over real Unix domain socket', () => {
  it('completes ping handshake, get_status, check_file, and request_id correlation', async () => {
    const { dir, socketPath } = makeTempSocketPath('wtr-ipc');
    const daemon = await startMockDaemon(socketPath, async (req) => {
      switch (req.type) {
        case 'ping':
          return {
            type: 'pong',
            request_id: req.request_id,
            protocol_version: PROTOCOL_VERSION,
            daemon_version: '1.0.0',
            uptime_secs: 99,
          };
        case 'get_status':
          // Delay get_status slightly so check_file replies first, proving request_id correlation.
          await new Promise((r) => setTimeout(r, 25));
          return {
            type: 'status',
            request_id: req.request_id,
            active_worktrees: [SAMPLE_WORKTREE],
            active_collisions: [SAMPLE_COLLISION],
            hub_connected: true,
            rss_bytes: 12_345_678,
          };
        case 'check_file':
          return {
            type: 'file_check_result',
            request_id: req.request_id,
            path: req.path,
            path_hash: 'path-lib-rs',
            collisions: [SAMPLE_COLLISION],
            highest_severity: 'warn',
            is_critical_asset: false,
          };
        case 'subscribe':
          return {
            type: 'subscribed',
            request_id: req.request_id,
            subscription_id: 'sub-1',
          };
        case 'unsubscribe':
          return {
            type: 'unsubscribed',
            request_id: req.request_id,
          };
      }
    });

    const client = new WtRadarIpcClient({ socketPath, autoReconnect: false });
    try {
      const pong = await client.connect();
      assert.equal(pong.protocol_version, PROTOCOL_VERSION);
      assert.equal(pong.daemon_version, '1.0.0');
      assert.equal(client.connected, true);

      const [status, check] = await Promise.all([
        client.getStatus(),
        client.checkFile('src/lib.rs', '/workspace/repo', 'wt-local'),
      ]);

      assert.equal(status.active_worktrees.length, 1);
      assert.equal(status.active_collisions[0].event_id, 'evt-1');
      assert.equal(status.hub_connected, true);

      assert.equal(check.path, 'src/lib.rs');
      assert.equal(check.highest_severity, 'warn');
      assert.equal(check.collisions.length, 1);
    } finally {
      client.dispose();
      await daemon.close();
      cleanupTempDir(dir);
    }
  });

  it('streams subscribe -> status_update, collision_notification, collision_resolved -> unsubscribe', async () => {
    const { dir, socketPath } = makeTempSocketPath('wtr-sub');
    let observedMinSeverity: string | undefined;

    const daemon = await startMockDaemon(socketPath, (req) => {
      switch (req.type) {
        case 'ping':
          return {
            type: 'pong',
            request_id: req.request_id,
            protocol_version: PROTOCOL_VERSION,
            daemon_version: '1.0.0',
            uptime_secs: 10,
          };
        case 'subscribe':
          observedMinSeverity = req.min_severity;
          return {
            type: 'subscribed',
            request_id: req.request_id,
            subscription_id: 'sub-42',
          };
        case 'unsubscribe':
          return {
            type: 'unsubscribed',
            request_id: req.request_id,
          };
        default:
          return {
            type: 'error',
            request_id: req.request_id,
            code: 'UNSUPPORTED',
            message: 'not used in this test',
          };
      }
    });

    const client = new WtRadarIpcClient({ socketPath, autoReconnect: false });
    try {
      await client.connect();
      const sub = await client.subscribe({ minSeverity: 'warn' });
      assert.equal(sub.subscription_id, 'sub-42');
      assert.equal(observedMinSeverity, 'warn');

      const statusEvtPromise = new Promise<StatusUpdateEvent>((resolve) =>
        client.once('status_update', resolve),
      );
      const notifyEvtPromise = new Promise<CollisionNotificationEvent>((resolve) =>
        client.once('collision_notification', resolve),
      );
      const resolvedEvtPromise = new Promise<CollisionResolvedEvent>((resolve) =>
        client.once('collision_resolved', resolve),
      );

      await daemon.pushEvent({
        type: 'status_update',
        active_worktrees: 3,
        collision_count: 1,
        highest_severity: 'warn',
        hub_connected: true,
        timestamp_ms: 1_700_000_001_000,
      });

      // Push split across two chunks to verify NDJSON stream reassembly.
      await daemon.pushEvent(
        {
          type: 'collision_notification',
          collision: SAMPLE_COLLISION,
          timestamp_ms: 1_700_000_001_500,
        },
        true,
      );

      await daemon.pushEvent({
        type: 'collision_resolved',
        event_id: 'evt-1',
        path_hash: 'path-lib-rs',
        timestamp_ms: 1_700_000_002_000,
      });

      const [statusEvt, notifyEvt, resolvedEvt] = await Promise.all([
        statusEvtPromise,
        notifyEvtPromise,
        resolvedEvtPromise,
      ]);

      assert.equal(statusEvt.active_worktrees, 3);
      assert.equal(notifyEvt.collision.remote_developer_id, 'bob');
      assert.equal(resolvedEvt.event_id, 'evt-1');

      const unsub = await client.unsubscribe();
      assert.equal(unsub.type, 'unsubscribed');
    } finally {
      client.dispose();
      await daemon.close();
      cleanupTempDir(dir);
    }
  });

  it('rejects daemon error responses and incompatible protocol versions', async () => {
    const { dir, socketPath } = makeTempSocketPath('wtr-err');
    let protocolVersion: number = PROTOCOL_VERSION;

    const daemon = await startMockDaemon(socketPath, (req) => {
      if (req.type === 'ping') {
        return {
          type: 'pong',
          request_id: req.request_id,
          protocol_version: protocolVersion,
          daemon_version: '1.0.0',
          uptime_secs: 1,
        };
      }
      return {
        type: 'error',
        request_id: req.request_id,
        code: 'INVALID_PATH',
        message: 'path is outside repository',
      };
    });

    const client = new WtRadarIpcClient({ socketPath, autoReconnect: false });
    try {
      await client.connect();
      await assert.rejects(
        () => client.checkFile('../outside.rs'),
        (err: unknown) =>
          err instanceof DaemonIpcError &&
          err.code === 'INVALID_PATH' &&
          err.message.includes('outside repository'),
      );
      client.disconnect();

      protocolVersion = 99;
      await assert.rejects(
        () => client.connect(),
        /Unsupported wt-radar IPC protocol version 99/,
      );
    } finally {
      client.dispose();
      await daemon.close();
      cleanupTempDir(dir);
    }
  });

  it('auto-reconnects with exponential backoff after daemon restart', async () => {
    const { dir, socketPath } = makeTempSocketPath('wtr-reconnect');
    let uptime = 10;

    const handler = (req: IpcRequest): IpcResponse => {
      if (req.type === 'ping') {
        return {
          type: 'pong',
          request_id: req.request_id,
          protocol_version: PROTOCOL_VERSION,
          daemon_version: '1.0.0',
          uptime_secs: uptime,
        };
      }
      return {
        type: 'unsubscribed',
        request_id: req.request_id,
      };
    };

    let daemon = await startMockDaemon(socketPath, handler);
    const client = new WtRadarIpcClient({
      socketPath,
      autoReconnect: true,
      initialBackoffMs: 40,
      maxBackoffMs: 160,
    });

    try {
      const reconnectDelays: number[] = [];
      client.on('reconnecting', (_attempt, delayMs) => {
        reconnectDelays.push(delayMs);
      });

      await client.connect();

      const disconnectedPromise = new Promise<void>((resolve) =>
        client.once('disconnected', () => resolve()),
      );

      // Shut down daemon completely so first reconnect attempt(s) fail and trigger backoff.
      await daemon.close();
      await disconnectedPromise;
      assert.equal(client.connected, false);

      // Wait briefly so at least one backoff cycle fires, then restart daemon.
      await new Promise((r) => setTimeout(r, 95));
      uptime = 200;

      const reconnectedPromise = new Promise<number>((resolve) =>
        client.once('connected', (pong) => resolve(pong.uptime_secs)),
      );
      daemon = await startMockDaemon(socketPath, handler);

      const newUptime = await reconnectedPromise;
      assert.equal(newUptime, 200);
      assert.equal(client.connected, true);
      assert.ok(reconnectDelays.length >= 1);
      assert.equal(reconnectDelays[0], 40);
    } finally {
      client.dispose();
      await daemon.close();
      cleanupTempDir(dir);
    }
  });
});

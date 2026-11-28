import * as os from 'os';
import * as path from 'path';

/** Frozen IPC protocol version negotiated via `ping`/`pong`. */
export const PROTOCOL_VERSION = 1 as const;

/** Environment variable overriding the default local IPC socket/pipe path. */
export const SOCKET_PATH_ENV = 'WT_RADAR_SOCKET' as const;

/** Default Windows named pipe path. */
export const WINDOWS_PIPE_NAME = '\\\\.\\pipe\\wt-radar' as const;

/** 1-indexed inclusive line range within a file. */
export interface LineRange {
  start_line: number;
  end_line: number;
}

/** Kind of modification observed on a file in a worktree. */
export type ChangeKind = 'added' | 'modified' | 'deleted' | 'renamed';

/** AST symbol category used for Tier 3 semantic collision detection. */
export type SymbolKind =
  | 'function'
  | 'method'
  | 'struct'
  | 'class'
  | 'interface'
  | 'trait'
  | 'enum'
  | 'type_alias'
  | 'constant'
  | 'module'
  | 'import'
  | 'other';

/** A hashed AST symbol extracted from a modified file. */
export interface HashedSymbol {
  symbol_hash: string;
  kind: SymbolKind;
  range: LineRange;
  signature_hash: string;
  local_name?: string;
}

/** A single modified file within a worktree. */
export interface FileChange {
  path_hash: string;
  local_path?: string;
  kind: ChangeKind;
  hunks: LineRange[];
  symbols: HashedSymbol[];
  is_critical_asset: boolean;
  critical_rule_id?: string;
  modified_at_ms: number;
}

/** Snapshot of a single Git worktree's active uncommitted/in-flight state. */
export interface WorktreeState {
  worktree_id: string;
  repo_hash: string;
  branch_hash: string;
  local_branch?: string;
  local_root?: string;
  developer_id: string;
  agent_id?: string;
  base_commit_hash: string;
  changes: FileChange[];
  updated_at_ms: number;
  lease_ttl_secs: number;
}

/** Four-tier collision hierarchy ordered from lowest to highest precision/impact. */
export type CollisionTier =
  | 'tier1_path'
  | 'tier2_hunk'
  | 'tier3_ast_semantic'
  | 'tier4_critical_asset';

/** Policy enforcement severity level. */
export type Severity = 'info' | 'warn' | 'block';

/** A collision detected between a local worktree and a peer worktree. */
export interface CollisionEvent {
  event_id: string;
  repo_hash: string;
  path_hash: string;
  local_path?: string;
  tier: CollisionTier;
  severity: Severity;
  local_worktree_id: string;
  remote_worktree_id: string;
  remote_developer_id: string;
  remote_agent_id?: string;
  overlapping_ranges: LineRange[];
  overlapping_symbol_hashes: string[];
  rule_id?: string;
  summary: string;
  detected_at_ms: number;
}

// ---------------------------------------------------------------------------
// IPC Requests (Client -> Daemon)
// ---------------------------------------------------------------------------

export interface PingRequest {
  type: 'ping';
  request_id?: string;
}

export interface GetStatusRequest {
  type: 'get_status';
  request_id?: string;
  repo_hash?: string;
}

export interface CheckFileRequest {
  type: 'check_file';
  request_id?: string;
  path: string;
  repo_root?: string;
  worktree_id?: string;
}

export interface SubscribeRequest {
  type: 'subscribe';
  request_id?: string;
  repo_hash?: string;
  min_severity?: Severity;
}

export interface UnsubscribeRequest {
  type: 'unsubscribe';
  request_id?: string;
}

export type IpcRequest =
  | PingRequest
  | GetStatusRequest
  | CheckFileRequest
  | SubscribeRequest
  | UnsubscribeRequest;

// ---------------------------------------------------------------------------
// IPC Responses (Daemon -> Client synchronous replies)
// ---------------------------------------------------------------------------

export interface PongResponse {
  type: 'pong';
  request_id?: string;
  protocol_version: number;
  daemon_version: string;
  uptime_secs: number;
}

export interface StatusResponse {
  type: 'status';
  request_id?: string;
  active_worktrees: WorktreeState[];
  active_collisions: CollisionEvent[];
  hub_connected: boolean;
  rss_bytes: number;
}

export interface FileCheckResultResponse {
  type: 'file_check_result';
  request_id?: string;
  path: string;
  path_hash: string;
  collisions: CollisionEvent[];
  highest_severity?: Severity;
  is_critical_asset: boolean;
}

export interface SubscribedResponse {
  type: 'subscribed';
  request_id?: string;
  subscription_id: string;
}

export interface UnsubscribedResponse {
  type: 'unsubscribed';
  request_id?: string;
}

export interface ErrorResponse {
  type: 'error';
  request_id?: string;
  code: string;
  message: string;
}

export type IpcResponse =
  | PongResponse
  | StatusResponse
  | FileCheckResultResponse
  | SubscribedResponse
  | UnsubscribedResponse
  | ErrorResponse;

// ---------------------------------------------------------------------------
// IPC Push Events (Daemon -> Subscribed Client)
// ---------------------------------------------------------------------------

export interface StatusUpdateEvent {
  type: 'status_update';
  active_worktrees: number;
  collision_count: number;
  highest_severity?: Severity;
  hub_connected: boolean;
  timestamp_ms: number;
}

export interface CollisionNotificationEvent {
  type: 'collision_notification';
  collision: CollisionEvent;
  timestamp_ms: number;
}

export interface CollisionResolvedEvent {
  type: 'collision_resolved';
  event_id: string;
  path_hash: string;
  timestamp_ms: number;
}

export type IpcEvent =
  | StatusUpdateEvent
  | CollisionNotificationEvent
  | CollisionResolvedEvent;

export type IpcIncomingMessage = IpcResponse | IpcEvent;

const EVENT_TYPES = new Set<string>([
  'status_update',
  'collision_notification',
  'collision_resolved',
]);

const RESPONSE_TYPES = new Set<string>([
  'pong',
  'status',
  'file_check_result',
  'subscribed',
  'unsubscribed',
  'error',
]);

export function isIpcEvent(msg: IpcIncomingMessage): msg is IpcEvent {
  return EVENT_TYPES.has(msg.type);
}

export function isIpcResponse(msg: IpcIncomingMessage): msg is IpcResponse {
  return RESPONSE_TYPES.has(msg.type);
}

/**
 * Resolve the local daemon IPC endpoint path, matching Rust's
 * `wt_radar_proto::ipc::default_socket_path()` with an optional explicit
 * extension setting override.
 */
export function resolveSocketPath(
  configOverride?: string,
  env: NodeJS.ProcessEnv = process.env,
  platform: NodeJS.Platform = process.platform,
  tmpDir: string = os.tmpdir(),
): string {
  if (configOverride && configOverride.trim().length > 0) {
    return configOverride.trim();
  }

  const envOverride = env[SOCKET_PATH_ENV];
  if (envOverride && envOverride.trim().length > 0) {
    return envOverride.trim();
  }

  if (platform === 'win32') {
    return WINDOWS_PIPE_NAME;
  }

  const runtimeDir = env['XDG_RUNTIME_DIR'];
  if (runtimeDir && runtimeDir.trim().length > 0) {
    return path.posix.join(runtimeDir.trim(), 'wt-radar.sock');
  }

  const rawUser = env['USER'] || env['LOGNAME'] || 'default';
  const sanitized = rawUser.replace(/[^a-zA-Z0-9_-]/g, '');
  const suffix = sanitized.length > 0 ? sanitized : 'default';
  return path.join(tmpDir, `wt-radar-${suffix}.sock`);
}

/** Encode an IPC request as a single newline-terminated UTF-8 JSON line (NDJSON). */
export function encodeNdjson(msg: IpcRequest): string {
  return `${JSON.stringify(msg)}\n`;
}

/** Decode a single NDJSON line from the daemon into a validated response or event. */
export function decodeNdjson(line: string): IpcIncomingMessage {
  const trimmed = line.trim();
  if (trimmed.length === 0) {
    throw new Error('Empty IPC message line');
  }

  const parsed: unknown = JSON.parse(trimmed);
  if (typeof parsed !== 'object' || parsed === null || !('type' in parsed)) {
    throw new Error('Malformed IPC message: missing "type" discriminator');
  }

  const msgType = (parsed as { type: unknown }).type;
  if (typeof msgType !== 'string' || (!EVENT_TYPES.has(msgType) && !RESPONSE_TYPES.has(msgType))) {
    throw new Error(`Unknown IPC message type: ${String(msgType)}`);
  }

  return parsed as IpcIncomingMessage;
}

export function severityRank(severity: Severity): number {
  switch (severity) {
    case 'info':
      return 1;
    case 'warn':
      return 2;
    case 'block':
      return 3;
  }
}

export function meetsMinSeverity(severity: Severity, minSeverity: Severity): boolean {
  return severityRank(severity) >= severityRank(minSeverity);
}

export function highestSeverity(collisions: readonly CollisionEvent[]): Severity | undefined {
  let highest: Severity | undefined;
  let maxRank = 0;
  for (const collision of collisions) {
    const rank = severityRank(collision.severity);
    if (rank > maxRank) {
      maxRank = rank;
      highest = collision.severity;
    }
  }
  return highest;
}

export function formatTierLabel(tier: CollisionTier): string {
  switch (tier) {
    case 'tier1_path':
      return 'Tier 1 · Path';
    case 'tier2_hunk':
      return 'Tier 2 · Line Hunk';
    case 'tier3_ast_semantic':
      return 'Tier 3 · AST Semantic';
    case 'tier4_critical_asset':
      return 'Tier 4 · Critical Asset';
  }
}

export function formatLineRanges(ranges: readonly LineRange[]): string {
  if (ranges.length === 0) {
    return 'whole file';
  }
  return ranges
    .map((r) => (r.start_line === r.end_line ? `L${r.start_line}` : `L${r.start_line}–L${r.end_line}`))
    .join(', ');
}

export function normalizePathForMatch(p: string): string {
  let normalized = p.replace(/\\/g, '/');
  while (normalized.startsWith('./')) {
    normalized = normalized.slice(2);
  }
  return normalized.replace(/^\/+/, '');
}

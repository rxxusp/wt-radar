import * as path from 'path';
import * as vscode from 'vscode';
import { CollisionDecorationManager } from './decorations';
import { CollisionDiagnosticManager } from './diagnostics';
import { WtRadarIpcClient } from './ipcClient';
import {
  CollisionEvent,
  meetsMinSeverity,
  Severity,
  WorktreeState,
} from './protocol';
import { WtRadarStatusBar } from './statusBar';

interface ExtensionConfig {
  socketPath: string;
  minSeverity: Severity;
  autoReconnect: boolean;
}

class WtRadarController implements vscode.Disposable {
  private readonly output: vscode.OutputChannel;
  private readonly client: WtRadarIpcClient;
  private readonly decorations: CollisionDecorationManager;
  private readonly diagnostics: CollisionDiagnosticManager;
  private readonly statusBar: WtRadarStatusBar;
  private readonly disposables: vscode.Disposable[] = [];

  private worktrees: WorktreeState[] = [];
  private activeWorktreeCount = 0;
  private readonly collisionsById = new Map<string, CollisionEvent>();
  private hubConnected = false;
  private reconnecting = false;
  private config: ExtensionConfig;

  constructor(context: vscode.ExtensionContext) {
    this.config = readConfig();
    this.output = vscode.window.createOutputChannel('wt-radar');
    this.decorations = new CollisionDecorationManager(context.extensionPath);
    this.diagnostics = new CollisionDiagnosticManager();
    this.statusBar = new WtRadarStatusBar();
    this.client = new WtRadarIpcClient({
      socketPath: this.config.socketPath || undefined,
      autoReconnect: this.config.autoReconnect,
    });

    this.bindClientEvents();
    this.bindVscodeEvents();
  }

  public start(): void {
    this.output.appendLine(
      `[wt-radar] Connecting to daemon at ${this.client.resolvedSocketPath}`,
    );
    this.client.start();
  }

  public async refresh(): Promise<void> {
    if (!this.client.connected) {
      await this.reconnect();
      return;
    }

    try {
      const status = await this.client.getStatus();
      this.worktrees = status.active_worktrees;
      this.activeWorktreeCount = status.active_worktrees.length;
      this.hubConnected = status.hub_connected;
      this.collisionsById.clear();
      for (const collision of status.active_collisions) {
        this.collisionsById.set(collision.event_id, collision);
      }
      this.renderAll();
    } catch (err: unknown) {
      const message = err instanceof Error ? err.message : String(err);
      this.output.appendLine(`[wt-radar] Refresh failed: ${message}`);
    }
  }

  public async showCollisions(): Promise<void> {
    await this.statusBar.showCollisionPicker(
      this.client.connected,
      this.filteredCollisions(),
      this.worktrees,
    );
  }

  public async reconnect(): Promise<void> {
    this.config = readConfig();
    this.client.updateOptions({
      socketPath: this.config.socketPath || undefined,
      autoReconnect: this.config.autoReconnect,
    });
    this.reconnecting = true;
    this.renderStatusBar();

    try {
      await this.client.reconnect();
    } catch (err: unknown) {
      this.reconnecting = false;
      this.renderStatusBar();
      const message = err instanceof Error ? err.message : String(err);
      this.output.appendLine(`[wt-radar] Reconnect failed: ${message}`);
      void vscode.window.showWarningMessage(
        `wt-radar: unable to connect to local daemon (${message}).`,
      );
    }
  }

  public dispose(): void {
    for (const d of this.disposables) {
      d.dispose();
    }
    this.client.dispose();
    this.decorations.dispose();
    this.diagnostics.dispose();
    this.statusBar.dispose();
    this.output.dispose();
  }

  private bindClientEvents(): void {
    this.client.on('connected', (pong) => {
      this.reconnecting = false;
      this.output.appendLine(
        `[wt-radar] Connected (protocol v${pong.protocol_version}, daemon ${pong.daemon_version}, uptime ${pong.uptime_secs}s)`,
      );
      void this.onConnected();
    });

    this.client.on('disconnected', () => {
      this.output.appendLine('[wt-radar] Disconnected from local daemon');
      this.renderStatusBar();
    });

    this.client.on('reconnecting', (attempt, delayMs) => {
      this.reconnecting = true;
      this.output.appendLine(
        `[wt-radar] Reconnecting in ${delayMs}ms (attempt #${attempt})`,
      );
      this.renderStatusBar();
    });

    this.client.on('error', (err) => {
      this.output.appendLine(`[wt-radar] IPC error: ${err.message}`);
    });

    this.client.on('status_update', (evt) => {
      this.activeWorktreeCount = evt.active_worktrees;
      this.hubConnected = evt.hub_connected;
      this.renderStatusBar();
    });

    this.client.on('collision_notification', (evt) => {
      this.collisionsById.set(evt.collision.event_id, evt.collision);
      this.renderAll();

      if (
        evt.collision.severity === 'block' &&
        meetsMinSeverity(evt.collision.severity, this.config.minSeverity)
      ) {
        void vscode.window.showWarningMessage(
          `wt-radar BLOCK collision: ${evt.collision.summary}`,
          'Show Collisions',
        ).then((choice) => {
          if (choice === 'Show Collisions') {
            void this.showCollisions();
          }
        });
      }
    });

    this.client.on('collision_resolved', (evt) => {
      if (this.collisionsById.delete(evt.event_id)) {
        this.renderAll();
      }
    });
  }

  private bindVscodeEvents(): void {
    this.disposables.push(
      vscode.window.onDidChangeVisibleTextEditors(() => {
        this.decorations.updateAllEditors(this.filteredCollisions());
      }),
      vscode.workspace.onDidSaveTextDocument((doc) => {
        void this.checkSavedDocument(doc);
      }),
      vscode.workspace.onDidChangeConfiguration((e) => {
        if (e.affectsConfiguration('wtRadar')) {
          const prevSocket = this.config.socketPath;
          const prevSeverity = this.config.minSeverity;
          this.config = readConfig();
          this.client.updateOptions({
            socketPath: this.config.socketPath || undefined,
            autoReconnect: this.config.autoReconnect,
          });
          if (this.config.socketPath !== prevSocket) {
            void this.reconnect();
          } else if (this.config.minSeverity !== prevSeverity) {
            this.renderAll();
            if (this.client.connected) {
              void this.client
                .subscribe({ minSeverity: this.config.minSeverity })
                .catch((err: unknown) => {
                  this.output.appendLine(
                    `[wt-radar] Failed to update subscription severity: ${String(err)}`,
                  );
                });
            }
          }
        }
      }),
    );
  }

  private async onConnected(): Promise<void> {
    try {
      await this.client.subscribe({ minSeverity: this.config.minSeverity });
    } catch (err: unknown) {
      this.output.appendLine(`[wt-radar] Subscribe failed: ${String(err)}`);
    }
    await this.refresh();
  }

  private async checkSavedDocument(doc: vscode.TextDocument): Promise<void> {
    if (!this.client.connected || doc.uri.scheme !== 'file') {
      return;
    }

    const folder = vscode.workspace.getWorkspaceFolder(doc.uri);
    const repoRoot = folder?.uri.fsPath;
    const relPath = repoRoot
      ? path.relative(repoRoot, doc.uri.fsPath)
      : doc.uri.fsPath;

    try {
      const result = await this.client.checkFile(relPath, repoRoot);
      // Replace any cached collisions matching this path_hash.
      for (const [id, existing] of this.collisionsById.entries()) {
        if (existing.path_hash === result.path_hash) {
          this.collisionsById.delete(id);
        }
      }
      for (const collision of result.collisions) {
        this.collisionsById.set(collision.event_id, collision);
      }
      this.renderAll();
    } catch (err: unknown) {
      this.output.appendLine(`[wt-radar] check_file failed: ${String(err)}`);
    }
  }

  private filteredCollisions(): CollisionEvent[] {
    const result: CollisionEvent[] = [];
    for (const collision of this.collisionsById.values()) {
      if (meetsMinSeverity(collision.severity, this.config.minSeverity)) {
        result.push(collision);
      }
    }
    return result;
  }

  private renderAll(): void {
    const visible = this.filteredCollisions();
    this.renderStatusBar(visible);
    this.decorations.updateAllEditors(visible);
    this.diagnostics.update(visible, this.worktrees);
  }

  private renderStatusBar(visible: readonly CollisionEvent[] = this.filteredCollisions()): void {
    this.statusBar.update({
      connected: this.client.connected,
      activeWorktrees: this.activeWorktreeCount || this.worktrees.length,
      collisions: visible,
      hubConnected: this.hubConnected,
      reconnecting: this.reconnecting,
    });
  }
}

function readConfig(): ExtensionConfig {
  const cfg = vscode.workspace.getConfiguration('wtRadar');
  const rawSeverity = cfg.get<string>('minSeverity', 'info');
  const minSeverity: Severity =
    rawSeverity === 'warn' || rawSeverity === 'block' ? rawSeverity : 'info';

  return {
    socketPath: cfg.get<string>('socketPath', '').trim(),
    minSeverity,
    autoReconnect: cfg.get<boolean>('autoReconnect', true),
  };
}

let activeController: WtRadarController | undefined;

export function activate(context: vscode.ExtensionContext): void {
  const controller = new WtRadarController(context);
  activeController = controller;

  context.subscriptions.push(
    controller,
    vscode.commands.registerCommand('wtRadar.refresh', () => controller.refresh()),
    vscode.commands.registerCommand('wtRadar.showCollisions', () => controller.showCollisions()),
    vscode.commands.registerCommand('wtRadar.reconnect', () => controller.reconnect()),
  );

  controller.start();
}

export function deactivate(): void {
  activeController?.dispose();
  activeController = undefined;
}

import * as path from 'path';
import * as vscode from 'vscode';
import { formatStatusBarText, StatusBarSummary } from './formatting';
import { CollisionEvent, formatLineRanges, formatTierLabel, WorktreeState } from './protocol';

interface CollisionQuickPickItem extends vscode.QuickPickItem {
  collision?: CollisionEvent;
  action?: 'reconnect' | 'refresh';
}

/**
 * Status bar widget rendering `wt:<N> ⚡<C>` / `wt:<N> ✓` with theme-aware
 * warning/error backgrounds and a QuickPick navigator to jump straight to
 * colliding files and line ranges.
 */
export class WtRadarStatusBar implements vscode.Disposable {
  private readonly item: vscode.StatusBarItem;

  constructor() {
    this.item = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Left, 100);
    this.item.command = 'wtRadar.showCollisions';
    this.item.name = 'wt-radar';
    this.update({
      connected: false,
      activeWorktrees: 0,
      collisions: [],
      hubConnected: false,
      reconnecting: false,
    });
    this.item.show();
  }

  public update(summary: StatusBarSummary): void {
    const formatted = formatStatusBarText(summary);
    this.item.text = formatted.text;
    this.item.tooltip = formatted.tooltip;

    switch (formatted.tone) {
      case 'block':
        this.item.backgroundColor = new vscode.ThemeColor('statusBarItem.errorBackground');
        break;
      case 'warn':
        this.item.backgroundColor = new vscode.ThemeColor('statusBarItem.warningBackground');
        break;
      default:
        this.item.backgroundColor = undefined;
        break;
    }
  }

  public async showCollisionPicker(
    connected: boolean,
    collisions: readonly CollisionEvent[],
    worktrees: readonly WorktreeState[],
  ): Promise<void> {
    if (!connected) {
      const picked = await vscode.window.showQuickPick<CollisionQuickPickItem>(
        [
          {
            label: '$(plug) Reconnect to local wt-radar daemon',
            description: 'Retry IPC handshake',
            action: 'reconnect',
          },
        ],
        {
          title: 'wt-radar — Daemon Offline',
          placeHolder: 'Start `wt-radar daemon` or choose an action',
        },
      );
      if (picked?.action === 'reconnect') {
        await vscode.commands.executeCommand('wtRadar.reconnect');
      }
      return;
    }

    if (collisions.length === 0) {
      const picked = await vscode.window.showQuickPick<CollisionQuickPickItem>(
        [
          {
            label: '$(check) No active worktree collisions',
            description: `${worktrees.length} active worktree(s)`,
            action: 'refresh',
          },
        ],
        {
          title: 'wt-radar — All Clear',
          placeHolder: 'Select to refresh worktree status',
        },
      );
      if (picked?.action === 'refresh') {
        await vscode.commands.executeCommand('wtRadar.refresh');
      }
      return;
    }

    const items: CollisionQuickPickItem[] = collisions.map((collision) => {
      const icon =
        collision.severity === 'block'
          ? '$(error)'
          : collision.severity === 'warn'
            ? '$(warning)'
            : '$(info)';
      const fileLabel = collision.local_path ?? `hash:${collision.path_hash.slice(0, 12)}`;
      const rangeLabel = formatLineRanges(collision.overlapping_ranges);
      const peer = collision.remote_agent_id
        ? `${collision.remote_developer_id}/${collision.remote_agent_id}`
        : collision.remote_developer_id;

      return {
        label: `${icon} ${fileLabel}`,
        description: `${formatTierLabel(collision.tier)} · ${rangeLabel}`,
        detail: `${collision.summary} (worktree ${collision.remote_worktree_id} · ${peer})`,
        collision,
      };
    });

    const selected = await vscode.window.showQuickPick(items, {
      title: `wt-radar — ${collisions.length} Active Collision(s)`,
      placeHolder: 'Select a collision to jump to the file and line range',
      matchOnDescription: true,
      matchOnDetail: true,
    });

    if (!selected?.collision) {
      return;
    }

    await this.openCollision(selected.collision, worktrees);
  }

  public dispose(): void {
    this.item.dispose();
  }

  private async openCollision(
    collision: CollisionEvent,
    worktrees: readonly WorktreeState[],
  ): Promise<void> {
    if (!collision.local_path) {
      void vscode.window.showInformationMessage(
        `wt-radar: ${collision.summary} (path hash ${collision.path_hash.slice(0, 12)} has no local path mapping).`,
      );
      return;
    }

    let filePath = collision.local_path;
    if (!path.isAbsolute(filePath)) {
      const localWt = worktrees.find(
        (w) => w.worktree_id === collision.local_worktree_id && w.local_root,
      );
      const baseRoot = localWt?.local_root ?? vscode.workspace.workspaceFolders?.[0]?.uri.fsPath;
      if (baseRoot) {
        filePath = path.join(baseRoot, filePath);
      }
    }

    const uri = vscode.Uri.file(filePath);
    const doc = await vscode.workspace.openTextDocument(uri);
    const editor = await vscode.window.showTextDocument(doc);

    const firstRange = collision.overlapping_ranges[0];
    if (firstRange) {
      const targetLine = Math.max(0, Math.min(firstRange.start_line - 1, doc.lineCount - 1));
      const pos = new vscode.Position(targetLine, 0);
      editor.selection = new vscode.Selection(pos, pos);
      editor.revealRange(new vscode.Range(pos, pos), vscode.TextEditorRevealType.InCenter);
    }
  }
}

import * as path from 'path';
import * as vscode from 'vscode';
import { collisionLineRanges, formatDiagnosticMessage } from './formatting';
import { CollisionEvent, Severity, WorktreeState } from './protocol';

/**
 * Synchronizes active `wt-radar` collisions into the VS Code Problems panel
 * via a dedicated `DiagnosticCollection`.
 */
export class CollisionDiagnosticManager implements vscode.Disposable {
  private readonly collection: vscode.DiagnosticCollection;

  constructor() {
    this.collection = vscode.languages.createDiagnosticCollection('wt-radar');
  }

  public update(
    collisions: readonly CollisionEvent[],
    worktrees: readonly WorktreeState[],
  ): void {
    this.collection.clear();

    const byUriKey = new Map<string, { uri: vscode.Uri; diagnostics: vscode.Diagnostic[] }>();

    for (const collision of collisions) {
      const uri = this.resolveCollisionUri(collision, worktrees);
      if (!uri) {
        continue;
      }

      const key = uri.toString();
      let bucket = byUriKey.get(key);
      if (!bucket) {
        bucket = { uri, diagnostics: [] };
        byUriKey.set(key, bucket);
      }

      const ranges = collisionLineRanges(collision);
      const message = formatDiagnosticMessage(collision);
      const severity = mapSeverity(collision.severity);

      for (const r of ranges) {
        const range = new vscode.Range(
          new vscode.Position(r.startLine, 0),
          new vscode.Position(r.endLine, Number.MAX_SAFE_INTEGER),
        );
        const diag = new vscode.Diagnostic(range, message, severity);
        diag.source = 'wt-radar';
        diag.code = collision.tier;
        bucket.diagnostics.push(diag);
      }
    }

    for (const { uri, diagnostics } of byUriKey.values()) {
      this.collection.set(uri, diagnostics);
    }
  }

  public clear(): void {
    this.collection.clear();
  }

  public dispose(): void {
    this.collection.dispose();
  }

  private resolveCollisionUri(
    collision: CollisionEvent,
    worktrees: readonly WorktreeState[],
  ): vscode.Uri | undefined {
    const localPath = collision.local_path;
    if (!localPath) {
      return undefined;
    }

    if (path.isAbsolute(localPath)) {
      return vscode.Uri.file(localPath);
    }

    const matchingWorktree = worktrees.find(
      (w) => w.worktree_id === collision.local_worktree_id && w.local_root,
    );
    if (matchingWorktree?.local_root) {
      return vscode.Uri.file(path.join(matchingWorktree.local_root, localPath));
    }

    const firstFolder = vscode.workspace.workspaceFolders?.[0];
    if (firstFolder) {
      return vscode.Uri.file(path.join(firstFolder.uri.fsPath, localPath));
    }

    return undefined;
  }
}

function mapSeverity(severity: Severity): vscode.DiagnosticSeverity {
  switch (severity) {
    case 'block':
      return vscode.DiagnosticSeverity.Error;
    case 'warn':
      return vscode.DiagnosticSeverity.Warning;
    case 'info':
      return vscode.DiagnosticSeverity.Information;
  }
}

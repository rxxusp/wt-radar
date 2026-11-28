import * as path from 'path';
import * as vscode from 'vscode';
import {
  collisionLineRanges,
  formatCollisionHoverMarkdown,
  matchCollisionsForDocument,
} from './formatting';
import { CollisionEvent, Severity } from './protocol';

/**
 * Manages inline gutter badges (`info`, `warn`, `block`) and rich Markdown hover
 * tooltips on colliding lines across visible editors.
 */
export class CollisionDecorationManager implements vscode.Disposable {
  private readonly decorationTypes: Record<Severity, vscode.TextEditorDecorationType>;

  constructor(extensionPath: string) {
    this.decorationTypes = {
      info: this.createDecorationType(
        path.join(extensionPath, 'media', 'collision-info.svg'),
        'rgba(59, 130, 246, 0.12)',
        '#3B82F6',
      ),
      warn: this.createDecorationType(
        path.join(extensionPath, 'media', 'collision-warn.svg'),
        'rgba(245, 158, 11, 0.14)',
        '#F59E0B',
      ),
      block: this.createDecorationType(
        path.join(extensionPath, 'media', 'collision-block.svg'),
        'rgba(239, 68, 68, 0.18)',
        '#EF4444',
      ),
    };
  }

  public updateAllEditors(collisions: readonly CollisionEvent[]): void {
    for (const editor of vscode.window.visibleTextEditors) {
      this.updateEditor(editor, collisions);
    }
  }

  public updateEditor(editor: vscode.TextEditor, collisions: readonly CollisionEvent[]): void {
    if (editor.document.uri.scheme !== 'file') {
      return;
    }

    const folder = vscode.workspace.getWorkspaceFolder(editor.document.uri);
    const matching = matchCollisionsForDocument(
      collisions,
      editor.document.uri.fsPath,
      folder?.uri.fsPath,
    );

    const grouped: Record<Severity, vscode.DecorationOptions[]> = {
      info: [],
      warn: [],
      block: [],
    };

    const lineCount = editor.document.lineCount;

    for (const collision of matching) {
      const hoverMessage = new vscode.MarkdownString(formatCollisionHoverMarkdown(collision));
      hoverMessage.isTrusted = false;

      const ranges = collisionLineRanges(collision, lineCount);
      for (const r of ranges) {
        const endLineLength =
          lineCount > 0 ? editor.document.lineAt(r.endLine).text.length : 0;
        const range = new vscode.Range(
          new vscode.Position(r.startLine, 0),
          new vscode.Position(r.endLine, endLineLength),
        );
        grouped[collision.severity].push({
          range,
          hoverMessage,
        });
      }
    }

    editor.setDecorations(this.decorationTypes.info, grouped.info);
    editor.setDecorations(this.decorationTypes.warn, grouped.warn);
    editor.setDecorations(this.decorationTypes.block, grouped.block);
  }

  public clearAll(): void {
    for (const editor of vscode.window.visibleTextEditors) {
      editor.setDecorations(this.decorationTypes.info, []);
      editor.setDecorations(this.decorationTypes.warn, []);
      editor.setDecorations(this.decorationTypes.block, []);
    }
  }

  public dispose(): void {
    this.decorationTypes.info.dispose();
    this.decorationTypes.warn.dispose();
    this.decorationTypes.block.dispose();
  }

  private createDecorationType(
    iconPath: string,
    backgroundColor: string,
    overviewColor: string,
  ): vscode.TextEditorDecorationType {
    return vscode.window.createTextEditorDecorationType({
      gutterIconPath: iconPath,
      gutterIconSize: 'contain',
      isWholeLine: true,
      backgroundColor,
      overviewRulerColor: overviewColor,
      overviewRulerLane: vscode.OverviewRulerLane.Right,
    });
  }
}

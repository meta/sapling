/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {RepositoryContext} from 'isl-server/src/serverTypes';
import type {CommitInfo} from 'isl/src/types';
import type {
  Disposable,
  TextDocumentChangeEvent,
  TextEditor,
  TextEditorDecorationType,
  TextEditorSelectionChangeEvent,
} from 'vscode';
import type {BlameLines, RepositoryBlame} from './RepositoryBlame';

import {getUsername} from 'isl-server/src/analytics/environment';
import {relativeDate} from 'isl/src/relativeDate';
import {debounce} from 'shared/debounce';
import {DecorationRangeBehavior, MarkdownString, Position, Range, window} from 'vscode';
import {Internal} from '../Internal';
import {getDiffBlameHoverMarkup} from './blameHover';
import {getRealignedBlameInfo, shortenAuthorName} from './blameUtils';

type BlameText = {
  inline: string;
  hover: string;
};

/**
 * Inline blame for one focused editor.
 *
 * The current file's content at the current commit is available as part of the fetched blame,
 * and used to diff with the current file text editor contents.
 * This difference is used to realign the blame to include your local uncommitted changes.
 * This diff is run on every text change to the file.
 *
 * One line of blame is rendered next to your cursor, and re-rendered every time the cursor moves.
 *
 * TODO: instead of diffing with the current file contents, we could instead record all your edits
 * into linelog, and derive blame for that. That would give us timestamps for each change and a way
 * to quickly go backwards in time.
 */
export class EditorBlameSession implements Disposable {
  // undefined until realigned with the editor's local changes.
  private currentBlame: BlameLines | undefined;
  private position: Position;
  private loading = false;
  private refreshGeneration = 0;
  private disposed = false;
  private decorationType: TextEditorDecorationType | undefined;
  private readonly subscription: Disposable;
  private readonly updateSelection = debounce(
    (event: TextEditorSelectionChangeEvent) => this.selectLine(event),
    50,
  );
  private readonly updateDocument = debounce(() => this.realignDocument(), 500);

  constructor(
    public readonly editor: TextEditor,
    public readonly blame: RepositoryBlame,
    private ctx: RepositoryContext,
  ) {
    this.position = editor.selection.active;
    this.subscription = blame.onDidChange(() => this.refresh());
  }

  async refresh(): Promise<void> {
    if (this.disposed) {
      return;
    }
    const generation = ++this.refreshGeneration;
    this.clear();
    this.loading = true;
    this.currentBlame = undefined;
    const lines = await this.blame.get(this.editor.document.uri.fsPath);
    if (this.disposed || generation !== this.refreshGeneration) {
      return;
    }
    this.loading = false;
    this.position = this.editor.selection.active;
    if (lines != null) {
      // Update blame before showing in case keystrokes were pressed on load.
      this.realign(lines);
      this.render();
    }
  }

  selectionChanged(event: TextEditorSelectionChangeEvent): void {
    // Keyboard, mouse, API and jump moves (such as Go to Definition) all report a kind.
    if (!this.disposed && event.textEditor === this.editor && event.kind != null) {
      this.updateSelection(event);
    }
  }

  documentChanged(event: TextDocumentChangeEvent): void {
    if (!this.disposed && event.document === this.editor.document) {
      // Dispose decorations on any change without waiting for debouncing.
      this.clear();
      this.updateDocument();
    }
  }

  clear(): void {
    this.decorationType?.dispose();
    this.decorationType = undefined;
  }

  dispose(): void {
    this.disposed = true;
    this.subscription.dispose();
    this.updateSelection.dispose();
    this.updateDocument.dispose();
    this.clear();
  }

  private selectLine(event: TextEditorSelectionChangeEvent): void {
    const selection = event.selections[0];
    if (!selection.isEmpty || selection.active.line === this.position.line) {
      return;
    }
    this.position = selection.active;
    if (!this.loading && this.blame.getCached(this.editor.document.uri.fsPath) != null) {
      this.render();
    }
  }

  private realignDocument(): void {
    const lines = this.blame.getCached(this.editor.document.uri.fsPath);
    if (this.loading || lines == null) {
      return;
    }
    // Undo, redo and reloads move the cursor without a selection kind, so re-read it here.
    this.position = this.editor.selection.active;
    this.realign(lines);
    this.render();
  }

  private realign(lines: BlameLines): void {
    // Empty blame means the file is absent at the head commit (untracked, ignored or newly
    // added) or committed empty. Either way there is nothing to attribute, so no line is
    // shown as a local change.
    this.currentBlame =
      lines.length === 0 ? [] : getRealignedBlameInfo(lines, this.editor.document.getText());
  }

  private render(): void {
    this.clear();
    const text = this.getBlameText();
    if (text == null) {
      return;
    }
    const endCharacter = this.editor.document.lineAt(this.position).range.end.character;
    const endPosition = new Position(this.position.line, endCharacter);
    const decorationType = window.createTextEditorDecorationType({
      dark: {after: {color: '#ffffff33', contentText: text.inline, margin: '0 0 0 3vw'}},
      light: {after: {color: '#00000033', contentText: text.inline, margin: '0 0 0 3vw'}},
      rangeBehavior: DecorationRangeBehavior.ClosedOpen,
    });
    this.decorationType = decorationType;
    this.editor.setDecorations(decorationType, [
      {range: new Range(endPosition, endPosition), hoverMessage: new MarkdownString(text.hover)},
    ]);
  }

  private getBlameText(): BlameText | undefined {
    if (this.currentBlame == null) {
      const lines = this.blame.getCached(this.editor.document.uri.fsPath);
      if (lines != null) {
        this.realign(lines);
      }
    }
    const line = this.currentBlame?.[this.position.line];
    if (line == null) {
      return undefined;
    }
    const commit = line[1];
    if (commit == null) {
      return {inline: '(you) \u2022 Local Changes', hover: ''};
    }
    try {
      return {
        inline: this.inlineText(commit),
        hover: getDiffBlameHoverMarkup(this.blame.repo, commit),
      };
    } catch (error) {
      this.ctx.logger.error('Error getting blame text:', error);
      return undefined;
    }
  }

  private inlineText(commit: CommitInfo): string {
    return `${this.authorHint(commit.author)}${relativeDate(commit.date, {})} \u2022 ${commit.title.trim()}`;
  }

  private authorHint(author: string): string {
    if (author.includes(getUsername())) {
      return '(you) ';
    }
    if (Internal.showAuthorNameInInlineBlame?.() === false) {
      // Internally, don't show author inline unless it's you. Hover to see the author.
      return '';
    }
    return shortenAuthorName(author) + ', ';
  }
}

/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {Repository} from 'isl-server/src/Repository';
import type {RepositoryContext} from 'isl-server/src/serverTypes';
import type {Disposable, TextEditor} from 'vscode';
import type {VSCodeReposList} from '../VSCodeRepo';

import {debounce} from 'shared/debounce';
import {window, workspace} from 'vscode';
import {Internal} from '../Internal';
import {EditorBlameSession} from './EditorBlameSession';
import {RepositoryBlame} from './RepositoryBlame';

/**
 * Provides inline blame annotations.
 *
 * `RepositoryBlame` fetches and caches each repository's blame, and `EditorBlameSession`
 * realigns and renders it for the focused editor. This class routes settings and editor
 * events between them.
 */
export class InlineBlameProvider implements Disposable {
  private disposables: Array<Disposable> = [];
  private repositories = new Map<Repository, RepositoryBlame>();
  private session: EditorBlameSession | undefined;

  constructor(
    private reposList: VSCodeReposList,
    private ctx: RepositoryContext,
  ) {
    this.configure();
  }

  private configure(): void {
    const config = 'sapling.showInlineBlame';
    const apply = () => {
      const allowed = Internal.shouldEnableBlame?.() ?? true;
      workspace.getConfiguration().get<boolean>(config, true) && allowed
        ? this.init()
        : this.deinit();
    };
    apply();
    this.disposables.push(
      workspace.onDidChangeConfiguration(event => {
        if (event.affectsConfiguration(config)) {
          apply();
        }
      }),
    );
  }

  private init(): void {
    // Since VS Code sometimes opens on a file, we need to ensure that file's blame is loaded.
    this.focus(window.activeTextEditor);
    // TODO: we could use a longer debounce for new files which aren't cached & shorter debounce if cached.
    const focus = debounce((editor: TextEditor | undefined) => this.focus(editor), 1500);
    this.disposables.push(
      window.onDidChangeActiveTextEditor(editor => {
        this.session?.dispose();
        this.session = undefined;
        focus(editor);
      }),
      window.onDidChangeTextEditorSelection(event => {
        if (event.kind != null) {
          this.session?.selectionChanged(event);
        }
      }),
      workspace.onDidChangeTextDocument(event => {
        if (event.document.uri.scheme === 'file') {
          this.session?.documentChanged(event);
        }
      }),
    );
    this.ctx.logger.info('Initialized inline blame');
  }

  private focus(editor: TextEditor | undefined): void {
    this.session?.dispose();
    this.session = undefined;
    if (editor == null || editor.document.uri.scheme !== 'file') {
      return;
    }
    const file = editor.document.uri.fsPath;
    const repo = this.reposList.repoForPath(file)?.repo;
    if (repo == null) {
      this.ctx.logger.warn(`Could not fetch Blame: No repository found for path ${file}.`);
      return;
    }
    if (file.endsWith('.code-workspace')) {
      // workspace files are unrecognized.
      return;
    }
    let blame = this.repositories.get(repo);
    if (blame == null) {
      blame = new RepositoryBlame(repo, this.ctx);
      this.repositories.set(repo, blame);
    }
    this.session = new EditorBlameSession(editor, blame, this.ctx);
    this.session.refresh();
  }

  private deinit(): void {
    this.session?.dispose();
    this.session = undefined;
    for (const disposable of this.disposables) {
      disposable.dispose();
    }
    this.disposables = [];
    for (const blame of this.repositories.values()) {
      blame.dispose();
    }
    this.repositories.clear();
  }

  dispose(): void {
    this.deinit();
  }
}

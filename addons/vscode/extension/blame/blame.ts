/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {Repository} from 'isl-server/src/Repository';
import type {RepositoryContext} from 'isl-server/src/serverTypes';
import type {Disposable, TextEditor} from 'vscode';
import type {VSCodeRepo, VSCodeReposList} from '../VSCodeRepo';

import {debounce} from 'shared/debounce';
import {window, workspace} from 'vscode';
import {executeVSCodeCommand} from '../commands';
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
  private enabled = false;
  private subscriptions: Array<Disposable> = [];
  private readonly configurationSubscription: Disposable;
  private repositories = new Map<Repository, RepositoryBlame>();
  private session: EditorBlameSession | undefined;

  constructor(
    private reposList: VSCodeReposList,
    private ctx: RepositoryContext,
  ) {
    this.configurationSubscription = workspace.onDidChangeConfiguration(event => {
      if (event.affectsConfiguration('sapling.showInlineBlame')) {
        this.applyConfiguration();
      }
    });
    this.applyConfiguration();
  }

  private applyConfiguration(): void {
    const settingEnabled = workspace
      .getConfiguration()
      .get<boolean>('sapling.showInlineBlame', true);
    const providerAllowed = Internal.shouldEnableBlame?.() ?? true;
    executeVSCodeCommand('setContext', 'sapling:blameAvailable', providerAllowed);
    this.ctx.logger.info('Inline blame configuration:', {settingEnabled, providerAllowed});
    settingEnabled && providerAllowed ? this.init() : this.deinit();
  }

  private init(): void {
    if (this.enabled) {
      return;
    }
    this.enabled = true;
    // TODO: we could use a longer debounce for new files which aren't cached & shorter debounce if cached.
    const focus = debounce((editor: TextEditor | undefined) => this.focus(editor), 1500);
    this.subscriptions.push(
      this.reposList.subscribeWithinAllRepos(repo => this.bindRepository(repo)),
      window.onDidChangeActiveTextEditor(editor => {
        this.dropSession();
        focus(editor);
      }),
      window.onDidChangeTextEditorSelection(event => this.session?.selectionChanged(event)),
      workspace.onDidChangeTextDocument(event => this.session?.documentChanged(event)),
      focus,
    );
    // Since VS Code sometimes opens on a file, we need to ensure that file's blame is loaded.
    if (this.session == null) {
      this.focus(window.activeTextEditor);
    }
  }

  private bindRepository({repo}: VSCodeRepo): Disposable {
    const blame = new RepositoryBlame(repo, this.ctx);
    this.repositories.set(repo, blame);
    const editor = window.activeTextEditor;
    if (editor != null && this.reposList.repoForPath(editor.document.uri.fsPath)?.repo === repo) {
      this.focus(editor);
    }
    return {dispose: () => this.unbindRepository(blame)};
  }

  private unbindRepository(blame: RepositoryBlame): void {
    if (this.session?.blame === blame) {
      this.dropSession();
    }
    this.repositories.delete(blame.repo);
    blame.dispose();
  }

  private focus(editor: TextEditor | undefined): void {
    if (!this.enabled) {
      return;
    }
    this.dropSession();
    if (editor == null || editor.document.uri.scheme !== 'file') {
      return;
    }
    const file = editor.document.uri.fsPath;
    if (file.endsWith('.code-workspace')) {
      // workspace files are unrecognized.
      return;
    }
    const repo = this.reposList.repoForPath(file)?.repo;
    const blame = repo == null ? undefined : this.repositories.get(repo);
    if (blame == null) {
      return;
    }
    this.session = new EditorBlameSession(editor, blame, this.ctx);
    this.session.refresh();
  }

  private dropSession(): void {
    this.session?.dispose();
    this.session = undefined;
  }

  private deinit(): void {
    this.enabled = false;
    this.dropSession();
    for (const subscription of this.subscriptions) {
      subscription.dispose();
    }
    this.subscriptions = [];
  }

  dispose(): void {
    this.configurationSubscription.dispose();
    this.deinit();
  }
}

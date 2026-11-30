/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {Repository} from 'isl-server/src/Repository';
import type {RepositoryContext} from 'isl-server/src/serverTypes';
import type {CommitInfo} from 'isl/src/types';
import type {Disposable} from 'vscode';

import {LRU} from 'shared/LRU';
import {TypedEventEmitter} from 'shared/TypedEventEmitter';

/** An undefined entry represents a locally changed line. */
export type BlameLines = Array<[line: string, info: CommitInfo | undefined]>;

const MAX_NUM_FILES_CACHED = 20;

export function contextForRepo(ctx: RepositoryContext, repo: Repository): RepositoryContext {
  return {
    ...ctx,
    cwd: repo.info.repoRoot,
  };
}

/**
 * Blame for one repository.
 *
 * Blame is fetched via `sl blame` once per file, based on the current commit hash in your stack.
 * Blame is invalidated if the head commit changes (commit, amend, goto, ...).
 * It is fetched only when the head commit or active file changes, but not if the cursor moves
 * or local edits are made.
 */
export class RepositoryBlame implements Disposable {
  private headHash = '';
  // Caches file path -> file blame at the head commit.
  private cache = new LRU<string, BlameLines>(MAX_NUM_FILES_CACHED);
  private loadingFiles = new Set<string>();
  private changes = new TypedEventEmitter<'change', undefined>();
  private headSubscription: Disposable;

  constructor(
    readonly repo: Repository,
    private ctx: RepositoryContext,
  ) {
    this.headSubscription = repo.subscribeToHeadCommit(head => this.changeHead(head.hash));
  }

  async get(filePath: string): Promise<BlameLines | undefined> {
    if (this.loadingFiles.has(filePath)) {
      return undefined;
    }
    const cached = this.getCached(filePath);
    if (cached != null) {
      return cached;
    }

    this.loadingFiles.add(filePath);
    try {
      const lines = await this.fetch(filePath);
      if (lines != null) {
        this.cache.set(filePath, lines);
      }
      return lines;
    } finally {
      this.loadingFiles.delete(filePath);
    }
  }

  getCached(filePath: string): BlameLines | undefined {
    return this.cache.get(filePath);
  }

  onDidChange(callback: () => void): Disposable {
    const listener = () => callback();
    this.changes.on('change', listener);
    return {
      dispose: () => {
        this.changes.off('change', listener);
      },
    };
  }

  dispose(): void {
    this.headSubscription.dispose();
    this.changes.removeAllListeners();
    this.cache.clear();
    this.loadingFiles.clear();
  }

  private changeHead(hash: string): void {
    if (hash === this.headHash) {
      return;
    }
    if (this.headHash !== '') {
      this.ctx.logger.info('Head commit changed, invaldating blame.');
    }
    this.headHash = hash;
    this.cache.clear();
    this.changes.emit('change');
  }

  private async fetch(filePath: string): Promise<BlameLines | undefined> {
    const startTime = Date.now();
    let lines: BlameLines;
    try {
      lines = await this.repo.blame(contextForRepo(this.ctx, this.repo), filePath, this.headHash);
    } catch (err: unknown) {
      this.reportError(filePath, err as Error, Date.now() - startTime);
      return undefined;
    }
    this.ctx.tracker.track('BlameLoaded', {duration: Date.now() - startTime});
    if (lines.length === 0) {
      this.ctx.logger.info(`No blame found for path ${filePath}`);
    }
    return lines;
  }

  private reportError(filePath: string, error: Error, duration: number): void {
    this.ctx.tracker.error('BlameLoaded', 'BlameError', error.message, {duration});
    if (error.name === 'No Blame') {
      this.ctx.logger.info(`No blame found for path ${filePath}`, error.message);
      return;
    }
    this.ctx.logger.error(`Failed to fetch Blame for path ${filePath}: `, error.message);
  }
}

/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {Repository} from 'isl-server/src/Repository';
import type {RepositoryContext} from 'isl-server/src/serverTypes';
import type {CommitInfo, Result} from 'isl/src/types';
import type {Disposable} from 'vscode';

import {LRU} from 'shared/LRU';
import {TypedEventEmitter} from 'shared/TypedEventEmitter';

/** An undefined entry represents a locally changed line. */
export type BlameLines = Array<[line: string, info: CommitInfo | undefined]>;

type BlameAtRevision = {
  readonly revision: string;
  readonly blame: Result<BlameLines>;
};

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
  private headHash: string | undefined;
  private disposed = false;
  // Caches file path -> file blame at the head commit.
  private cache = new LRU<string, BlameAtRevision>(MAX_NUM_FILES_CACHED);
  private pending = new Map<string, Promise<BlameAtRevision | undefined>>();
  private changes = new TypedEventEmitter<'change', undefined>();
  private headSubscription: Disposable;

  constructor(
    readonly repo: Repository,
    private ctx: RepositoryContext,
  ) {
    this.headHash = repo.getHeadCommit()?.hash;
    this.headSubscription = repo.subscribeToHeadCommit(head => this.changeHead(head.hash));
  }

  async get(filePath: string): Promise<BlameLines | undefined> {
    if (this.disposed) {
      return undefined;
    }
    const cached = this.getCached(filePath);
    if (cached != null) {
      return cached;
    }
    if (this.headHash == null) {
      this.ctx.logger.info('Inline blame is waiting for the head commit:', filePath);
      return undefined;
    }
    let request = this.pending.get(filePath);
    if (request == null) {
      request = this.load(filePath);
      this.pending.set(filePath, request);
    }
    let resolved: BlameAtRevision | undefined;
    try {
      resolved = await request;
    } finally {
      if (this.pending.get(filePath) === request) {
        this.pending.delete(filePath);
      }
    }
    if (this.disposed || resolved == null) {
      return undefined;
    }
    return resolved.revision === this.headHash ? resolved.blame.value : this.get(filePath);
  }

  getCached(filePath: string): BlameLines | undefined {
    const cached = this.cache.get(filePath);
    return cached != null && cached.revision === this.headHash ? cached.blame.value : undefined;
  }

  onDidChange(callback: () => void): Disposable {
    const listener = () => callback();
    if (!this.disposed) {
      this.changes.on('change', listener);
    }
    return {
      dispose: () => {
        this.changes.off('change', listener);
      },
    };
  }

  dispose(): void {
    if (this.disposed) {
      return;
    }
    this.disposed = true;
    this.headSubscription.dispose();
    this.changes.removeAllListeners();
    this.cache.clear();
    this.pending.clear();
  }

  private changeHead(hash: string): void {
    if (this.disposed || hash === this.headHash) {
      return;
    }
    this.ctx.logger.info('Head commit changed, invalidating inline blame:', {
      repo: this.repo.info.repoRoot,
      previousRevision: this.headHash,
      revision: hash,
    });
    this.headHash = hash;
    this.cache.clear();
    this.changes.emit('change');
  }

  private async load(filePath: string): Promise<BlameAtRevision | undefined> {
    const revision = this.headHash;
    if (this.disposed || revision == null) {
      return undefined;
    }
    const startTime = Date.now();
    const result = await this.fetch(filePath, revision);
    if (this.disposed) {
      this.ctx.logger.info('Discarding inline blame after provider stopped:', filePath);
      return undefined;
    }
    if (revision !== this.headHash) {
      this.ctx.logger.info('Discarding inline blame after head changed:', {
        file: filePath,
        requestedRevision: revision,
        currentRevision: this.headHash,
      });
      return this.load(filePath);
    }
    this.recordResult(filePath, revision, result, Date.now() - startTime);
    const resolved = {revision, blame: result};
    if (!result.error) {
      this.cache.set(filePath, resolved);
    }
    return resolved;
  }

  private async fetch(filePath: string, revision: string): Promise<Result<BlameLines>> {
    this.ctx.logger.info('Fetching inline blame:', {
      file: filePath,
      repo: this.repo.info.repoRoot,
      command: this.ctx.cmd,
      revision,
    });
    try {
      return {
        value: await this.repo.blame(contextForRepo(this.ctx, this.repo), filePath, revision),
      };
    } catch (err: unknown) {
      return {error: err as Error};
    }
  }

  private recordResult(
    filePath: string,
    revision: string,
    result: Result<BlameLines>,
    duration: number,
  ): void {
    if (result.error) {
      this.reportError(filePath, revision, result.error, duration);
      return;
    }
    this.ctx.tracker.track('BlameLoaded', {duration});
    this.ctx.logger.info('Loaded inline blame:', {
      file: filePath,
      revision,
      lines: result.value.length,
      duration,
    });
  }

  private reportError(filePath: string, revision: string, error: Error, duration: number): void {
    this.ctx.tracker.error('BlameLoaded', 'BlameError', error.message, {duration});
    this.ctx.logger.error('Failed to fetch inline blame:', {
      file: filePath,
      revision,
      duration,
      error,
    });
  }
}

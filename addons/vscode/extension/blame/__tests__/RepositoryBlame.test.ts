/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {Repository} from 'isl-server/src/Repository';
import type {RepositoryContext} from 'isl-server/src/serverTypes';
import type {CommitInfo} from 'isl/src/types';
import {mockLogger} from 'shared/testUtils';
import type {BlameLines} from '../RepositoryBlame';
import {RepositoryBlame, contextForRepo} from '../RepositoryBlame';

describe('contextForRepo', () => {
  it('uses the target repo root as the command cwd', () => {
    const ctx = {
      cmd: 'sl',
      cwd: '/workspace/first-repo',
      logger: mockLogger,
      tracker: {},
    } as unknown as RepositoryContext;
    const repo = {
      info: {
        repoRoot: '/workspace/second-repo',
      },
    } as unknown as Repository;

    expect(contextForRepo(ctx, repo).cwd).toEqual('/workspace/second-repo');
  });
});

describe('RepositoryBlame head changes', () => {
  let repositoryBlame: RepositoryBlame;
  let onHead: Parameters<Repository['subscribeToHeadCommit']>[0];
  let blame: jest.Mock;

  beforeEach(() => {
    blame = jest.fn();
    const repo = {
      info: {repoRoot: '/workspace/repo'},
      blame,
      subscribeToHeadCommit: jest.fn(callback => {
        onHead = callback;
        return {dispose: jest.fn()};
      }),
    } as unknown as Repository;
    const ctx = {
      cmd: 'sl',
      cwd: '/workspace/repo',
      logger: mockLogger,
      tracker: {track: jest.fn()},
    } as unknown as RepositoryContext;
    repositoryBlame = new RepositoryBlame(repo, ctx);
    onHead({hash: 'old-head'} as CommitInfo);
  });

  afterEach(() => repositoryBlame.dispose());

  it('clears all cached files before notifying listeners and fetches from the new head', async () => {
    const oldLines: BlameLines = [['old line', undefined]];
    const newLines: BlameLines = [['new line', undefined]];
    blame.mockResolvedValue(oldLines);
    await repositoryBlame.get('first.ts');
    await repositoryBlame.get('second.ts');
    expect(await repositoryBlame.get('first.ts')).toBe(oldLines);
    expect(blame).toHaveBeenCalledTimes(2);

    const onChange = jest.fn(() => {
      expect(repositoryBlame.getCached('first.ts')).toBeUndefined();
      expect(repositoryBlame.getCached('second.ts')).toBeUndefined();
    });
    repositoryBlame.onDidChange(onChange);
    onHead({hash: 'new-head'} as CommitInfo);

    expect(onChange).toHaveBeenCalledTimes(1);
    blame.mockResolvedValue(newLines);
    expect(await repositoryBlame.get('first.ts')).toBe(newLines);
    expect(blame).toHaveBeenLastCalledWith(
      expect.objectContaining({cwd: '/workspace/repo'}),
      'first.ts',
      'new-head',
    );
    expect(repositoryBlame.getCached('first.ts')).toBe(newLines);
    expect(blame).toHaveBeenCalledTimes(3);
  });

  it('retains cached attribution and emits no event when the head hash is unchanged', async () => {
    const lines: BlameLines = [['cached line', undefined]];
    blame.mockResolvedValue(lines);
    await repositoryBlame.get('first.ts');
    const onChange = jest.fn();
    repositoryBlame.onDidChange(onChange);

    onHead({hash: 'old-head'} as CommitInfo);

    expect(onChange).not.toHaveBeenCalled();
    expect(repositoryBlame.getCached('first.ts')).toBe(lines);
    expect(await repositoryBlame.get('first.ts')).toBe(lines);
    expect(blame).toHaveBeenCalledTimes(1);
  });
});

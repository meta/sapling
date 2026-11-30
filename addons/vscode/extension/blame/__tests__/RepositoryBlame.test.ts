/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {Repository} from 'isl-server/src/Repository';
import type {RepositoryContext} from 'isl-server/src/serverTypes';
import type {CommitInfo} from 'isl/src/types';
import type {BlameLines} from '../RepositoryBlame';

import {EventEmitter} from 'node:events';
import {mockLogger} from 'shared/testUtils';
import {defer, nextTick} from 'shared/utils';
import {contextForRepo, RepositoryBlame} from '../RepositoryBlame';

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
      getHeadCommit: () => undefined,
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

function blameLines(hash: string): BlameLines {
  return [['line\n', {hash} as CommitInfo]];
}

describe('RepositoryBlame', () => {
  const filePath = '/repo/file.ts';
  let owner: RepositoryBlame | undefined;
  let repo: Repository;
  let ctx: RepositoryContext;
  let head: CommitInfo | undefined;
  let headChanges: EventEmitter;
  let stopObservingHead: jest.Mock;

  beforeEach(() => {
    head = {hash: 'H1'} as CommitInfo;
    headChanges = new EventEmitter();
    stopObservingHead = jest.fn(() => headChanges.removeAllListeners());
    repo = {
      info: {repoRoot: '/repo'},
      getHeadCommit: () => head,
      subscribeToHeadCommit: jest.fn((callback: (head: CommitInfo) => unknown) => {
        headChanges.on('head', callback);
        if (head != null) {
          callback(head);
        }
        return {dispose: stopObservingHead};
      }),
      blame: jest.fn((_ctx: RepositoryContext, _path: string, revision: string) =>
        Promise.resolve(blameLines(revision)),
      ),
    } as unknown as Repository;
    ctx = {
      cmd: 'sl',
      cwd: '/repo',
      logger: mockLogger,
      tracker: {track: jest.fn(), error: jest.fn()},
    } as unknown as RepositoryContext;
  });

  afterEach(() => {
    owner?.dispose();
    owner = undefined;
  });

  it('waits for head data before requesting blame', async () => {
    head = undefined;
    owner = new RepositoryBlame(repo, ctx);
    const onChange = jest.fn();
    owner.onDidChange(onChange);
    const beforeHead = owner.get(filePath);
    expect(repo.blame).not.toHaveBeenCalled();

    head = {hash: 'H1'} as CommitInfo;
    headChanges.emit('head', head);
    await expect(beforeHead).resolves.toBeUndefined();
    expect(onChange).toHaveBeenCalledTimes(1);
    await expect(owner.get(filePath)).resolves.toEqual(blameLines('H1'));
    expect(repo.blame).toHaveBeenCalledWith(ctx, filePath, 'H1');
  });

  it('discards an old head result and sequentially requests the new head', async () => {
    const oldBlame = defer<BlameLines>();
    const newBlame = defer<BlameLines>();
    jest
      .mocked(repo.blame)
      .mockImplementation((_ctx, _path, revision) =>
        revision === 'H1' ? oldBlame.promise : newBlame.promise,
      );
    owner = new RepositoryBlame(repo, ctx);
    const result = owner.get(filePath);

    headChanges.emit('head', {hash: 'H2'} as CommitInfo);
    expect(repo.blame).toHaveBeenCalledTimes(1);
    oldBlame.resolve(blameLines('H1'));
    await nextTick();
    expect(jest.mocked(repo.blame).mock.calls.map(([, , revision]) => revision)).toEqual([
      'H1',
      'H2',
    ]);
    expect(owner.getCached(filePath)).toBeUndefined();

    newBlame.resolve(blameLines('H2'));
    await expect(result).resolves.toEqual(blameLines('H2'));
    expect(owner.getCached(filePath)).toEqual(blameLines('H2'));
  });

  it('shares pending requests and drops their late results after disposal', async () => {
    const pendingBlame = defer<BlameLines>();
    jest.mocked(repo.blame).mockReturnValue(pendingBlame.promise);
    owner = new RepositoryBlame(repo, ctx);
    const first = owner.get(filePath);
    const second = owner.get(filePath);
    const secondSettled = jest.fn();
    void second.then(secondSettled);
    await Promise.resolve();
    expect(secondSettled).not.toHaveBeenCalled();
    expect(repo.blame).toHaveBeenCalledTimes(1);

    owner.dispose();
    owner.dispose();
    pendingBlame.resolve(blameLines('H1'));
    await expect(Promise.all([first, second])).resolves.toEqual([undefined, undefined]);
    expect(owner.getCached(filePath)).toBeUndefined();
    await expect(owner.get(filePath)).resolves.toBeUndefined();
    expect(repo.blame).toHaveBeenCalledTimes(1);
    expect(stopObservingHead).toHaveBeenCalledTimes(1);
  });

  it('returns the new head to a caller joining an invalidated completed request', async () => {
    owner = new RepositoryBlame(repo, ctx);
    const refreshed = defer<BlameLines | undefined>();
    owner.onDidChange(() => {
      void owner!.get(filePath).then(refreshed.resolve);
    });
    jest.mocked(ctx.tracker.track).mockImplementationOnce(() => {
      queueMicrotask(() => headChanges.emit('head', {hash: 'H2'} as CommitInfo));
    });

    await owner.get(filePath);
    await expect(refreshed.promise).resolves.toEqual(blameLines('H2'));
    expect(jest.mocked(repo.blame).mock.calls.map(([, , revision]) => revision)).toEqual([
      'H1',
      'H2',
    ]);
  });
});

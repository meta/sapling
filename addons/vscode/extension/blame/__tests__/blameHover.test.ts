/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import {GitHubCodeReviewProvider} from 'isl-server/src/github/githubCodeReviewProvider';
import type {Repository} from 'isl-server/src/Repository';
import type {CommitInfo} from 'isl/src/types';
import {mockLogger} from 'shared/testUtils';
import {getDiffBlameHoverMarkup} from '../blameHover';

describe('blame hover', () => {
  const mockRepo = {
    codeReviewProvider: new GitHubCodeReviewProvider(
      {type: 'github', owner: 'facebook', repo: 'sapling', hostname: 'github.com'},
      mockLogger,
    ),
  } as unknown as Repository;
  const mockCommit = {
    hash: 'a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2',
    date: new Date(),
    author: 'person',
    title: 'My cool PR',
  } as unknown as CommitInfo;
  it('renders attachec PR links', () => {
    expect(
      getDiffBlameHoverMarkup(mockRepo, {
        ...mockCommit,
        date: new Date(),
        description: 'added some stuff',
        diffId: '1234',
      } as unknown as CommitInfo),
    ).toEqual(
      `\
**person** - [#1234](https://github.com/facebook/sapling/pull/1234) (just now)

**My cool PR**


added some stuff`,
    );
  });

  it('renders detected PR links', () => {
    expect(
      getDiffBlameHoverMarkup(mockRepo, {
        ...mockCommit,
        description: 'added some stuff in #1234',
      } as unknown as CommitInfo),
    ).toEqual(
      `\
**person** - [#1234](https://github.com/facebook/sapling/pull/1234) (just now)

**My cool PR**


added some stuff in #1234`,
    );
  });

  it('falls back to commit hash', () => {
    expect(
      getDiffBlameHoverMarkup(mockRepo, {
        ...mockCommit,
        description: 'added some stuff',
      } as unknown as CommitInfo),
    ).toEqual(
      `\
**person** - [\`a1b2c3d4e5f6\`](https://github.com/facebook/sapling/commit/a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4e5f6a1b2) (just now)

**My cool PR**


added some stuff`,
    );
  });
});

/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import {act, fireEvent, screen, waitFor, within} from '@testing-library/react';
import fs from 'node:fs';
import path from 'node:path';
import {initRepo} from './setup';

describe('files that start with - integration test', () => {
  it('adds them as files without running them as flags', async () => {
    const {cleanup, sl, writeFileInRepo, repoDir} = await initRepo();
    const {ignoreRTL} = await import('../src/testQueries');
    const configFile = '--config=hooks.pre-add=echo ran>isl-hook-marker';
    const dashFile = '-leading-dash.txt';
    await act(async () => {
      await writeFileInRepo(configFile, 'a');
      await writeFileInRepo(dashFile, 'b');
    });

    const clickAdd = async (file: string) => {
      const label = await waitFor(() =>
        within(screen.getByTestId('commit-tree-root')).getByText(ignoreRTL(file)),
      );
      const row = label.closest('.changed-file') as HTMLElement;
      const addButton = row.querySelector('.codicon-add')?.closest('button');
      expect(addButton).toBeTruthy();
      act(() => {
        fireEvent.click(addButton as HTMLButtonElement);
      });
      await waitFor(async () => {
        const status = JSON.parse((await sl(['status', '-Tjson'])).stdout);
        expect(status).toContainEqual(expect.objectContaining({path: file, status: 'A'}));
      });
    };

    await clickAdd(configFile);
    await clickAdd(dashFile);

    expect(fs.existsSync(path.join(repoDir, 'isl-hook-marker'))).toBe(false);

    await act(cleanup);
  });
});

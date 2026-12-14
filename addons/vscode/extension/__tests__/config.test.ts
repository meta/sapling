/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import * as vscode from 'vscode';
import {shouldShowGeneratedFiles} from '../config';

jest.mock('vscode', () => {
  const actualVscode = jest.requireActual('../../__mocks__/vscode');
  return {
    ...actualVscode,
  };
});

describe('shouldShowGeneratedFiles', () => {
  beforeEach(() => {
    jest.clearAllMocks();
  });

  afterEach(() => {
    jest.restoreAllMocks();
  });

  it('returns true by default', () => {
    const get = jest.fn((_key: string, defaultValue: boolean) => defaultValue);
    jest.spyOn(vscode.workspace, 'getConfiguration').mockReturnValue({get} as never);

    expect(shouldShowGeneratedFiles()).toBe(true);
    expect(vscode.workspace.getConfiguration).toHaveBeenCalledWith('sapling');
    expect(get).toHaveBeenCalledWith('isl.showGeneratedFiles', true);
  });

  it('returns false when the user opts out', () => {
    jest.spyOn(vscode.workspace, 'getConfiguration').mockReturnValue({
      get: jest.fn().mockReturnValue(false),
    } as never);

    expect(shouldShowGeneratedFiles()).toBe(false);
  });
});

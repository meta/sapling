/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import * as vscode from 'vscode';
import {vscodeCommands} from '../../commands';

jest.mock('vscode', () => jest.requireActual('../../../__mocks__/vscode'));

describe('toggle inline blame command', () => {
  const toggleInlineBlame = vscodeCommands['sapling.toggle-inline-blame'];
  const get = jest.fn();
  const inspect = jest.fn();
  const update = jest.fn().mockResolvedValue(undefined);

  beforeEach(() => {
    jest.clearAllMocks();
    inspect.mockReturnValue(undefined);
    jest.spyOn(vscode.workspace, 'getConfiguration').mockReturnValue({
      get,
      inspect,
      update,
    } as unknown as vscode.WorkspaceConfiguration);
  });

  it.each([true, false])('toggles the configured value %s', async enabled => {
    get.mockReturnValue(enabled);

    await toggleInlineBlame();

    expect(vscode.workspace.getConfiguration).toHaveBeenCalledWith('sapling');
    expect(get).toHaveBeenCalledWith('showInlineBlame', true);
    expect(update).toHaveBeenCalledTimes(1);
    expect(update).toHaveBeenCalledWith(
      'showInlineBlame',
      !enabled,
      vscode.ConfigurationTarget.Global,
    );
  });

  it('turns blame off when the setting uses its default', async () => {
    get.mockImplementation((_key: string, defaultValue: boolean) => defaultValue);

    await toggleInlineBlame();

    expect(update).toHaveBeenCalledWith(
      'showInlineBlame',
      false,
      vscode.ConfigurationTarget.Global,
    );
  });

  it('updates an existing workspace override', async () => {
    get.mockReturnValue(false);
    inspect.mockReturnValue({workspaceValue: false});

    await toggleInlineBlame();

    expect(update).toHaveBeenCalledWith(
      'showInlineBlame',
      true,
      vscode.ConfigurationTarget.Workspace,
    );
  });
});

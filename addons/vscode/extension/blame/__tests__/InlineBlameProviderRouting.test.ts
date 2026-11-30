/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {Repository} from 'isl-server/src/Repository';
import type {RepositoryContext} from 'isl-server/src/serverTypes';
import type {Disposable, TextEditor} from 'vscode';
import type {VSCodeRepo, VSCodeReposList} from '../../VSCodeRepo';

import {mockLogger} from 'shared/testUtils';
import {Uri, window, workspace} from 'vscode';
import {EditorBlameSession} from '../EditorBlameSession';
import {RepositoryBlame} from '../RepositoryBlame';
import {InlineBlameProvider} from '../blame';

jest.mock('../../Internal', () => ({Internal: {}}));
jest.mock('../EditorBlameSession', () => ({
  EditorBlameSession: jest.fn().mockImplementation((editor, blame) => ({
    editor,
    blame,
    refresh: jest.fn(),
    dispose: jest.fn(),
  })),
}));
jest.mock('../RepositoryBlame', () => ({
  RepositoryBlame: jest.fn().mockImplementation(repo => ({repo, dispose: jest.fn()})),
}));

const repo = {} as Repository;
const otherRepo = {} as Repository;
const ctx = {logger: mockLogger} as unknown as RepositoryContext;
const repoForPath = jest.fn();
const reposList = {
  repoForPath,
  subscribeWithinAllRepos: jest.fn((bind: (repo: VSCodeRepo) => Disposable) => {
    const bindings = [repo, otherRepo].map(repo => bind({repo} as VSCodeRepo));
    return {dispose: () => bindings.forEach(binding => binding.dispose())};
  }),
} as unknown as VSCodeReposList;
let provider: InlineBlameProvider | undefined;

function editor(path: string, scheme = 'file'): TextEditor {
  return {document: {uri: Uri.file(path).with({scheme})}} as TextEditor;
}

function session(index: number): EditorBlameSession {
  return jest.mocked(EditorBlameSession).mock.results[index].value;
}

function changeFocus(next: TextEditor | undefined): void {
  window.activeTextEditor = next;
  const listener = jest.mocked(window.onDidChangeActiveTextEditor).mock.calls[0][0];
  listener(next);
}

beforeEach(() => {
  jest.useFakeTimers();
  jest.clearAllMocks();
  jest.spyOn(workspace, 'getConfiguration').mockReturnValue({
    get: jest.fn(() => true),
  } as unknown as ReturnType<typeof workspace.getConfiguration>);
  repoForPath.mockImplementation(path =>
    path.startsWith('/repo/') ? {repo} : path.startsWith('/other/') ? {repo: otherRepo} : undefined,
  );
  window.activeTextEditor = undefined;
});

afterEach(() => {
  provider?.dispose();
  provider = undefined;
  window.activeTextEditor = undefined;
  jest.clearAllTimers();
  jest.useRealTimers();
  jest.restoreAllMocks();
});

it('creates and refreshes a session for the active file in its repository', () => {
  const active = editor('/repo/file.ts');
  window.activeTextEditor = active;
  provider = new InlineBlameProvider(reposList, ctx);

  expect(repoForPath).toHaveBeenCalledWith('/repo/file.ts');
  expect(RepositoryBlame).toHaveBeenCalledTimes(2);
  expect(RepositoryBlame).toHaveBeenNthCalledWith(1, repo, ctx);
  expect(RepositoryBlame).toHaveBeenNthCalledWith(2, otherRepo, ctx);
  expect(EditorBlameSession).toHaveBeenCalledTimes(1);
  const blame = jest.mocked(RepositoryBlame).mock.results[0].value;
  expect(EditorBlameSession).toHaveBeenCalledWith(active, blame, ctx);
  expect(session(0).refresh).toHaveBeenCalledTimes(1);
});

const excludedEditors: Array<[string, TextEditor | undefined]> = [
  ['no active editor', undefined],
  ['non-file document', editor('/repo/file.ts', 'git')],
  ['workspace configuration', editor('/repo/project.code-workspace')],
  ['file without a repository', editor('/untracked/file.ts')],
];

it.each(excludedEditors)('does not create an editor session for %s', (_label, active) => {
  window.activeTextEditor = active;
  provider = new InlineBlameProvider(reposList, ctx);

  expect(RepositoryBlame).toHaveBeenCalledTimes(2);
  expect(EditorBlameSession).not.toHaveBeenCalled();
  if (active == null) {
    expect(repoForPath).not.toHaveBeenCalled();
  } else {
    expect(repoForPath).toHaveBeenCalledWith(active.document.uri.fsPath);
  }
});

it('replaces the editor session after the focus debounce while reusing its repository', () => {
  const first = editor('/repo/first.ts');
  const second = editor('/repo/second.ts');
  window.activeTextEditor = first;
  provider = new InlineBlameProvider(reposList, ctx);

  changeFocus(second);
  expect(session(0).dispose).toHaveBeenCalledTimes(1);
  jest.advanceTimersByTime(1499);
  expect(EditorBlameSession).toHaveBeenCalledTimes(1);
  jest.advanceTimersByTime(1);

  expect(RepositoryBlame).toHaveBeenCalledTimes(2);
  expect(EditorBlameSession).toHaveBeenCalledTimes(2);
  expect(session(1)).not.toBe(session(0));
  const blame = jest.mocked(RepositoryBlame).mock.results[0].value;
  expect(EditorBlameSession).toHaveBeenLastCalledWith(second, blame, ctx);
  expect(session(1).refresh).toHaveBeenCalledTimes(1);
});

it('uses a separate repository owner when focus moves to another repository', () => {
  window.activeTextEditor = editor('/repo/file.ts');
  provider = new InlineBlameProvider(reposList, ctx);
  const next = editor('/other/file.ts');

  changeFocus(next);
  jest.advanceTimersByTime(1500);

  expect(session(0).dispose).toHaveBeenCalledTimes(1);
  expect(RepositoryBlame).toHaveBeenCalledTimes(2);
  expect(RepositoryBlame).toHaveBeenLastCalledWith(otherRepo, ctx);
  expect(EditorBlameSession).toHaveBeenCalledTimes(2);
  const blame = jest.mocked(RepositoryBlame).mock.results[1].value;
  expect(EditorBlameSession).toHaveBeenLastCalledWith(next, blame, ctx);
  expect(session(1).refresh).toHaveBeenCalledTimes(1);
});

it.each(excludedEditors)('disposes the old session without replacing it for %s', (_label, next) => {
  window.activeTextEditor = editor('/repo/file.ts');
  provider = new InlineBlameProvider(reposList, ctx);

  changeFocus(next);
  expect(session(0).dispose).toHaveBeenCalledTimes(1);
  jest.advanceTimersByTime(1500);

  expect(RepositoryBlame).toHaveBeenCalledTimes(2);
  expect(EditorBlameSession).toHaveBeenCalledTimes(1);
  expect(session(0).refresh).toHaveBeenCalledTimes(1);
});

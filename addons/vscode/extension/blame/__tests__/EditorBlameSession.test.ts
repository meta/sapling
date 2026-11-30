/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {Repository} from 'isl-server/src/Repository';
import type {RepositoryContext} from 'isl-server/src/serverTypes';
import type {CommitInfo} from 'isl/src/types';
import type {Selection, TextEditor} from 'vscode';
import type {BlameLines} from '../RepositoryBlame';

import {mockLogger} from 'shared/testUtils';
import {defer} from 'shared/utils';
import {MarkdownString, Position, Range, Uri, window} from 'vscode';
import {EditorBlameSession} from '../EditorBlameSession';
import {RepositoryBlame} from '../RepositoryBlame';

jest.mock('vscode', () => ({
  ...jest.requireActual('../../../__mocks__/vscode'),
  Position: class {
    constructor(
      public line: number,
      public character: number,
    ) {}
  },
  Range: class {
    constructor(
      public start: unknown,
      public end: unknown,
    ) {}
  },
  MarkdownString: class {
    constructor(public value: string) {}
  },
  DecorationRangeBehavior: {ClosedOpen: 3},
}));
jest.mock('../../Internal', () => ({Internal: {showAuthorNameInInlineBlame: () => true}}));
jest.mock('isl-server/src/analytics/environment', () => ({getUsername: () => 'you'}));

let first: EditorBlameSession | undefined;
let second: EditorBlameSession | undefined;
let blame: RepositoryBlame | undefined;

afterEach(() => {
  first?.dispose();
  second?.dispose();
  blame?.dispose();
  jest.useRealTimers();
  jest.restoreAllMocks();
});

it('shows nothing for a file without blame at the head commit', async () => {
  jest.useFakeTimers();
  jest.spyOn(window, 'createTextEditorDecorationType');
  const head = {hash: 'H1'} as CommitInfo;
  const repo = {
    info: {repoRoot: '/repo'},
    getHeadCommit: () => head,
    subscribeToHeadCommit: () => ({dispose: jest.fn()}),
    // `Repository.blame` returns no lines for an untracked or ignored file.
    blame: jest.fn(() => Promise.resolve([])),
  } as unknown as Repository;
  const ctx = {
    cmd: 'sl',
    cwd: '/repo',
    logger: mockLogger,
    tracker: {track: jest.fn(), error: jest.fn()},
  } as unknown as RepositoryContext;
  const editor = {
    document: {
      uri: Uri.file('/repo/untracked.ts'),
      getText: () => 'scratch\nmore\n',
      lineAt: () => ({range: {end: new Position(0, 7)}}),
    },
    selection: {active: new Position(0, 0)},
    setDecorations: jest.fn(),
  } as unknown as TextEditor;
  blame = new RepositoryBlame(repo, ctx);
  first = new EditorBlameSession(editor, blame, ctx);

  await first.refresh();
  const nextLine = {active: new Position(1, 0), isEmpty: true} as Selection;
  first.selectionChanged({textEditor: editor, selections: [nextLine], kind: 1});
  await jest.advanceTimersByTimeAsync(50);
  first.documentChanged({document: editor.document, contentChanges: [], reason: undefined});
  await jest.advanceTimersByTimeAsync(500);

  expect(repo.blame).toHaveBeenCalledTimes(1);
  expect(editor.setDecorations).not.toHaveBeenCalled();
  expect(window.createTextEditorDecorationType).not.toHaveBeenCalled();
});

it('realigns cached blame when replacing an editor during an in-flight fetch', async () => {
  jest.useFakeTimers({now: new Date('2026-11-24T00:00:00Z')});
  jest.spyOn(window, 'createTextEditorDecorationType').mockImplementation(() => ({
    key: 'blame',
    dispose: jest.fn(),
  }));
  const firstCommit = {
    hash: 'H1',
    title: 'First change',
    description: '',
    author: 'A Person <person@example.com>',
    date: new Date(),
  } as CommitInfo;
  const secondCommit = {...firstCommit, hash: 'H2', title: 'Second change'};
  const pending = defer<BlameLines>();
  const repo = {
    info: {repoRoot: '/repo'},
    getHeadCommit: () => firstCommit,
    subscribeToHeadCommit: (listener: (head: CommitInfo) => unknown) => {
      listener(firstCommit);
      return {dispose: jest.fn()};
    },
    blame: jest.fn(() => pending.promise),
  } as unknown as Repository;
  const ctx = {
    cmd: 'sl',
    cwd: '/repo',
    logger: mockLogger,
    tracker: {track: jest.fn(), error: jest.fn()},
  } as unknown as RepositoryContext;
  const editorA = {
    document: {
      uri: Uri.file('/repo/file.ts'),
      getText: () => 'first\nsecond\n',
      lineAt: () => ({range: {end: new Position(1, 6)}}),
    },
    selection: {active: new Position(0, 0)},
    setDecorations: jest.fn(),
  } as unknown as TextEditor;
  const editorB = {...editorA, setDecorations: jest.fn()};
  blame = new RepositoryBlame(repo, ctx);
  first = new EditorBlameSession(editorA, blame, ctx);
  const firstRefresh = first.refresh();
  first.dispose();
  second = new EditorBlameSession(editorB, blame, ctx);
  const secondRefresh = second.refresh();
  await Promise.resolve();

  pending.resolve([
    ['first\n', firstCommit],
    ['second\n', secondCommit],
  ]);
  await Promise.all([firstRefresh, secondRefresh]);
  jest.mocked(editorB.setDecorations).mockClear();
  editorB.selection = {active: new Position(1, 0), isEmpty: true} as Selection;
  second.selectionChanged({textEditor: editorB, selections: [editorB.selection], kind: 1});
  await jest.advanceTimersByTimeAsync(50);

  expect(repo.blame).toHaveBeenCalledTimes(1);
  expect(editorB.setDecorations).toHaveBeenCalledTimes(1);
  expect(window.createTextEditorDecorationType).toHaveBeenLastCalledWith({
    dark: {
      after: {
        color: '#ffffff33',
        contentText: 'A Person, just now \u2022 Second change',
        margin: '0 0 0 3vw',
      },
    },
    light: {
      after: {
        color: '#00000033',
        contentText: 'A Person, just now \u2022 Second change',
        margin: '0 0 0 3vw',
      },
    },
    rangeBehavior: 3,
  });
  const end = new Position(1, 6);
  expect(editorB.setDecorations).toHaveBeenCalledWith(expect.anything(), [
    {
      range: new Range(end, end),
      hoverMessage: new MarkdownString(
        '**A Person <person@example.com>** - H2 (just now)\n\n**Second change**\n\n\n',
      ),
    },
  ]);
});

/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {Repository} from 'isl-server/src/Repository';
import type {RepositoryContext} from 'isl-server/src/serverTypes';
import type {CommitInfo} from 'isl/src/types';
import type {
  ConfigurationChangeEvent,
  TextDocumentChangeEvent,
  TextEditor,
  TextEditorDecorationType,
  TextEditorSelectionChangeEvent,
  WorkspaceConfiguration,
} from 'vscode';
import type {VSCodeRepo, VSCodeReposList} from '../../VSCodeRepo';

import {mockLogger} from 'shared/testUtils';
import {defer} from 'shared/utils';
import {commands, Position, Range, Uri, window, workspace} from 'vscode';
import {Internal} from '../../Internal';
import {InlineBlameProvider} from '../blame';
import {EditorBlameSession} from '../EditorBlameSession';
import {RepositoryBlame} from '../RepositoryBlame';

jest.mock('vscode', () => {
  const vscode = jest.requireActual('../../../__mocks__/vscode');
  return {
    ...vscode,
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
  };
});
jest.mock('../../Internal', () => ({
  Internal: {
    shouldEnableBlame: jest.fn(() => true),
    showAuthorNameInInlineBlame: () => true,
  },
}));
jest.mock('isl-server/src/analytics/environment', () => ({getUsername: () => 'you'}));

type BlameLines = Awaited<ReturnType<Repository['blame']>>;
type BlameDecoration = TextEditorDecorationType & {contentText?: string};

class TestEvent<T> {
  private listeners = new Set<(event: T) => unknown>();

  subscribe = jest.fn((listener: (event: T) => unknown) => {
    this.listeners.add(listener);
    return {dispose: () => this.listeners.delete(listener)};
  });

  fire(event: T): void {
    for (const listener of [...this.listeners]) {
      listener(event);
    }
  }

  get size(): number {
    return this.listeners.size;
  }
}

function commit(hash: string): CommitInfo {
  return {
    hash,
    title: `${hash} title`,
    description: '',
    author: 'A Person <person@example.com>',
    date: new Date(),
    isDot: true,
  } as CommitInfo;
}

function blameLines(hash: string): BlameLines {
  return [['line\n', commit(hash)]];
}

function editorForPath(path = '/repo/file.ts'): TextEditor {
  return {
    document: {
      uri: Uri.file(path),
      getText: () => 'line\n',
      lineAt: () => ({range: new Range(new Position(0, 0), new Position(0, 4))}),
    },
    selection: {active: new Position(0, 0)},
    setDecorations: jest.fn(),
  } as unknown as TextEditor;
}

function renderedBlame(editor: TextEditor): Array<string | undefined> {
  return jest
    .mocked(editor.setDecorations)
    .mock.calls.map(([decoration]) => (decoration as BlameDecoration).contentText);
}

type TestRepository = Repository & {headChanges: TestEvent<CommitInfo>};

function repository(hash = 'H1'): TestRepository {
  const headChanges = new TestEvent<CommitInfo>();
  return {
    info: {repoRoot: '/repo'},
    getHeadCommit: () => commit(hash),
    subscribeToHeadCommit: (callback: (head: CommitInfo) => unknown) => {
      callback(commit(hash));
      return headChanges.subscribe(callback);
    },
    blame: jest.fn(() => Promise.resolve(blameLines(hash))),
    headChanges,
  } as unknown as TestRepository;
}

function setActiveEditor(editor: TextEditor | undefined): void {
  Object.defineProperty(window, 'activeTextEditor', {value: editor, configurable: true});
}

let ctx: RepositoryContext;
let editor: TextEditor;
let repo: TestRepository;
let currentRepo: TestRepository | undefined;
let inlineEnabled: boolean;
let configurationChanges: TestEvent<ConfigurationChangeEvent>;
let activeEditorChanges: TestEvent<TextEditor | undefined>;
let selectionChanges: TestEvent<TextEditorSelectionChangeEvent>;
let documentChanges: TestEvent<TextDocumentChangeEvent>;
let repositoriesChanged: TestEvent<void>;
let reposList: VSCodeReposList;
let provider: InlineBlameProvider | undefined;
let session: EditorBlameSession | undefined;
let ownedBlame: RepositoryBlame | undefined;

beforeEach(() => {
  jest.useFakeTimers({now: new Date('2026-11-24T00:00:00Z')});
  jest.clearAllMocks();
  jest.mocked(commands.executeCommand).mockClear();
  jest.mocked(Internal.shouldEnableBlame!).mockReturnValue(true);
  editor = editorForPath();
  setActiveEditor(editor);
  repo = repository();
  currentRepo = repo;
  inlineEnabled = true;
  configurationChanges = new TestEvent();
  activeEditorChanges = new TestEvent();
  selectionChanges = new TestEvent();
  documentChanges = new TestEvent();
  repositoriesChanged = new TestEvent();
  ctx = {
    cmd: 'sl',
    cwd: '/repo',
    logger: mockLogger,
    tracker: {track: jest.fn(), error: jest.fn()},
  } as unknown as RepositoryContext;
  jest.spyOn(workspace, 'getConfiguration').mockReturnValue({
    get: (key: string, fallback: unknown) =>
      key === 'sapling.showInlineBlame' ? inlineEnabled : fallback,
  } as WorkspaceConfiguration);
  jest
    .spyOn(workspace, 'onDidChangeConfiguration')
    .mockImplementation(configurationChanges.subscribe);
  jest
    .spyOn(window, 'onDidChangeActiveTextEditor')
    .mockImplementation(activeEditorChanges.subscribe);
  jest
    .spyOn(window, 'onDidChangeTextEditorSelection')
    .mockImplementation(selectionChanges.subscribe);
  jest.spyOn(workspace, 'onDidChangeTextDocument').mockImplementation(documentChanges.subscribe);
  jest.spyOn(window, 'createTextEditorDecorationType').mockImplementation(
    options =>
      ({
        key: 'blame',
        dispose: jest.fn(),
        contentText: options.dark?.after?.contentText,
      }) as BlameDecoration,
  );
  reposList = {
    repoForPath: () => (currentRepo == null ? undefined : {repo: currentRepo}),
    subscribeWithinAllRepos: (bind: (repo: VSCodeRepo) => {dispose(): void}) => {
      const subscriptions = new Map<Repository, {dispose(): void}>();
      const update = () => {
        if (currentRepo != null && !subscriptions.has(currentRepo)) {
          subscriptions.set(currentRepo, bind({repo: currentRepo} as unknown as VSCodeRepo));
        }
        for (const [boundRepo, subscription] of subscriptions) {
          if (boundRepo !== currentRepo) {
            subscription.dispose();
            subscriptions.delete(boundRepo);
          }
        }
      };
      update();
      const observer = repositoriesChanged.subscribe(update);
      return {
        dispose: () => {
          observer.dispose();
          for (const subscription of subscriptions.values()) {
            subscription.dispose();
          }
        },
      };
    },
  } as unknown as VSCodeReposList;
});

afterEach(() => {
  provider?.dispose();
  session?.dispose();
  ownedBlame?.dispose();
  provider = undefined;
  session = undefined;
  ownedBlame = undefined;
  jest.clearAllTimers();
  jest.useRealTimers();
  jest.restoreAllMocks();
});

function setEnabled(enabled: boolean): void {
  inlineEnabled = enabled;
  configurationChanges.fire({affectsConfiguration: key => key === 'sapling.showInlineBlame'});
}

describe('InlineBlameProvider', () => {
  it('exports whether Sapling can provide blame for the toggle command', () => {
    inlineEnabled = false;
    provider = new InlineBlameProvider(reposList, ctx);
    expect(commands.executeCommand).toHaveBeenCalledWith(
      'setContext',
      'sapling:blameAvailable',
      true,
    );

    jest.mocked(Internal.shouldEnableBlame!).mockReturnValue(false);
    setEnabled(true);
    expect(commands.executeCommand).toHaveBeenCalledWith(
      'setContext',
      'sapling:blameAvailable',
      false,
    );
  });

  it('loads the initial editor when its repository becomes available', async () => {
    currentRepo = undefined;
    provider = new InlineBlameProvider(reposList, ctx);
    await jest.advanceTimersByTimeAsync(0);
    expect(repo.blame).not.toHaveBeenCalled();

    currentRepo = repo;
    repositoriesChanged.fire();
    await jest.advanceTimersByTimeAsync(0);

    expect(repo.blame).toHaveBeenCalledTimes(1);
    expect(renderedBlame(editor)).toEqual(['A Person, just now • H1 title']);
  });

  it('reenables blame without duplicating editor subscriptions', async () => {
    provider = new InlineBlameProvider(reposList, ctx);
    await jest.advanceTimersByTimeAsync(0);

    setEnabled(false);
    expect(configurationChanges.size).toBe(1);
    expect(activeEditorChanges.size).toBe(0);
    expect(repo.headChanges.size).toBe(0);
    jest.mocked(editor.setDecorations).mockClear();

    setEnabled(true);
    await jest.advanceTimersByTimeAsync(0);
    setEnabled(true);
    expect(activeEditorChanges.size).toBe(1);
    expect(selectionChanges.size).toBe(1);
    expect(documentChanges.size).toBe(1);
    expect(repo.headChanges.size).toBe(1);
    expect(renderedBlame(editor)).toEqual(['A Person, just now • H1 title']);
  });

  it('cancels delayed editor focus when disabled', async () => {
    provider = new InlineBlameProvider(reposList, ctx);
    await jest.advanceTimersByTimeAsync(0);
    jest.mocked(repo.blame).mockClear();
    const other = editorForPath('/repo/other.ts');
    setActiveEditor(other);
    activeEditorChanges.fire(other);

    setEnabled(false);
    await jest.advanceTimersByTimeAsync(1500);

    expect(repo.blame).not.toHaveBeenCalled();
    expect(other.setDecorations).not.toHaveBeenCalled();
  });

  it('disposes removed repositories and uses a replacement at the same root', async () => {
    provider = new InlineBlameProvider(reposList, ctx);
    await jest.advanceTimersByTimeAsync(0);
    jest.mocked(editor.setDecorations).mockClear();

    currentRepo = undefined;
    repositoriesChanged.fire();
    expect(repo.headChanges.size).toBe(0);

    const replacement = repository('H2');
    currentRepo = replacement;
    repositoriesChanged.fire();
    await jest.advanceTimersByTimeAsync(0);

    expect(replacement.blame).toHaveBeenCalledWith(expect.anything(), '/repo/file.ts', 'H2');
    expect(renderedBlame(editor)).toEqual(['A Person, just now • H2 title']);
  });
});

describe('EditorBlameSession', () => {
  it('ignores a refresh superseded by a newer head', async () => {
    const oldBlame = defer<BlameLines>();
    const newBlame = defer<BlameLines>();
    ownedBlame = new RepositoryBlame(repo, ctx);
    jest
      .spyOn(ownedBlame, 'get')
      .mockReturnValueOnce(oldBlame.promise)
      .mockReturnValueOnce(newBlame.promise);
    session = new EditorBlameSession(editor, ownedBlame, ctx);
    const firstRefresh = session.refresh();

    oldBlame.resolve(blameLines('H1'));
    repo.headChanges.fire(commit('H2'));
    await jest.advanceTimersByTimeAsync(0);
    expect(editor.setDecorations).not.toHaveBeenCalled();

    newBlame.resolve(blameLines('H2'));
    await firstRefresh;
    await jest.advanceTimersByTimeAsync(0);
    expect(renderedBlame(editor)).toEqual(['A Person, just now • H2 title']);
  });

  it('keeps the active edit when another document changes during debounce', async () => {
    ownedBlame = new RepositoryBlame(repo, ctx);
    session = new EditorBlameSession(editor, ownedBlame, ctx);
    await session.refresh();
    jest.mocked(editor.setDecorations).mockClear();
    jest.spyOn(editor.document, 'getText').mockReturnValue('changed\n');

    session.documentChanged({document: editor.document, contentChanges: [], reason: undefined});
    await jest.advanceTimersByTimeAsync(250);
    session.documentChanged({
      document: editorForPath('/repo/other.ts').document,
      contentChanges: [],
      reason: undefined,
    });
    await jest.advanceTimersByTimeAsync(500);

    expect(renderedBlame(editor)).toEqual(['(you) • Local Changes']);
  });

  it('updates blame after a command moves the cursor', async () => {
    jest.spyOn(editor.document, 'getText').mockReturnValue('line\nother\n');
    jest.mocked(repo.blame).mockResolvedValue([
      ['line\n', commit('H1')],
      ['other\n', commit('H2')],
    ]);
    ownedBlame = new RepositoryBlame(repo, ctx);
    session = new EditorBlameSession(editor, ownedBlame, ctx);
    await session.refresh();
    jest.mocked(editor.setDecorations).mockClear();
    const selection = {active: new Position(1, 0), isEmpty: true};
    Object.defineProperty(editor, 'selection', {value: selection, configurable: true});

    session.selectionChanged({
      textEditor: editor,
      selections: [selection],
      kind: 3, // TextEditorSelectionChangeKind.Command
    } as unknown as TextEditorSelectionChangeEvent);
    await jest.advanceTimersByTimeAsync(50);

    expect(renderedBlame(editor)).toEqual(['A Person, just now • H2 title']);
  });

  it('follows the cursor when an undo moves it', async () => {
    jest.spyOn(editor.document, 'getText').mockReturnValue('line\nother\n');
    jest.mocked(repo.blame).mockResolvedValue([
      ['line\n', commit('H1')],
      ['other\n', commit('H2')],
    ]);
    ownedBlame = new RepositoryBlame(repo, ctx);
    session = new EditorBlameSession(editor, ownedBlame, ctx);
    await session.refresh();
    jest.mocked(editor.setDecorations).mockClear();
    const selection = {active: new Position(1, 0), isEmpty: true};
    Object.defineProperty(editor, 'selection', {value: selection, configurable: true});

    // VS Code reports an undo's cursor move without a kind, followed by the document change.
    session.selectionChanged({
      textEditor: editor,
      selections: [selection],
      kind: undefined,
    } as unknown as TextEditorSelectionChangeEvent);
    session.documentChanged({
      document: editor.document,
      contentChanges: [],
      reason: 1, // TextDocumentChangeReason.Undo
    });
    await jest.advanceTimersByTimeAsync(500);

    expect(renderedBlame(editor)).toEqual(['A Person, just now • H2 title']);
  });
});

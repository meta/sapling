/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import {act, fireEvent, render, screen, within} from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import * as fs from 'node:fs';
import * as path from 'node:path';
import App from '../App';
import {commitMode} from '../CommitInfoView/CommitInfoState';
import {dispatchCommand} from '../ISLShortcuts';
import {readAtom, writeAtom} from '../jotaiUtils';
import {operationLockAtom} from '../operationLock';
import {PullOperation} from '../operations/PullOperation';
import {
  operationBeingPreviewed,
  operationList,
  queuedOperations,
  runOperation,
} from '../operationsState';
import platform from '../platform';
import {selectedCommits} from '../selection';
import {CommitTreeListTestUtils} from '../testQueries';
import {
  closeCommitInfoSidebar,
  commitInfoIsOpen,
  getMessagesOfTypeSentToServer,
  openCommitInfoSidebar,
  resetTestMessages,
  simulateCommits,
  simulateMessageFromServer,
  simulateRepoConnected,
  simulateUncommittedChangedFiles,
  TEST_COMMIT_HISTORY,
} from '../testUtils';

const REASON = 'The agent is working in this checkout.';

function lock(reason?: string) {
  act(() => writeAtom(operationLockAtom, reason == null ? {} : {reason}));
}

function unlock() {
  act(() => writeAtom(operationLockAtom, null));
}

function gotoButton(hash: string): HTMLButtonElement {
  const button = screen.getByTestId(`commit-${hash}`).querySelector('.goto-button button');
  expect(button).not.toBeNull();
  return button as HTMLButtonElement;
}

function banner(): HTMLElement {
  return screen.getByTestId('operation-lock-banner');
}

/** The person was pointed at the lock banner (not just shown it: it is always there while locked). */
function expectNudged() {
  expect(banner()).toHaveClass('operation-lock-banner-nudge');
}

function hover(element: HTMLElement) {
  fireEvent.mouseEnter(element.closest('.tooltip-creator') as HTMLElement);
}

describe('operation lock', () => {
  beforeEach(() => {
    resetTestMessages();
    render(<App />);
    act(() => {
      simulateRepoConnected();
      closeCommitInfoSidebar();
      simulateCommits({value: TEST_COMMIT_HISTORY});
    });
  });

  afterEach(() => {
    unlock();
  });

  describe('banner', () => {
    it('shows a padlock and the reason only while locked', () => {
      expect(screen.queryByTestId('operation-lock-banner')).not.toBeInTheDocument();
      lock(REASON);
      expect(banner()).toHaveTextContent(REASON);
      expect(banner().querySelector('.codicon-lock')).not.toBeNull();
      unlock();
      expect(screen.queryByTestId('operation-lock-banner')).not.toBeInTheDocument();
    });

    it('shows the default reason when the host gives none', () => {
      lock();
      expect(banner()).toHaveTextContent(
        'The agent is in control. Stop it to unlock, or send it a request.',
      );
    });

    it('pulses when a locked control is clicked, and runs nothing', () => {
      lock(REASON);
      expect(banner()).not.toHaveClass('operation-lock-banner-nudge');
      act(() => {
        fireEvent.click(gotoButton('c'));
      });
      expect(getMessagesOfTypeSentToServer('runOperation')).toEqual([]);
      expectNudged();
    });

    it('pulses, or under reduced motion highlights, in CSS alone', () => {
      // jsdom does not apply stylesheets, so check the rules themselves.
      const css = fs
        .readFileSync(path.join(__dirname, '..', 'operationLock.css'), 'utf8')
        .replace(/\s+/g, ' ');
      expect(css).toContain(
        '.operation-lock-banner-nudge { animation: operation-lock-pulse 280ms ease-in-out; }',
      );
      expect(css).toContain('50% { transform: scale(1.03); }');
      expect(css).toMatch(
        /@media \(prefers-reduced-motion: reduce\) \{ \.operation-lock-banner-nudge \{ animation: none; \} \.operation-lock-banner-nudge \.banner \{ outline: [^;]+; background-color: [^;]+; \} \}/,
      );
    });

    it('gives a focused locked control the reason as its accessible description', () => {
      lock(REASON);
      const goto = gotoButton('c');
      act(() => goto.focus());
      expect(document.activeElement).toBe(goto);
      expect(goto).toHaveAccessibleDescription(REASON);
      unlock();
      expect(gotoButton('c')).not.toHaveAccessibleDescription(REASON);
    });

    it('marks the page as locked, so one stylesheet rule gives locked controls a not-allowed cursor', () => {
      expect(document.documentElement).not.toHaveAttribute('data-operation-locked');
      lock(REASON);
      expect(document.documentElement).toHaveAttribute('data-operation-locked');
      // jsdom does not apply stylesheets, so check the rule itself.
      const css = fs.readFileSync(path.join(__dirname, '..', 'operationLock.css'), 'utf8');
      expect(css.replace(/\s+/g, ' ')).toContain(
        "[data-operation-locked] :is([aria-disabled='true'], .context-menu-disabled-option, .drag-handle) { cursor: not-allowed; }",
      );
      unlock();
      expect(document.documentElement).not.toHaveAttribute('data-operation-locked');
    });

    it('keeps a locked control focusable and announced as disabled; Enter only pulses', () => {
      lock(REASON);
      const goto = gotoButton('c');
      expect(goto).not.toBeDisabled();
      expect(goto).toHaveAttribute('aria-disabled', 'true');
      expect(goto.tabIndex).toBe(0);
      act(() => {
        goto.focus();
        fireEvent.keyDown(goto, {key: 'Enter'});
      });
      expect(getMessagesOfTypeSentToServer('runOperation')).toEqual([]);
      expectNudged();
    });

    it('pulses when a locked context menu item is clicked', () => {
      lock(REASON);
      act(() => {
        fireEvent.contextMenu(screen.getByText('Commit C'));
      });
      act(() => {
        fireEvent.click(within(screen.getByTestId('context-menu-container')).getByText('Goto'));
      });
      expect(getMessagesOfTypeSentToServer('runOperation')).toEqual([]);
      expectNudged();
    });
  });

  describe('acknowledging the lock to the host', () => {
    const acknowledge = jest.fn();
    let originalLock: typeof platform.operationLock;

    beforeEach(() => {
      originalLock = platform.operationLock;
      platform.operationLock = {
        getLock: () => null,
        onDidChangeLock: () => ({dispose: () => undefined}),
        acknowledge,
      };
      act(() => {
        writeAtom(operationList, {currentOperation: undefined, operationHistory: []});
        writeAtom(queuedOperations, []);
      });
      acknowledge.mockClear();
    });

    afterEach(() => {
      unlock();
      platform.operationLock = originalLock;
    });

    /** Starts an operation (while unlocked) and returns its id. */
    function start(): string {
      act(() => {
        runOperation(new PullOperation());
      });
      const sent = getMessagesOfTypeSentToServer('runOperation');
      return sent[sent.length - 1].operation.id;
    }

    function progress(id: string, kind: 'exit' | 'spawn' | 'forgot') {
      act(() => {
        simulateMessageFromServer(
          kind === 'exit'
            ? {type: 'operationProgress', id, kind, exitCode: 0, timestamp: 0}
            : kind === 'spawn'
              ? {type: 'operationProgress', id, kind, queue: []}
              : {type: 'operationProgress', id, kind},
        );
      });
    }

    it('acknowledges a lock at once when nothing is running, and an unlock', () => {
      lock(REASON);
      expect(acknowledge.mock.calls).toEqual([[true]]);
      lock('A new reason');
      expect(acknowledge.mock.calls).toEqual([[true], [true]]);
      unlock();
      expect(acknowledge.mock.calls).toEqual([[true], [true], [false]]);
    });

    it('acknowledges a lock only once nothing is running or queued', () => {
      const first = start();
      const second = start(); // queued behind the first
      lock(REASON);
      expect(acknowledge).not.toHaveBeenCalled();

      progress(first, 'exit');
      expect(acknowledge).not.toHaveBeenCalled(); // the second is still queued
      progress(second, 'spawn');
      expect(acknowledge).not.toHaveBeenCalled(); // and now running
      progress(second, 'exit');
      expect(acknowledge.mock.calls).toEqual([[true]]);
    });

    it('does not acknowledge a lock the host withdrew before the operations finished', () => {
      const id = start();
      lock(REASON);
      unlock();
      progress(id, 'exit');
      expect(acknowledge.mock.calls).toEqual([[false]]);
    });

    it('acknowledges after a reconnect, once the server says it forgot the running operation', () => {
      const id = start();
      lock(REASON);
      // A reconnect: ISL asks the server about the operation it thinks is running.
      act(() => resetTestMessages());
      expect(getMessagesOfTypeSentToServer('requestMissedOperationProgress')).toEqual([
        {type: 'requestMissedOperationProgress', operationId: id},
      ]);
      expect(acknowledge).not.toHaveBeenCalled();
      progress(id, 'forgot');
      expect(acknowledge.mock.calls).toEqual([[true]]);
    });
  });

  it('does not change the preferred submit command while locked, however the select changes', () => {
    act(() => simulateRepoConnected(undefined, undefined, {preferredSubmitCommand: 'pr'}));
    act(() => {
      fireEvent.click(screen.getByTestId('settings-gear-button'));
    });
    lock(REASON);
    const select = screen
      .getAllByRole('combobox')
      .find(el => [...(el as HTMLSelectElement).options].some(o => o.value === 'ghstack')) as
      HTMLSelectElement | undefined;
    expect(select).toHaveAttribute('aria-disabled', 'true');
    // A change event with no click: what typing a letter on a focused select does.
    act(() => {
      fireEvent.change(select as HTMLSelectElement, {target: {value: 'ghstack'}});
    });
    expect(getMessagesOfTypeSentToServer('runOperation')).toEqual([]);
    expect((select as HTMLSelectElement).value).toEqual('pr');
    expectNudged();
  });

  it('runs no operation while locked, and says why', async () => {
    lock(REASON);
    let result: Promise<Error | undefined> | undefined;
    act(() => {
      result = runOperation(new PullOperation());
    });
    expect(getMessagesOfTypeSentToServer('runOperation')).toEqual([]);
    expectNudged();
    await expect(result).resolves.toBeInstanceOf(Error);
  });

  it('refuses a shortcut that changes the repository, and says why', () => {
    lock(REASON);
    act(() => {
      dispatchCommand('Pull');
    });
    expect(getMessagesOfTypeSentToServer('runOperation')).toEqual([]);
    expectNudged();
  });

  it('keeps commit details readable but not editable while locked', () => {
    act(() => {
      openCommitInfoSidebar();
    });
    lock(REASON);
    const details = within(screen.getByTestId('commit-info-view'));
    expect(details.getByText('Commit E')).toBeInTheDocument();
    expect(details.getByLabelText('Commit')).toHaveAttribute('aria-disabled', 'true');
    expect(details.getByLabelText('Amend')).not.toBeDisabled();
    expect(details.queryByText(/Click to add/)).not.toBeInTheDocument();

    unlock();
    expect(details.getByLabelText('Commit')).not.toHaveAttribute('aria-disabled');
    expect(details.getAllByText(/Click to add/).length).toBeGreaterThan(0);
  });

  it('disables a submenu that changes the repository instead of opening it', () => {
    lock(REASON);
    act(() => {
      fireEvent.contextMenu(screen.getByText('Commit C'));
    });
    const menu = within(screen.getByTestId('context-menu-container'));
    const rebaseOnto = menu.getByText('Rebase onto').closest('.context-menu-item');
    expect(rebaseOnto).toHaveAttribute('aria-disabled', 'true');
    expect(rebaseOnto).not.toHaveClass('context-menu-submenu');
  });

  it('disables a mutating button with the reason as its tooltip', async () => {
    lock(REASON);
    const goto = gotoButton('c');
    expect(goto).toHaveAttribute('aria-disabled', 'true');

    hover(goto);
    expect(screen.getByRole('tooltip')).toHaveTextContent(REASON);

    await CommitTreeListTestUtils.clickGoto('c');
    expect(getMessagesOfTypeSentToServer('runOperation')).toEqual([]);
  });

  it('gives a default reason when the host gives none', () => {
    lock();
    hover(gotoButton('c'));
    expect(screen.getByRole('tooltip')).toHaveTextContent(
      'The agent is in control. Stop it to unlock, or send it a request.',
    );
  });

  it('disables mutating context menu items but keeps read-only ones', () => {
    lock(REASON);
    act(() => {
      fireEvent.contextMenu(screen.getByText('Commit C'));
    });
    const menu = within(screen.getByTestId('context-menu-container'));
    expect(menu.getByText('Goto').closest('.context-menu-item')).toHaveAttribute(
      'aria-disabled',
      'true',
    );
    expect(
      menu.getByText('Copy Commit Hash "c"').closest('.context-menu-item'),
    ).not.toHaveAttribute('aria-disabled');

    act(() => {
      fireEvent.click(menu.getByText('Goto'));
    });
    expect(getMessagesOfTypeSentToServer('runOperation')).toEqual([]);
  });

  it('keeps selecting commits working while locked', () => {
    lock(REASON);
    act(() => {
      fireEvent.click(screen.getByText('Commit C'));
    });
    expect([...readAtom(selectedCommits)]).toEqual(['c']);
  });

  it('keeps a quick commit title when the lock arrives while the commit is being confirmed', async () => {
    act(() => {
      simulateUncommittedChangedFiles({value: [{path: 'file1.txt', status: 'M'}]});
    });
    const title = screen.getByTestId('quick-commit-title') as HTMLInputElement;
    act(() => {
      userEvent.type(title, 'My commit');
    });

    // The click awaits its confirmations before it commits; the lock lands in between.
    fireEvent.click(screen.getByTestId('quick-commit-button'));
    lock(REASON);
    await act(async () => {
      await Promise.resolve();
    });

    expect(getMessagesOfTypeSentToServer('runOperation')).toEqual([]);
    expect(title.value).toEqual('My commit');
  });

  it('does not open the commit or amend form while locked, and disables Shelve', () => {
    act(() => {
      simulateUncommittedChangedFiles({value: [{path: 'file1.txt', status: 'M'}]});
    });
    lock(REASON);
    for (const testId of ['commit-as-button', 'amend-as-button', 'shelve-button']) {
      expect(screen.getByTestId(testId)).toHaveAttribute('aria-disabled', 'true');
    }
    hover(screen.getByTestId('amend-as-button'));
    expect(screen.getByRole('tooltip')).toHaveTextContent(REASON);

    fireEvent.click(screen.getByTestId('commit-as-button'));
    fireEvent.click(screen.getByTestId('amend-as-button'));
    expect(commitInfoIsOpen()).toBe(false);

    unlock();
    expect(screen.getByTestId('commit-as-button')).not.toHaveAttribute('aria-disabled');
    fireEvent.click(screen.getByTestId('commit-as-button'));
    expect(commitInfoIsOpen()).toBe(true);
    expect(readAtom(commitMode)).toEqual('commit');
  });

  it('shows the commit info view in amend mode, read-only, while locked', () => {
    act(() => {
      openCommitInfoSidebar();
      writeAtom(commitMode, 'commit');
    });
    lock(REASON);
    expect(readAtom(commitMode)).toEqual('amend');
    expect(screen.getByRole('radio', {name: 'Commit'})).toHaveAttribute('aria-disabled', 'true');
    expect(
      screen.getByTestId('commit-info-view').querySelectorAll('.hover-edit-button'),
    ).toHaveLength(0);

    unlock();
    expect(readAtom(commitMode)).toEqual('commit');
    expect(screen.getByRole('radio', {name: 'Commit'})).not.toHaveAttribute('aria-disabled');
  });

  it('does not open Download Commits while locked, from its button or its shortcut', () => {
    lock(REASON);
    const button = screen.getByTestId('download-commits-tooltip-button');
    expect(button).toHaveAttribute('aria-disabled', 'true');
    hover(button);
    expect(screen.getByRole('tooltip')).toHaveTextContent(REASON);

    fireEvent.click(button);
    act(() => {
      dispatchCommand('ToggleDownloadCommitsDropdown');
    });
    expect(screen.queryByTestId('download-commits-input')).not.toBeInTheDocument();

    // Unlocking under the pointer that hovered the locked opener does not open the dropdown.
    unlock();
    expect(screen.queryByTestId('download-commits-input')).not.toBeInTheDocument();
    hover(screen.getByTestId('download-commits-tooltip-button'));
    expect(screen.queryByTestId('download-commits-input')).not.toBeInTheDocument();
    fireEvent.click(screen.getByTestId('download-commits-tooltip-button'));
    expect(screen.getByTestId('download-commits-input')).toBeInTheDocument();
  });

  it('does not preview a hide or a rebase from the keyboard while locked', () => {
    act(() => {
      fireEvent.click(screen.getByText('Commit C'));
    });
    lock(REASON);
    act(() => {
      dispatchCommand('HideSelectedCommits');
      dispatchCommand('RebaseOntoCurrentStackBase');
    });
    expect(readAtom(operationBeingPreviewed)).toBeUndefined();
    expectNudged();
  });

  it('restores everything on unlock', async () => {
    lock(REASON);
    unlock();

    expect(gotoButton('c')).not.toHaveAttribute('aria-disabled');
    await CommitTreeListTestUtils.clickGoto('c');
    expect(getMessagesOfTypeSentToServer('runOperation')).toEqual([
      expect.objectContaining({
        type: 'runOperation',
        operation: expect.objectContaining({trackEventName: 'GotoOperation'}),
      }),
    ]);
  });
});

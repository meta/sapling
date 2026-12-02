/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import {act, fireEvent, render, screen, within} from '@testing-library/react';
import App from '../App';
import {writeAtom} from '../jotaiUtils';
import {operationLockAtom} from '../operationLock';
import {
  getMessagesOfTypeSentToServer,
  openCommitInfoSidebar,
  resetTestMessages,
  simulateCommits,
  simulateMessageFromServer,
  simulateRepoConnected,
  simulateUncommittedChangedFiles,
  TEST_COMMIT_HISTORY,
} from '../testUtils';
import {ConflictType} from '../types';

/*
 * These tests enumerate the controls ISL renders and the commit context menu's items, and check
 * that, while the embedding host locks operations, everything that can change the repository is
 * locked (`aria-disabled`, described by the reason). A new control or menu item that changes the
 * repository fails here until it is lock-aware; one that is read-only is added to the lists below.
 * `runOperation`, which refuses every operation while locked, is the backstop.
 */

const REASON = 'The agent is working here';

function lock() {
  act(() => writeAtom(operationLockAtom, {reason: REASON}));
}

function unlock() {
  act(() => writeAtom(operationLockAtom, null));
}

/**
 * Controls that stay enabled while locked, because using them does not change the repository:
 * they select, scroll, view, filter, open read-only views, or edit local state (a draft title, a
 * file selection, a preference).
 */
const READ_ONLY_CONTROLS = new Set([
  // top bar
  'cwd-dropdown-button',
  'shelved-changes-button', // lists and views shelves; Unshelve and Delete are disabled inside
  'bulk-actions-button', // has Select All; its mutating actions are disabled inside
  'filter-commits-button',
  'focus-mode-toggle',
  'bug-button',
  'settings-gear-button',
  'refresh-button',
  'select:pull,arc pull', // which pull the (disabled) Pull button runs
  // commit tree
  'open-commit-info-button',
  'Load more commits',
  // uncommitted changes and the commit info view
  'changed-file-display-type-picker',
  'deselect-all-button',
  'Select All', // selects files to commit
  'file-selection-checkbox',
  'file-open-diff-button',
  'file-actions button codicon-diff',
  'quick-commit-title', // a draft title; the Commit buttons are disabled
  'open-comparison-view-button-Uncommitted',
  'open-comparison-view-button-Head',
  'open-comparison-view-button-Commit',
  'Open All Files',
  'radio: Amend', // Amend mode: the head commit's details
  'checkbox: Submit as Draft', // a preference for the (disabled) submit buttons
  // merge conflicts
  'checkbox: Auto-run Merge Drivers', // a preference for the (disabled) Continue
  'checkbox: Keep Rebased Commits on Abort', // a preference for the (disabled) Abort
  'Configure External Merge Tool', // opens its documentation
  // dropdowns
  'select-all-button',
  'commit-tree-search-filter',
]);

/** Commit context menu items that stay enabled while locked: they copy, browse or compare. */
const READ_ONLY_MENU_ITEMS = new Set([
  'Copy Commit Hash "…"',
  'Copy Diff Number "…"',
  'Browse Repo At This Commit',
  'View Changes in Commit',
  'View Changes Across Selected Commits',
  'Compare with …',
]);

function controlName(element: HTMLElement): string {
  const own = element.dataset.testid;
  if (own) {
    return own;
  }
  const label = element.closest('label')?.textContent?.trim();
  if (element instanceof HTMLInputElement && label) {
    return `${element.type}: ${label}`;
  }
  if (element instanceof HTMLSelectElement) {
    return `select:${[...element.options].map(option => option.value).join(',')}`;
  }
  const text = element.textContent?.trim();
  if (text) {
    return text.replace(/"[^"]*"/g, '"…"');
  }
  const context =
    (element.parentElement?.closest('[data-testid]') as HTMLElement | null)?.dataset.testid ?? '';
  const type = element.getAttribute('type');
  const icon = element.querySelector('.codicon')?.className.match(/codicon-[\w-]+/)?.[0] ?? '';
  return [context, `${element.tagName.toLowerCase()}${type ? `[${type}]` : ''}`, icon]
    .filter(Boolean)
    .join(' ');
}

function isDisabled(element: HTMLElement): boolean {
  return (
    (element as HTMLButtonElement).disabled === true ||
    element.getAttribute('aria-disabled') === 'true' ||
    element.closest('fieldset:disabled') != null
  );
}

function enabledControls(root: ParentNode = document): Array<string> {
  const controls = [
    ...root.querySelectorAll<HTMLElement>('button, [role=button], input, textarea, select'),
  ];
  return [...new Set(controls.filter(c => !isDisabled(c)).map(controlName))].sort();
}

/**
 * The buttons that are not read-only and are not locked the accessible way: `aria-disabled`, and
 * not natively disabled, so they stay focusable and a click can nudge the lock banner.
 */
function notAriaDisabled(root: ParentNode = document): Array<string> {
  const controls = [...root.querySelectorAll<HTMLElement>('button, [role=button], select')];
  const names = controls
    .filter(c => !READ_ONLY_CONTROLS.has(controlName(c)))
    .filter(c => c.getAttribute('aria-disabled') !== 'true' || (c as HTMLButtonElement).disabled)
    .map(controlName);
  return [...new Set(names)].sort();
}

function notReadOnly(names: Array<string>, readOnly: Set<string>): Array<string> {
  return names.filter(name => !readOnly.has(name));
}

describe('operation lock coverage', () => {
  beforeEach(() => {
    resetTestMessages();
    render(<App />);
    act(() => {
      simulateRepoConnected();
      openCommitInfoSidebar();
      simulateCommits({value: TEST_COMMIT_HISTORY});
      simulateUncommittedChangedFiles({
        value: [
          {path: 'file1.txt', status: 'M'},
          {path: 'file2.txt', status: 'A'},
          {path: 'file3.txt', status: 'R'},
          {path: 'file4.txt', status: '?'},
          {path: 'file5.txt', status: '!'},
        ],
      });
    });
  });

  afterEach(() => {
    unlock();
  });

  it('leaves only read-only controls enabled while locked', () => {
    lock();
    expect(notReadOnly(enabledControls(), READ_ONLY_CONTROLS)).toEqual([]);
  });

  it('marks every locked control aria-disabled, focusable, not natively disabled', () => {
    lock();
    expect(notAriaDisabled()).toEqual([]);
  });

  it('puts aria-disabled on the locked control itself, never on a wrapper', () => {
    lock();
    const wrappers = [...document.querySelectorAll<HTMLElement>('[aria-disabled=true]')].filter(
      el => !el.matches('button, input, select, textarea, .context-menu-item'),
    );
    expect(wrappers.map(el => el.outerHTML.slice(0, 120))).toEqual([]);
  });

  it('describes every locked control with the reason, for screen readers on focus', () => {
    lock();
    const locked = [
      ...document.querySelectorAll<HTMLElement>('[aria-disabled=true]:is(button, input, select)'),
    ];
    expect(locked.length).toBeGreaterThan(20);
    // The accessible description is the text of the elements `aria-describedby` names.
    const description = (control: HTMLElement) =>
      (control.getAttribute('aria-describedby') ?? '')
        .split(/\s+/)
        .map(id => document.getElementById(id)?.textContent ?? '')
        .join(' ')
        .trim();
    const undescribed = locked.filter(control => description(control) !== REASON);
    expect([...new Set(undescribed.map(controlName))].sort()).toEqual([]);
  });

  it('leaves only read-only controls enabled in merge conflicts while locked', () => {
    act(() => {
      simulateMessageFromServer({
        type: 'subscriptionResult',
        kind: 'mergeConflicts',
        subscriptionID: getMessagesOfTypeSentToServer('subscribe').find(
          m => m.kind === 'mergeConflicts',
        )!.subscriptionID,
        data: {
          state: 'loaded',
          command: 'rebase',
          toContinue: 'rebase --continue',
          toAbort: 'rebase --abort',
          files: [
            {path: 'src/file2.js', status: 'U', conflictType: ConflictType.BothChanged},
            {path: 'src/file3.js', status: 'Resolved', conflictType: ConflictType.BothChanged},
          ],
          fetchStartTimestamp: 1,
          fetchCompletedTimestamp: 2,
        },
      });
    });
    expect(screen.getAllByText('file2.js', {exact: false}).length).toBeGreaterThan(0);
    lock();
    expect(notReadOnly(enabledControls(), READ_ONLY_CONTROLS)).toEqual([]);
    expect(notAriaDisabled()).toEqual([]);
  });

  it.each(['bulk-actions-button', 'shelved-changes-button', 'filter-commits-button'])(
    'leaves only read-only controls enabled in the %s dropdown while locked',
    testid => {
      lock();
      act(() => {
        fireEvent.click(screen.getByTestId(testid));
      });
      const dropdown = document.querySelector('.tooltip') as HTMLElement;
      expect(dropdown).not.toBeNull();
      expect(notReadOnly(enabledControls(dropdown), READ_ONLY_CONTROLS)).toEqual([]);
      expect(notAriaDisabled(dropdown)).toEqual([]);
    },
  );

  it.each(TEST_COMMIT_HISTORY.map(commit => [commit.title, commit.hash]))(
    "disables every commit context menu item that changes the repository for '%s'",
    (_title, hash) => {
      lock();
      act(() => {
        fireEvent.contextMenu(
          within(screen.getByTestId(`commit-${hash}`)).getByTestId('draggable-commit'),
        );
      });
      const menu = screen.getByTestId('context-menu-container');
      const enabled = [...menu.querySelectorAll<HTMLElement>('.context-menu-item')]
        .filter(item => !isDisabled(item))
        .map(item => (item.textContent ?? '').trim().replace(/"[^"]*"/g, '"…"'))
        .map(label => label.replace(/^Compare with .*/, 'Compare with …'));
      expect(notReadOnly(enabled, READ_ONLY_MENU_ITEMS)).toEqual([]);
      act(() => {
        fireEvent.keyDown(document.body, {key: 'Escape'});
      });
    },
  );
});

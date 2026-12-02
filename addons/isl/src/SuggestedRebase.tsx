/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {Operation} from './operations/Operation';
import type {CommitInfo, ExactRevset, Hash, OptimisticRevset, SucceedableRevset} from './types';

import {Button} from 'isl-components/Button';
import {Icon} from 'isl-components/Icon';
import {Kbd} from 'isl-components/Kbd';
import {Subtle} from 'isl-components/Subtle';
import {atom} from 'jotai';
import React from 'react';
import {useContextMenu} from 'shared/ContextMenu';
import {allCommands} from './ISLShortcuts';
import './SuggestedRebase.css';
import {tracker} from './analytics';
import {findPublicBaseAncestor} from './getCommitTree';
import {T} from './i18n';
import {atomFamilyWeak, readAtom} from './jotaiUtils';
import {OperationLockTooltip} from './operationLock';
import {BulkRebaseOperation} from './operations/BulkRebaseOperation';
import {RebaseAllDraftCommitsOperation} from './operations/RebaseAllDraftCommitsOperation';
import {RebaseOperation} from './operations/RebaseOperation';
import {useRunOperation} from './operationsState';
import {dagWithPreviews} from './previews';
import {RelativeDate} from './relativeDate';
import {commitsShownRange, latestDag} from './serverAPIState';
import {succeedableRevset} from './types';

/**
 * Whether a given stack (from its base hash) is eligible for currently suggested rebase.
 * Determined by if the stack is old enough and worth rebasing (i.e. not obsolete or closed)
 */
export const showSuggestedRebaseForStack = atomFamilyWeak((hash: Hash) =>
  atom(get => {
    const dag = get(dagWithPreviews);
    const commit = dag.get(hash);
    if (commit == null) {
      return false;
    }
    const parentHash = commit.parents.at(0);
    const stackBase = dag.get(parentHash);
    if (stackBase == null) {
      return false;
    }

    // If the public base is already on a remote bookmark or a stable commit, don't suggest rebasing it.
    if (
      stackBase.remoteBookmarks.length > 0 ||
      stackBase.bookmarks.length > 0 ||
      (stackBase.stableCommitMetadata?.length ?? 0) > 0
    ) {
      return false;
    }

    // If all commits are obsoleted, do not suggest rebasing (but should suggest cleanup).
    const stack = dag.descendants(hash);
    if (stack.size === dag.obsolete(stack).size) {
      return false;
    }

    return true;
  }),
);

export const suggestedRebaseDestinations = atom(get => {
  const dag = get(latestDag);
  const publicBase = findPublicBaseAncestor(get(dagWithPreviews));
  const destinations: Array<[CommitInfo, React.ReactNode]> = dag
    .getBatch(dag.public_().toArray())
    .filter(
      commit => commit.remoteBookmarks.length > 0 || (commit.stableCommitMetadata?.length ?? 0) > 0,
    )
    .map((commit): [CommitInfo, string] => [
      commit,
      [
        ...commit.remoteBookmarks,
        ...(commit.stableCommitMetadata?.map(s => s.value) ?? []),
        ...commit.bookmarks,
      ].join(', '),
    ])
    .filter(([_commit, label]) => label.length > 0);
  if (publicBase) {
    const [modifiers, keycode] = allCommands.RebaseOntoCurrentStackBase;
    const publicBaseLabel = (
      <T
        replace={{
          $shortcut: (
            <Kbd modifiers={Array.isArray(modifiers) ? modifiers : [modifiers]} keycode={keycode} />
          ),
        }}>
        Current Stack Base ($shortcut)
      </T>
    );
    const existing = destinations.find(dest => dest[0].hash === publicBase.hash);
    if (existing != null) {
      existing[1] = (
        <>
          {publicBaseLabel}, {existing[1]}
        </>
      );
    } else {
      destinations.push([publicBase, publicBaseLabel]);
    }
  }
  const dotCommit = dag.resolve('.');
  if (dotCommit) {
    const dotLabel = (
      <>
        <T>Current Commit</T>
        {': '}
        {dotCommit.title}
        {dotCommit.diffId != null && ` (${dotCommit.diffId})`}
      </>
    );
    const existing = destinations.find(dest => dest[0].hash === dotCommit.hash);
    if (existing != null) {
      existing[1] = (
        <>
          {dotLabel}, {existing[1]}
        </>
      );
    } else {
      destinations.push([dotCommit, dotLabel]);
    }
  }
  destinations.sort((a, b) => b[0].date.valueOf() - a[0].date.valueOf());

  return destinations;
});

export function SuggestedRebaseButton({
  source,
  sources,
  afterRun,
}:
  | {
      source: SucceedableRevset | ExactRevset | OptimisticRevset;
      sources?: undefined;
      afterRun?: () => unknown;
    }
  | {
      source?: undefined;
      sources: Array<SucceedableRevset>;
      afterRun?: () => unknown;
    }
  | {
      source?: undefined;
      sources?: undefined;
      afterRun?: () => unknown;
    }) {
  const runOperation = useRunOperation();
  const isBulk = source == null;
  const isAllDraftCommits = sources == null && source == null;
  const showContextMenu = useContextMenu(() => {
    const destinations = readAtom(suggestedRebaseDestinations);
    return (
      destinations?.map(([dest, label]) => {
        return {
          label: (
            <span className="suggested-rebase-context-menu-option">
              <span>{label}</span>
              <Subtle>
                <RelativeDate date={dest.date} />
              </Subtle>
            </span>
          ),
          onClick: () => {
            runOperation(getSuggestedRebaseOperation(dest, source ?? sources));
            afterRun?.();
          },
        };
      }) ?? []
    );
  });
  return (
    <OperationLockTooltip>
      <Button icon={!isBulk} onClick={showContextMenu}>
        <Icon icon="git-pull-request" slot="start" />
        {isAllDraftCommits ? (
          <T>Rebase all onto&hellip;</T>
        ) : isBulk ? (
          <T>Rebase selected commits onto...</T>
        ) : (
          <T>Rebase onto&hellip;</T>
        )}
      </Button>
    </OperationLockTooltip>
  );
}

/**
 * Returns an operation that will rebase the given source onto the given destination.
 * If source is undefined, rebase all draft commits.
 * If source is an Array of revsets, bulk rebase those commits.
 * If source is a single revset, rebase that commit.
 */
export function getSuggestedRebaseOperation(
  dest: CommitInfo,
  source: SucceedableRevset | ExactRevset | OptimisticRevset | Array<SucceedableRevset> | undefined,
): Operation {
  const destination = dest.remoteBookmarks?.[0] ?? dest.hash;
  const isBulk = source != null && Array.isArray(source);
  tracker.track('ClickSuggestedRebase', {
    extras: {destination, isBulk, locations: dest.stableCommitMetadata?.map(s => s.value)},
  });

  const operation =
    source == null
      ? new RebaseAllDraftCommitsOperation(
          readAtom(commitsShownRange),
          succeedableRevset(destination),
        )
      : Array.isArray(source)
        ? new BulkRebaseOperation(source, succeedableRevset(destination))
        : new RebaseOperation(source, succeedableRevset(destination));

  return operation;
}

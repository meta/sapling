/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {ContextMenuItem} from 'shared/ContextMenu';
import type {InternalTypes} from './InternalTypes';
import type {CommitInfo} from './types';

import {Button} from 'isl-components/Button';
import {Column} from 'isl-components/Flex';
import {Icon} from 'isl-components/Icon';
import {Tag} from 'isl-components/Tag';
import {TextField} from 'isl-components/TextField';
import {Tooltip} from 'isl-components/Tooltip';
import {useAtomValue} from 'jotai';
import {useState} from 'react';
import {cn} from 'shared/cn';
import {useContextMenu} from 'shared/ContextMenu';
import {tracker} from './analytics';
import css from './Bookmark.module.css';
import {
  bookmarksDataStorage,
  recommendedBookmarksAtom,
  REMOTE_MASTER_BOOKMARK,
} from './BookmarksData';
import {Row} from './ComponentUtils';
import {hiddenMasterFeatureAvailableAtom, shouldHideMasterAtom} from './HiddenMasterData';
import {T, t} from './i18n';
import {Internal} from './Internal';
import {lockedContextMenuItem, OperationLockTooltip, useOperationLockReason} from './operationLock';
import {BookmarkCreateOperation} from './operations/BookmarkCreateOperation';
import {BookmarkDeleteOperation} from './operations/BookmarkDeleteOperation';
import {useRunOperation} from './operationsState';
import {latestSuccessorUnlessExplicitlyObsolete} from './successionUtils';
import {showModal} from './useModal';

export type BookmarkKind = 'remote' | 'local' | 'stable';

function useShouldShowBookmark(): (bookmarkValue: string) => boolean {
  const bookmarksData = useAtomValue(bookmarksDataStorage);
  const shouldHideMaster = useAtomValue(shouldHideMasterAtom);
  const hiddenMasterFeatureAvailable = useAtomValue(hiddenMasterFeatureAvailableAtom);
  return (bookmarkValue: string): boolean => {
    if (bookmarkValue === REMOTE_MASTER_BOOKMARK && hiddenMasterFeatureAvailable) {
      const visibility = bookmarksData.masterBookmarkVisibility;
      if (visibility === 'show') {
        return true;
      }
      if (visibility === 'hide') {
        return false;
      }
      // visibility === 'auto' or undefined - use sitevar config
      return !shouldHideMaster;
    }
    return !bookmarksData.hiddenRemoteBookmarks.includes(bookmarkValue);
  };
}

const logged = new Set<string>();
function logExposureOncePerSession(location: string) {
  if (logged.has(location)) {
    return;
  }
  tracker.track('SawStableLocation', {extras: {location}});
  logged.add(location);
}

export function getBookmarkAddons(
  name: string,
  showRecommendedIcon: boolean,
  showWarningOnMaster: boolean,
  tooltipOverride?: string,
): {icon: string | undefined; tooltip: React.ReactNode | undefined} {
  if (showRecommendedIcon) {
    return {icon: 'star-full', tooltip: tooltipOverride ?? Internal.RecommendedBookmarkInfo?.()};
  }
  if (showWarningOnMaster && name === REMOTE_MASTER_BOOKMARK) {
    return {icon: 'warning', tooltip: tooltipOverride ?? Internal.MasterBookmarkInfo?.()};
  }
  return {icon: undefined, tooltip: tooltipOverride};
}

export function Bookmark({
  children,
  kind,
  fullLength,
  tooltip,
  icon,
}: {
  children: string;
  kind: BookmarkKind;
  fullLength?: boolean;
  tooltip?: string | React.ReactNode;
  icon?: string;
}) {
  const bookmark = children;
  const contextMenu = useContextMenu(makeBookmarkContextMenuOptions);
  const runOperation = useRunOperation();
  const lockReason = useOperationLockReason();

  function makeBookmarkContextMenuOptions() {
    const items: Array<ContextMenuItem> = [];
    if (kind === 'local') {
      items.push(
        lockedContextMenuItem(
          {
            label: <T replace={{$book: bookmark}}>Delete Bookmark "$book"</T>,
            onClick: () => {
              runOperation(new BookmarkDeleteOperation(bookmark));
            },
          },
          lockReason,
        ),
      );
    }
    return items;
  }

  if (kind === 'stable') {
    logExposureOncePerSession(bookmark);
  }

  const inner = (
    <Tag
      onContextMenu={contextMenu}
      className={cn(
        kind === 'stable' && css.stable,
        css.bookmarkTag,
        fullLength === true && css.fullLength,
      )}>
      {icon && <Icon icon={icon} size="XS" style={{display: 'flex', height: '12px'}} />}
      {bookmark}
    </Tag>
  );
  return tooltip ? <Tooltip title={tooltip}>{inner}</Tooltip> : inner;
}

export function AllBookmarksTruncated({
  stable,
  remote,
  local,
  fullRepoBranch,
}: {
  stable: ReadonlyArray<string | {value: string; description: string; isRecommended?: boolean}>;
  remote: ReadonlyArray<string>;
  local: ReadonlyArray<string>;
  fullRepoBranch?: InternalTypes['FullRepoBranch'] | undefined;
}) {
  const recommendedBookmarks = useAtomValue(recommendedBookmarksAtom);
  const showWarningOnMaster = Internal.shouldCheckRebase?.() ?? false;
  const shouldShowBookmark = useShouldShowBookmark();

  const FullRepoBranchBookmark = Internal.FullRepoBranchBookmark;
  const compareFullRepoBranch = Internal.compareFullRepoBranch;

  const finalBookmarks = (
    [
      ['local', local],
      ['remote', remote],
      ['stable', stable],
    ] as const
  )
    .map(([kind, bookmarks]) =>
      bookmarks
        .filter(bookmark =>
          shouldShowBookmark(typeof bookmark === 'string' ? bookmark : bookmark.value),
        )
        .filter(bookmark =>
          compareFullRepoBranch ? compareFullRepoBranch(fullRepoBranch, bookmark) : true,
        )
        .map(bookmark => {
          const value = typeof bookmark === 'string' ? bookmark : bookmark.value;
          const isRecommended =
            recommendedBookmarks.has(value) ||
            (typeof bookmark === 'object' && bookmark.isRecommended === true);
          const tooltipOverride = typeof bookmark === 'string' ? undefined : bookmark.description;
          const {icon, tooltip} = getBookmarkAddons(
            value,
            isRecommended,
            showWarningOnMaster,
            tooltipOverride,
          );

          return {value, kind, tooltip, icon};
        }),
    )
    .flat();
  const NUM_TO_SHOW = fullRepoBranch == null ? 3 : 2;
  const shownBookmarks = finalBookmarks.slice(0, NUM_TO_SHOW);
  const hiddenBookmarks = finalBookmarks.slice(NUM_TO_SHOW);
  const numTruncated = hiddenBookmarks.length;

  return (
    <>
      {fullRepoBranch && FullRepoBranchBookmark && (
        <FullRepoBranchBookmark branch={fullRepoBranch} />
      )}
      {shownBookmarks.map(({value, kind, tooltip, icon}) => (
        <Bookmark key={value} kind={kind} tooltip={tooltip} icon={icon}>
          {value}
        </Bookmark>
      ))}
      {numTruncated > 0 && (
        <Tooltip
          component={() => (
            <Column alignStart>
              {hiddenBookmarks.map(({value, kind, tooltip, icon}) => (
                <Bookmark key={value} kind={kind} tooltip={tooltip} icon={icon} fullLength>
                  {value}
                </Bookmark>
              ))}
            </Column>
          )}>
          <Tag>
            <T replace={{$n: numTruncated}}>+$n more</T>
          </Tag>
        </Tooltip>
      )}
    </>
  );
}

export function Bookmarks({
  bookmarks,
  kind,
}: {
  bookmarks: ReadonlyArray<string | {value: string; description: string}>;
  kind: BookmarkKind;
}) {
  const shouldShowBookmark = useShouldShowBookmark();

  return (
    <>
      {bookmarks
        .filter(bookmark =>
          shouldShowBookmark(typeof bookmark === 'string' ? bookmark : bookmark.value),
        )
        .map(bookmark => {
          const value = typeof bookmark === 'string' ? bookmark : bookmark.value;
          const tooltip = typeof bookmark === 'string' ? undefined : bookmark.description;
          return (
            <Bookmark key={value} kind={kind} tooltip={tooltip}>
              {value}
            </Bookmark>
          );
        })}
    </>
  );
}

export async function createBookmarkAtCommit(commit: CommitInfo) {
  await showModal({
    type: 'custom',
    title: <T>Create Bookmark</T>,
    component: ({returnResultAndDismiss}: {returnResultAndDismiss: (data?: undefined) => void}) => (
      <CreateBookmarkAtCommitModal commit={commit} dismiss={returnResultAndDismiss} />
    ),
  });
}

function CreateBookmarkAtCommitModal({commit, dismiss}: {commit: CommitInfo; dismiss: () => void}) {
  const runOperation = useRunOperation();
  const [bookmark, setBookmark] = useState('');
  return (
    <>
      <TextField
        autoFocus
        value={bookmark}
        onChange={e => setBookmark(e.currentTarget.value)}
        aria-label={t('Bookmark Name')}
      />
      <Row className={css.modalButtonBar}>
        <Button
          onClick={() => {
            dismiss();
          }}>
          <T>Cancel</T>
        </Button>
        <OperationLockTooltip>
          <Button
            primary
            onClick={() => {
              runOperation(
                new BookmarkCreateOperation(
                  latestSuccessorUnlessExplicitlyObsolete(commit),
                  bookmark,
                ),
              );
              dismiss();
            }}
            disabled={bookmark.trim().length === 0}>
            <T>Create</T>
          </Button>
        </OperationLockTooltip>
      </Row>
    </>
  );
}

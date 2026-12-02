/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {ReactNode} from 'react';
import type {Comparison} from 'shared/Comparison';
import type {Place, UIChangedFile, VisualChangedFileStatus} from './UncommittedChanges';
import type {UseUncommittedSelection} from './partialSelection';
import type {ChangedFileStatus, GeneratedStatus} from './types';

import {Button} from 'isl-components/Button';
import {Checkbox} from 'isl-components/Checkbox';
import {Icon} from 'isl-components/Icon';
import {isMac} from 'isl-components/OperatingSystem';
import {Subtle} from 'isl-components/Subtle';
import {Tooltip} from 'isl-components/Tooltip';
import {useAtomValue} from 'jotai';
import React, {useCallback} from 'react';
import {ComparisonType, labelForComparison, revsetForComparison} from 'shared/Comparison';
import {useContextMenu} from 'shared/ContextMenu';
import {basename, notEmpty} from 'shared/utils';
import {copyUrlForFile, supportsBrowseUrlForHash} from './BrowseRepo';
import {type ChangedFilesDisplayType} from './ChangedFileDisplayTypePicker';
import {showComparison} from './ComparisonView/atoms';
import {generatedStatusDescription, generatedStatusToLabel} from './GeneratedFile';
import {PartialFileSelectionWithMode} from './PartialFileSelection';
import {confirmSuggestedEditsForFiles} from './SuggestedEdits';
import {SuspenseBoundary} from './SuspenseBoundary';
import {holdingAltAtom, holdingCtrlAtom} from './atoms/keyboardAtoms';
import {externalMergeToolAtom} from './externalMergeTool';
import {T, t} from './i18n';
import {configBackedAtom, readAtom} from './jotaiUtils';
import {CONFLICT_SIDE_LABELS} from './mergeConflicts/consts';
import {OperationLockTooltip} from './operationLock';
import {AddOperation} from './operations/AddOperation';
import {ForgetOperation} from './operations/ForgetOperation';
import {PurgeOperation} from './operations/PurgeOperation';
import {ResolveInExternalMergeToolOperation} from './operations/ResolveInExternalMergeToolOperation';
import {ResolveOperation, ResolveTool} from './operations/ResolveOperation';
import {RevertOperation} from './operations/RevertOperation';
import {RmOperation} from './operations/RmOperation';
import {useRunOperation} from './operationsState';
import {useUncommittedSelection} from './partialSelection';
import platform from './platform';
import {optimisticMergeConflicts} from './previews';
import {copyAndShowToast} from './toast';
import {ChangedFileMode, ConflictType, succeedableRevset} from './types';
import {showConfirmation} from './useModal';
import {usePromise} from './usePromise';

/**
 * Is the alt key currently held down, used to show full file paths.
 * On windows, this actually uses the ctrl key instead to avoid conflicting with OS focus behaviors.
 */
const holdingModifiedKeyAtom = isMac ? holdingAltAtom : holdingCtrlAtom;

const revertableStatues = new Set(['M', 'R', '!']);
const conflictStatuses = new Set<ChangedFileStatus>(['U', 'Resolved']);

/**
 * When enabled, clicking a file name opens the diff view instead of the file,
 * and the inline action button swaps to open the file (VS Code / git-like).
 * Default off, matching existing ISL behavior.
 */
export const clickToOpenDiffViewAtom = configBackedAtom<boolean>(
  'isl.click-to-open-diff-view',
  false,
);

function openDiffView(path: string, comparison: Comparison) {
  if (platform.openDiff != null) {
    platform.openDiff(path, comparison);
  } else {
    showComparison(comparison, path);
  }
}

/**
 * Shared handlers for opening a changed file or its diff view, used by both the
 * file name and the inline action buttons.
 *
 * `openFileOrDiff` is what a file-name click runs: it opens the diff view only
 * when the `isl.click-to-open-diff-view` setting is on. Conflict statuses ('U',
 * 'Resolved') and submodules never open the diff view — it doesn't work for them
 * — so they always fall back to opening the file regardless of the setting.
 * `openFile` additionally routes an unresolved conflict to the configured
 * external merge tool.
 */
function useOpenFileOrDiff(file: UIChangedFile, comparison?: Comparison) {
  const runOperation = useRunOperation();
  const externalMergeTool = useAtomValue(externalMergeToolAtom);
  const clickToOpenDiff = useAtomValue(clickToOpenDiffViewAtom);

  const openFile = useCallback(() => {
    if (file.mode === ChangedFileMode.Submodule) {
      return;
    }
    if (file.visualStatus === 'U' && externalMergeTool != null) {
      runOperation(new ResolveInExternalMergeToolOperation(externalMergeTool, file.path));
      return;
    }
    platform.openFile(file.path);
  }, [file.mode, file.path, file.visualStatus, externalMergeTool, runOperation]);

  const openDiff = useCallback(() => {
    if (comparison != null) {
      openDiffView(file.path, comparison);
    }
  }, [comparison, file.path]);

  const openFileOrDiff = useCallback(() => {
    if (
      clickToOpenDiff &&
      comparison != null &&
      file.mode !== ChangedFileMode.Submodule &&
      !conflictStatuses.has(file.status)
    ) {
      openDiff();
    } else {
      openFile();
    }
  }, [clickToOpenDiff, comparison, file.mode, file.status, openDiff, openFile]);

  return {openFile, openDiff, openFileOrDiff, clickToOpenDiff};
}

export function File({
  file,
  displayType,
  comparison,
  selection,
  place,
  generatedStatus,
}: {
  file: UIChangedFile;
  displayType: ChangedFilesDisplayType;
  comparison?: Comparison;
  selection?: UseUncommittedSelection;
  place?: Place;
  generatedStatus?: GeneratedStatus;
}) {
  const clipboardCopy = (text: string) => copyAndShowToast(text);

  // Renamed files are files which have a copy field, where that path was also removed.

  // Visually show renamed files as if they were modified, even though sl treats them as added.
  const [statusName, icon] = nameAndIconForFileStatus[file.visualStatus];

  const generated = generatedStatusToLabel(generatedStatus);

  const contextMenu = useContextMenu(() => {
    const options = [
      {label: t('Copy File Path'), onClick: () => clipboardCopy(file.path)},
      {label: t('Copy Filename'), onClick: () => clipboardCopy(basename(file.path))},
      {label: t('Open File'), onClick: () => platform.openFile(file.path)},
    ];

    if (isMarkdownPreviewablePath(file.path) && platform.openPreview != null) {
      options.push({
        label: t('Open Preview'),
        onClick: () => platform.openPreview?.(file.path),
      });
    }

    if (platform.openContainingFolder != null) {
      options.push({
        label: t('Open Containing Folder'),
        onClick: () => platform.openContainingFolder?.(file.path),
      });
    }
    if (platform.revealInFileExplorer != null) {
      options.push({
        label: t(isMac ? 'Reveal in Finder' : 'Reveal in File Explorer'),
        onClick: () => platform.revealInFileExplorer?.(file.path),
      });
    }
    if (platform.revealInExplorerView != null) {
      options.push({
        label: t('Reveal in Explorer View'),
        onClick: () => platform.revealInExplorerView?.(file.path),
      });
    }
    if (comparison != null) {
      options.push({
        label: t('Open Diff View ($comparison)', {
          replace: {$comparison: labelForComparison(comparison)},
        }),
        onClick: () => {
          openDiffView(file.path, comparison);
        },
      });
    }

    if (comparison != null && readAtom(supportsBrowseUrlForHash)) {
      options.push({
        label: t('Copy file URL'),
        onClick: () => {
          copyUrlForFile(file.path, comparison);
        },
      });
    }
    return options;
  });

  // Hold "alt" key to show full file paths instead of short form.
  // This is a quick way to see where a file comes from without
  // needing to go through the menu to change the rendering type.
  const isHoldingAlt = useAtomValue(holdingModifiedKeyAtom);

  const tooltip = [file.tooltip, generatedStatusDescription(generatedStatus)]
    .filter(notEmpty)
    .join('\n\n');

  const {openFileOrDiff} = useOpenFileOrDiff(file, comparison);

  return (
    <>
      <div
        className={`changed-file file-${statusName} file-${generated}`}
        data-testid={`changed-file-${file.path}`}
        onContextMenu={contextMenu}
        key={file.path}
        tabIndex={0}
        onKeyUp={e => {
          if (e.key === 'Enter') {
            openFileOrDiff();
          }
        }}>
        <FileSelectionCheckbox file={file} selection={selection} />
        <span className="changed-file-path" onClick={openFileOrDiff}>
          <Icon icon={icon} />
          <Tooltip title={tooltip} delayMs={2_000} placement="right">
            <span
              className="changed-file-path-text"
              onCopy={e => {
                const selection = document.getSelection();
                if (selection) {
                  // we inserted LTR markers, remove them again on copy
                  e.clipboardData.setData(
                    'text/plain',
                    selection.toString().replace(/\u200E/g, ''),
                  );
                  e.preventDefault();
                }
              }}>
              {escapeForRTL(
                displayType === 'tree'
                  ? file.path.slice(file.path.lastIndexOf('/') + 1)
                  : // Holding alt takes precedence over fish/short styles, but not tree.
                    displayType === 'fullPaths' || isHoldingAlt
                    ? file.path
                    : displayType === 'fish'
                      ? file.path
                          .split('/')
                          .map((a, i, arr) => (i === arr.length - 1 ? a : a[0]))
                          .join('/')
                      : file.label,
              )}
            </span>
          </Tooltip>
        </span>
        {comparison != null && <FileActions file={file} comparison={comparison} place={place} />}
      </div>
      {place === 'main' &&
        selection?.isExpanded(file.path) &&
        file.mode !== ChangedFileMode.Submodule && <MaybePartialSelection file={file} />}
    </>
  );
}

function FileActions({
  comparison,
  file,
  place,
}: {
  comparison: Comparison;
  file: UIChangedFile;
  place?: Place;
}) {
  const runOperation = useRunOperation();
  const conflicts = useAtomValue(optimisticMergeConflicts);

  const conflictData = conflicts?.files?.find(f => f.path === file.path);
  const label = labelForConflictType(conflictData?.conflictType);
  let conflictLabel = null;
  if (label) {
    conflictLabel = <Subtle>{label}</Subtle>;
  }

  const {openFile, openDiff, clickToOpenDiff} = useOpenFileOrDiff(file, comparison);

  const actions: Array<React.ReactNode> = [];

  // The inline button is the counterpart to a file-name click: when the setting
  // is off, the name opens the file so this opens the diff view; when it's on,
  // the name opens the diff so this opens the file. Conflict statuses always
  // open the file on name-click, so they get no button either way.
  if (!conflictStatuses.has(file.status)) {
    actions.push(
      clickToOpenDiff ? (
        <Tooltip title={t('Open file')} key="open-file" delayMs={1000}>
          <Button
            className="file-show-on-hover"
            icon
            data-testid="file-open-file-button"
            onClick={openFile}>
            <Icon icon="go-to-file" />
          </Button>
        </Tooltip>
      ) : (
        <Tooltip title={t('Open diff view')} key="open-diff-view" delayMs={1000}>
          <Button
            className="file-show-on-hover"
            icon
            data-testid="file-open-diff-button"
            onClick={openDiff}>
            <Icon icon="request-changes" />
          </Button>
        </Tooltip>
      ),
    );
  }

  if (
    isMarkdownPreviewablePath(file.path) &&
    platform.openPreview != null &&
    file.mode !== ChangedFileMode.Submodule
  ) {
    actions.push(
      <Tooltip title={t('Open markdown preview')} key="open-preview" delayMs={1000}>
        <Button
          className="file-show-on-hover"
          icon
          data-testid="file-open-preview-button"
          onClick={() => platform.openPreview?.(file.path)}>
          <Icon icon="open-preview" />
        </Button>
      </Tooltip>,
    );
  }

  if (
    (revertableStatues.has(file.status) && comparison.type !== ComparisonType.Committed) ||
    // special case: reverting does actually work for added files in the head commit
    (comparison.type === ComparisonType.HeadChanges && file.status === 'A')
  ) {
    actions.push(
      <OperationLockTooltip
        title={
          comparison.type === ComparisonType.UncommittedChanges
            ? t('Revert back to last commit')
            : t('Revert changes made by this commit')
        }
        key="revert"
        delayMs={1000}>
        <Button
          className="file-show-on-hover"
          key={file.path}
          icon
          data-testid="file-revert-button"
          onClick={async () => {
            if (!(await confirmSuggestedEditsForFiles('revert', 'reject', [file.path]))) {
              return;
            }

            const ok = await showConfirmation({
              title: t('Revert File?'),
              message:
                comparison.type === ComparisonType.UncommittedChanges
                  ? t('Are you sure you want to revert $file?', {replace: {$file: file.path}})
                  : t(
                      'Are you sure you want to revert $file back to how it was just before the last commit? Uncommitted changes to this file will be lost.',
                      {replace: {$file: file.path}},
                    ),
              confirmLabel: t('Revert'),
            });
            if (!ok) {
              return;
            }
            runOperation(
              new RevertOperation(
                [file.path],
                comparison.type === ComparisonType.UncommittedChanges
                  ? undefined
                  : succeedableRevset(revsetForComparison(comparison)),
              ),
            );
          }}>
          <Icon icon="discard" />
        </Button>
      </OperationLockTooltip>,
    );
  }

  if (comparison.type === ComparisonType.UncommittedChanges) {
    if (file.status === 'A') {
      actions.push(
        <OperationLockTooltip
          title={t('Stop tracking this file, without removing from the filesystem')}
          key="forget"
          delayMs={1000}>
          <Button
            className="file-show-on-hover"
            key={file.path}
            icon
            onClick={() => {
              runOperation(new ForgetOperation(file.path));
            }}>
            <Icon icon="circle-slash" />
          </Button>
        </OperationLockTooltip>,
      );
    } else if (file.status === '?') {
      const removeHint =
        file.mode === ChangedFileMode.Submodule
          ? t(
              'Please manually remove the submodule and clean up properly to avoid leaving unwanted side effects.',
            )
          : t('Remove file');
      actions.push(
        <OperationLockTooltip title={t('Start tracking this file')} key="add" delayMs={1000}>
          <Button
            className="file-show-on-hover"
            key={file.path}
            icon
            onClick={() => runOperation(new AddOperation(file.path))}>
            <Icon icon="add" />
          </Button>
        </OperationLockTooltip>,
        <OperationLockTooltip title={removeHint} key="remove" delayMs={1000}>
          <Button
            className="file-show-on-hover"
            disabled={file.mode === ChangedFileMode.Submodule}
            key={file.path}
            icon
            data-testid="file-action-delete"
            onClick={async () => {
              const ok = await showConfirmation({
                title: t('Delete File?'),
                message: t('Are you sure you want to delete $file?', {
                  replace: {$file: file.path},
                }),
                confirmLabel: t('Delete'),
              });
              if (!ok) {
                return;
              }
              runOperation(new PurgeOperation([file.path]));
            }}>
            <Icon icon="trash" />
          </Button>
        </OperationLockTooltip>,
      );
    } else if (file.status === 'Resolved') {
      actions.push(
        <OperationLockTooltip title={t('Mark as unresolved')} key="unresolve-mark">
          <Button
            key={file.path}
            icon
            onClick={() => runOperation(new ResolveOperation(file.path, ResolveTool.unmark))}>
            <Icon icon="circle-slash" />
          </Button>
        </OperationLockTooltip>,
      );
    } else if (file.status === 'U') {
      actions.push(
        <OperationLockTooltip title={t('Mark as resolved')} key="resolve-mark">
          <Button
            className="file-show-on-hover"
            data-testid="file-action-resolve"
            key={file.path}
            icon
            onClick={() => runOperation(new ResolveOperation(file.path, ResolveTool.mark))}>
            <Icon icon="check" />
          </Button>
        </OperationLockTooltip>,
      );
      if (
        conflictData?.conflictType &&
        [ConflictType.DeletedInSource, ConflictType.DeletedInDest].includes(
          conflictData.conflictType,
        )
      ) {
        actions.push(
          <OperationLockTooltip title={t('Delete file')} key="resolve-delete">
            <Button
              className="file-show-on-hover"
              data-testid="file-action-resolve-delete"
              icon
              onClick={() => {
                runOperation(new RmOperation(file.path, /* force */ true));
                // then explicitly mark the file as resolved
                runOperation(new ResolveOperation(file.path, ResolveTool.mark));
              }}>
              <Icon icon="trash" />
            </Button>
          </OperationLockTooltip>,
        );
      } else {
        actions.push(
          <OperationLockTooltip
            title={t('Take $local', {
              replace: {$local: CONFLICT_SIDE_LABELS.local},
            })}
            key="resolve-local">
            <Button
              className="file-show-on-hover"
              key={file.path}
              icon
              onClick={() => runOperation(new ResolveOperation(file.path, ResolveTool.local))}>
              <Icon icon="fold-up" />
            </Button>
          </OperationLockTooltip>,
          <OperationLockTooltip
            title={t('Take $incoming', {
              replace: {$incoming: CONFLICT_SIDE_LABELS.incoming},
            })}
            key="resolve-other">
            <Button
              className="file-show-on-hover"
              key={file.path}
              icon
              onClick={() => runOperation(new ResolveOperation(file.path, ResolveTool.other))}>
              <Icon icon="fold-down" />
            </Button>
          </OperationLockTooltip>,
          <OperationLockTooltip
            title={t('Combine both $incoming and $local', {
              replace: {
                $local: CONFLICT_SIDE_LABELS.local,
                $incoming: CONFLICT_SIDE_LABELS.incoming,
              },
            })}
            key="resolve-both">
            <Button
              className="file-show-on-hover"
              key={file.path}
              icon
              onClick={() => runOperation(new ResolveOperation(file.path, ResolveTool.both))}>
              <Icon icon="fold" />
            </Button>
          </OperationLockTooltip>,
        );
      }
    }

    if (place === 'main' && conflicts == null && file.mode !== ChangedFileMode.Submodule) {
      actions.push(<PartialSelectionAction file={file} key="partial-selection" />);
    }
  }
  return (
    <div className="file-actions" data-testid="file-actions">
      {conflictLabel}
      {actions}
    </div>
  );
}

function labelForConflictType(type?: ConflictType) {
  switch (type) {
    case ConflictType.DeletedInSource:
      return t('(Deleted in $incoming)', {
        replace: {$incoming: CONFLICT_SIDE_LABELS.incoming},
      });

    case ConflictType.DeletedInDest:
      return t('(Deleted in $local)', {replace: {$local: CONFLICT_SIDE_LABELS.local}});
    default:
      return null;
  }
}

/**
 * We render file paths with CSS text-direction: rtl,
 * which allows the ellipsis overflow to appear on the left.
 * However, rtl can have weird effects, such as moving leading '.' to the end.
 * To fix this, it's enough to add a left-to-right marker at the start of the path
 */
function escapeForRTL(s: string): ReactNode {
  return '\u200E' + s + '\u200E';
}

function FileSelectionCheckbox({
  file,
  selection,
}: {
  file: UIChangedFile;
  selection?: UseUncommittedSelection;
}) {
  const checked = selection?.isFullyOrPartiallySelected(file.path) ?? false;
  return selection == null ? null : (
    <Checkbox
      aria-label={t('$label $file', {
        replace: {$label: checked ? 'unselect' : 'select', $file: file.path},
      })}
      checked={checked}
      indeterminate={selection.isPartiallySelected(file.path)}
      data-testid={'file-selection-checkbox'}
      onChange={checked => {
        if (checked) {
          if (file.renamedFrom != null) {
            // Selecting a renamed file also selects the original, so they are committed/amended together
            // the UI merges them visually anyway.
            selection.select(file.renamedFrom, file.path);
          } else {
            selection.select(file.path);
          }
        } else {
          if (file.renamedFrom != null) {
            selection.deselect(file.renamedFrom, file.path);
          } else {
            selection.deselect(file.path);
          }
        }
      }}
    />
  );
}

function PartialSelectionAction({file}: {file: UIChangedFile}) {
  const selection = useUncommittedSelection();

  const handleClick = () => {
    selection.toggleExpand(file.path);
  };

  return (
    <Tooltip
      component={() => (
        <div style={{maxWidth: '300px'}}>
          <div>
            <T>Toggle chunk selection</T>
          </div>
          <div>
            <Subtle>
              <T>
                Shows changed files in your commit and lets you select individual chunks or lines to
                include.
              </T>
            </Subtle>
          </div>
        </div>
      )}>
      <Button className="file-show-on-hover" icon onClick={handleClick}>
        <Icon icon="diff" />
      </Button>
    </Tooltip>
  );
}

// Left margin to "indented" by roughly a checkbox width.
const leftMarginStyle: React.CSSProperties = {marginLeft: 'calc(2.5 * var(--pad))'};

function MaybePartialSelection({file}: {file: UIChangedFile}) {
  const fallback = (
    <div style={leftMarginStyle}>
      <Icon icon="loading" />
    </div>
  );
  return (
    <SuspenseBoundary fallback={fallback}>
      <PartialSelectionPanel file={file} />
    </SuspenseBoundary>
  );
}

function PartialSelectionPanel({file}: {file: UIChangedFile}) {
  const path = file.path;
  const selection = useUncommittedSelection();
  const chunkSelect = usePromise(selection.getChunkSelect(path));

  return (
    <div style={leftMarginStyle}>
      <PartialFileSelectionWithMode
        chunkSelection={chunkSelect}
        setChunkSelection={state => selection.editChunkSelect(path, state)}
        mode="unified"
      />
    </div>
  );
}

/**
 * Whether a file path looks like markdown that VS Code can render in a
 * preview tab. Used to show an inline preview button in the file list.
 */
export function isMarkdownPreviewablePath(path: string): boolean {
  const lower = path.toLowerCase();
  return (
    lower.endsWith('.md') ||
    lower.endsWith('.markdown') ||
    lower.endsWith('.mdown') ||
    lower.endsWith('.mkd')
  );
}

/**
 * Map for changed files statuses into classNames (for color & styles) and icon names.
 */
const nameAndIconForFileStatus: Record<VisualChangedFileStatus, [string, string]> = {
  A: ['added', 'diff-added'],
  M: ['modified', 'diff-modified'],
  R: ['removed', 'diff-removed'],
  '?': ['ignored', 'question'],
  '!': ['missing', 'warning'],
  U: ['unresolved', 'diff-ignored'],
  Resolved: ['resolved', 'pass'],
  Renamed: ['modified', 'diff-renamed'],
  Copied: ['added', 'diff-added'],
};

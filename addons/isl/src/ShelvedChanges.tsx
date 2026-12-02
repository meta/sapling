/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import {Button} from 'isl-components/Button';
import {ErrorNotice} from 'isl-components/ErrorNotice';
import {Icon} from 'isl-components/Icon';
import {Kbd} from 'isl-components/Kbd';
import {KeyCode, Modifier} from 'isl-components/KeyboardShortcuts';
import {Subtle} from 'isl-components/Subtle';
import {Tooltip} from 'isl-components/Tooltip';
import {useAtom} from 'jotai';
import {useEffect} from 'react';
import type {Comparison} from 'shared/Comparison';
import {ComparisonType} from 'shared/Comparison';
import serverAPI from './ClientToServerAPI';
import {OpenComparisonViewButton} from './ComparisonView/OpenComparisonViewButton';
import {FlexSpacer, Row} from './ComponentUtils';
import {DropdownFields} from './DropdownFields';
import {EmptyState} from './EmptyState';
import {useCommandEvent} from './ISLShortcuts';
import {OperationDisabledButton} from './OperationDisabledButton';
import {ChangedFiles} from './UncommittedChanges';
import {T, t} from './i18n';
import {atomLoadableWithRefresh} from './jotaiUtils';
import {OperationLockTooltip} from './operationLock';
import {DeleteShelveOperation} from './operations/DeleteShelveOperation';
import {UnshelveOperation} from './operations/UnshelveOperation';
import {RelativeDate} from './relativeDate';

import './ShelvedChanges.css';

const shelvedChangesState = atomLoadableWithRefresh(async _get => {
  serverAPI.postMessage({
    type: 'fetchShelvedChanges',
  });

  const result = await serverAPI.nextMessageMatching('fetchedShelvedChanges', () => true);
  if (result.shelvedChanges.error != null) {
    throw new Error(result.shelvedChanges.error.toString());
  }
  return result.shelvedChanges.value;
});

export function ShelvedChangesMenu() {
  const additionalToggles = useCommandEvent('ToggleShelvedChangesDropdown');
  return (
    <Tooltip
      component={dismiss => <ShelvedChangesList dismiss={dismiss} />}
      trigger="click"
      placement="bottom"
      additionalToggles={additionalToggles.asEventTarget()}
      group="topbar"
      title={
        <T replace={{$shortcut: <Kbd keycode={KeyCode.S} modifiers={[Modifier.ALT]} />}}>
          Shelved Changes ($shortcut)
        </T>
      }>
      <Button icon data-testid="shelved-changes-button">
        <Icon icon="archive" />
      </Button>
    </Tooltip>
  );
}

function ShelvedChangesList({dismiss}: {dismiss: () => void}) {
  const [shelvedChanges, refresh] = useAtom(shelvedChangesState);
  useEffect(() => {
    // make sure we fetch whenever loading the shelved changes list
    refresh();
  }, [refresh]);
  return (
    <DropdownFields
      title={
        <Row>
          <T>Shelved Changes</T>{' '}
          <Tooltip
            title={t(
              'You can Shelve a set of uncommitted changes to save them for later, via the Shelve button in the list of uncommitted changes.\n\nHere you can view and Unshelve previously shelved changes.',
            )}>
            <Icon icon="info" />
          </Tooltip>
        </Row>
      }
      icon="archive"
      className="shelved-changes-dropdown"
      data-testid="shelved-changes-dropdown">
      {shelvedChanges.state === 'loading' ? (
        <Icon icon="loading" />
      ) : shelvedChanges.state === 'hasError' ? (
        <ErrorNotice
          title="Could not fetch shelved changes"
          error={shelvedChanges.error as Error}
        />
      ) : shelvedChanges.data.length === 0 ? (
        <EmptyState small>
          <T>No shelved changes</T>
        </EmptyState>
      ) : (
        <div className="shelved-changes-list">
          {shelvedChanges.data.map(change => {
            const comparison: Comparison = {
              type: ComparisonType.Committed,
              hash: change.hash,
            };
            return (
              <div key={change.hash} className="shelved-changes-item">
                <div className="shelved-changes-item-row">
                  <span className="shelve-name">{change.name}</span>
                  <Subtle>
                    <RelativeDate date={change.date} useShortVariant />
                  </Subtle>
                  <FlexSpacer />
                  <OperationLockTooltip title={t('Remove from the list of shelved changes')}>
                    <OperationDisabledButton
                      kind="icon"
                      contextKey={`delete-shelve-${change.hash}`}
                      data-testid={`delete-shelve-${change.hash}`}
                      className="unshelve-button"
                      runOperation={() => {
                        dismiss();
                        return new DeleteShelveOperation(change);
                      }}
                      icon={<Icon icon="trash" />}></OperationDisabledButton>
                  </OperationLockTooltip>
                  <OperationLockTooltip
                    title={t(
                      'Apply these changes without removing this from your list of shelved changes',
                    )}>
                    <OperationDisabledButton
                      kind="icon"
                      contextKey={`unshelve-keep-${change.hash}`}
                      className="unshelve-button"
                      runOperation={() => {
                        dismiss();
                        return new UnshelveOperation(change, true);
                      }}
                      icon={<Icon icon="layers-active" slot="start" />}>
                      <T>Apply</T>
                    </OperationDisabledButton>
                  </OperationLockTooltip>
                  <OperationLockTooltip
                    title={t(
                      'Apply these changes and remove this from your list of shelved changes',
                    )}>
                    <OperationDisabledButton
                      contextKey={`unshelve-${change.hash}`}
                      className="unshelve-button"
                      runOperation={() => {
                        dismiss();
                        return new UnshelveOperation(change, false);
                      }}
                      icon={<Icon icon="layers-active" slot="start" />}>
                      <T>Unshelve</T>
                    </OperationDisabledButton>
                  </OperationLockTooltip>
                </div>
                <OpenComparisonViewButton
                  comparison={comparison}
                  buttonText={<T>View Changes</T>}
                  onClick={dismiss}
                />
                <div className="shelved-changes-item-row">
                  <ChangedFiles
                    filesSubset={change.filesSample}
                    totalFiles={change.totalFileCount}
                    comparison={comparison}
                  />
                </div>
              </div>
            );
          })}
        </div>
      )}
    </DropdownFields>
  );
}

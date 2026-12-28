/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {Heartbeat} from './heartbeat';

import {Button} from 'isl-components/Button';
import {ErrorNotice} from 'isl-components/ErrorNotice';
import {Icon} from 'isl-components/Icon';
import {Tooltip} from 'isl-components/Tooltip';
import {useAtomValue} from 'jotai';
import css from './BugButton.module.css';
import {Copyable} from './Copyable';
import {DropdownFields} from './DropdownFields';
import {Internal} from './Internal';
import {DEFAULT_HEARTBEAT_TIMEOUT_MS, useHeartbeat} from './heartbeat';
import {t, T} from './i18n';
import platform from './platform';
import {applicationinfo} from './serverAPIState';

import './BugButton.css';

export function BugButton() {
  return (
    <Tooltip
      trigger="click"
      component={dismiss => <BugDropdown dismiss={dismiss} />}
      group="topbar"
      placement="bottom">
      <Button icon data-testid="bug-button">
        <Icon icon="bug" />
      </Button>
    </Tooltip>
  );
}

function BugDropdown({dismiss}: {dismiss: () => void}) {
  const heartbeat = useHeartbeat();

  return (
    <DropdownFields
      title={<T>Help</T>}
      icon="bug"
      data-testid="bug-dropdown"
      className="bug-dropdown">
      <ISLVersion />
      <HeartbeatWarning heartbeat={heartbeat} />
      <div className="bug-dropdown-actions">
        <FileABug dismissBugDropdown={dismiss} heartbeat={heartbeat} />
      </div>
    </DropdownFields>
  );
}

function ISLVersion() {
  const info = useAtomValue(applicationinfo);
  if (info == null) {
    return <Icon icon="loading" />;
  }

  return (
    <div className="bug-dropdown-version">
      <Copyable>{`ISL version ${info.version} (${info.platformName})`}</Copyable>
    </div>
  );
}

function HeartbeatWarning({heartbeat}: {heartbeat: Heartbeat}) {
  const appInfo = useAtomValue(applicationinfo);
  if (heartbeat.type === 'timeout') {
    return (
      <>
        <ErrorNotice
          error={new Error(t(`Heartbeat timed out after ${DEFAULT_HEARTBEAT_TIMEOUT_MS}ms`))}
          title={t("Can't reach server — most features won't work")}
          description={t('The ISL server needs to be restarted')}></ErrorNotice>
        {appInfo?.logFilePath && (
          <div>
            <T
              replace={{
                $logfile: (
                  <code>
                    <Copyable className="log-file-path">{appInfo.logFilePath}</Copyable>
                  </code>
                ),
              }}>
              Your log file is located at: $logfile
            </T>
          </div>
        )}
      </>
    );
  }
  return null;
}

function FileABug({
  dismissBugDropdown,
  heartbeat,
}: {
  dismissBugDropdown: () => void;
  heartbeat: Heartbeat;
}) {
  return Internal.FileABugButton != null ? (
    <Internal.FileABugButton dismissBugDropdown={dismissBugDropdown} heartbeat={heartbeat} />
  ) : (
    <OSSFileABug />
  );
}

function OSSFileABug() {
  return (
    <>
      <Button
        className={css.centered}
        onClick={() => {
          platform.openExternalLink('https://sapling-scm.com/docs/addons/isl');
        }}>
        <Icon icon="book" slot="start" />
        <T>View Documentation</T>
      </Button>
      <Button
        className={css.centered}
        onClick={() => {
          platform.openExternalLink('https://discord.gg/X6baZ94Vzh');
        }}>
        <Icon icon="comment-discussion" slot="start" />
        <T>Help and Feedback on Discord</T>
      </Button>
      <Button
        className={css.centered}
        onClick={() => {
          platform.openExternalLink('https://github.com/meta/sapling/issues');
        }}>
        <Icon icon="bug" slot="start" />
        <T>Report an Issue on GitHub</T>
      </Button>
    </>
  );
}

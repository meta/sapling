/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {Json} from 'shared/typeUtils';

import {Checkbox} from 'isl-components/Checkbox';
import {Dropdown} from 'isl-components/Dropdown';
import {Column} from 'isl-components/Flex';
import {Subtle} from 'isl-components/Subtle';
import {Tooltip} from 'isl-components/Tooltip';
import {shouldWarnAboutDiagnosticsAtom} from 'isl/src/Diagnostics';
import {Setting} from 'isl/src/Setting';
import {T, t} from 'isl/src/i18n';
import {writeAtom} from 'isl/src/jotaiUtils';
import {atom, useAtom, useAtomValue} from 'jotai';
import serverAPI from '../../isl/src/ClientToServerAPI';
import {ComparisonPanelMode, comparisonPanelMode, setComparisonPanelMode} from './state';

export default function VSCodeSettings() {
  const panelMode = useAtomValue(comparisonPanelMode);
  const [openBesides, setOpenBesides] = useAtom(openBesidesSetting);
  const [checkDiagnostics, setCheckDiagnostics] = useAtom(shouldWarnAboutDiagnosticsAtom);
  const [showInSidebar, setShowInSidebar] = useAtom(showInSidebarSetting);
  const [showGeneratedFiles, setShowGeneratedFiles] = useAtom(showGeneratedFilesSetting);
  return (
    <Setting title={<T>VS Code Settings</T>}>
      <Column alignStart>
        <Tooltip title={t('How comparisons should be displayed when viewing diffs and changes.')}>
          <div className="dropdown-container setting-inline-dropdown">
            <label>
              <T>Comparison Panel Mode</T>
            </label>
            <Dropdown
              options={Object.values(ComparisonPanelMode).map(name => ({name, value: name}))}
              value={panelMode}
              onChange={event =>
                setComparisonPanelMode(event.currentTarget.value as ComparisonPanelMode)
              }
            />
          </div>
        </Tooltip>
        <Tooltip
          title={t(
            'If true, files, diffs, and comparisons will open beside the existing ISL panel instead of in the same View Column. Useful to keep ISL open and visible when clicking on files.',
          )}>
          <Checkbox checked={openBesides} onChange={checked => setOpenBesides(checked)}>
            <T>Open Besides</T>
          </Checkbox>
        </Tooltip>
        <Tooltip
          title={t(
            'If true, check VS Code language diagnostics for the files that would be committed / amended. This is best-effort, and only works on files that are already open in VS Code.',
          )}>
          <Checkbox checked={checkDiagnostics} onChange={checked => setCheckDiagnostics(checked)}>
            <T>Check diagnostics before committing / amending</T>
          </Checkbox>
        </Tooltip>
        <Tooltip
          title={t(
            'If true, always show generated files in comparisons. If false, generated files are hidden from the comparison.',
          )}>
          <Checkbox
            checked={showGeneratedFiles}
            onChange={checked => setShowGeneratedFiles(checked)}>
            <T>Show generated files in comparisons</T>
          </Checkbox>
        </Tooltip>
        <Tooltip
          title={t(
            'If true, Interactive Smartlog will appear in the sidebar. If false, it will appear as a normal editor panel. Reload required to take effect.',
          )}>
          <Checkbox checked={showInSidebar} onChange={checked => setShowInSidebar(checked)}>
            <T>Show ISL in Sidebar</T>
          </Checkbox>
        </Tooltip>
        <Subtle>
          <T>Reload required after changing sidebar setting</T>
        </Subtle>
      </Column>
    </Setting>
  );
}

const openBesidesSetting = vscodeConfigBackedAtom<boolean>('sapling.isl.openBeside', false);
const showInSidebarSetting = vscodeConfigBackedAtom<boolean>('sapling.isl.showInSidebar', false);
const showGeneratedFilesSetting = vscodeConfigBackedAtom<boolean>(
  'sapling.isl.showGeneratedFiles',
  true,
);

function vscodeConfigBackedAtom<T extends Json>(
  configName: string,
  defaultValue: T,
  scope: 'global' | 'workspace' = 'global',
) {
  const primitiveAtom = atom<T>(defaultValue);

  serverAPI.postMessage({
    type: 'platform/subscribeToVSCodeConfig',
    config: configName,
  });
  serverAPI.onMessageOfType('platform/vscodeConfigChanged', config => {
    if (config.config === configName) {
      writeAtom(primitiveAtom, config.value as T);
    }
  });

  return atom<T, [T | ((prev: T) => T)], void>(
    get => get(primitiveAtom),
    (get, set, update) => {
      const newValue = typeof update === 'function' ? update(get(primitiveAtom)) : update;
      set(primitiveAtom, newValue);
      serverAPI.postMessage({
        type: 'platform/setVSCodeConfig',
        config: configName,
        value: newValue,
        scope,
      });
    },
  );
}

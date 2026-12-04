/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {CommitInfo, Hash} from '../types';

import {Checkbox} from 'isl-components/Checkbox';
import {DOCUMENTATION_DELAY, Tooltip} from 'isl-components/Tooltip';
import {useAtom, useAtomValue} from 'jotai';
import {useEffect} from 'react';
import {publishWhenReady, submitAsDraft} from '../atoms/submitOptionAtoms';
import {t, T} from '../i18n';
import {readAtom, writeAtom} from '../jotaiUtils';
import {atomResetOnCwdChange} from '../repositoryData';
import {codeReviewProvider} from './CodeReviewInfo';

/** The one submit target "Autoland when ready" is checked for, if any. */
const armedAutolandTarget = atomResetOnCwdChange<string | null>(null);

export function autolandTargetForCommit(commit: CommitInfo, mode: 'commit' | 'amend'): string {
  return `${mode}:${commit.isDot ? 'head' : 'rev'}:${commit.hash}`;
}

export function autolandTargetForSelection(hashes: Iterable<Hash>): string {
  return `selection:${[...hashes].sort().join(',')}`;
}

/**
 * Checkbox state for `target` (`null` when nothing is submittable). It is dropped when the checkbox
 * stops showing `target` (target change or unmount) and on a repository or cwd change, so no other
 * or hidden target inherits it.
 */
export function useAutolandWhenReady(target: string | null): [boolean, (checked: boolean) => void] {
  const [armedTarget, setArmedTarget] = useAtom(armedAutolandTarget);
  useEffect(
    () => () => {
      if (readAtom(armedAutolandTarget) === target) {
        writeAtom(armedAutolandTarget, null);
      }
    },
    [target],
  );
  return [
    target != null && armedTarget === target,
    checked => setArmedTarget(checked ? target : null),
  ];
}

/** Whether a submit of `target` should arm autoland. Consumes the choice, so it applies once. */
export function takeAutolandWhenReady(target: string): boolean {
  if (readAtom(armedAutolandTarget) !== target) {
    return false;
  }
  writeAtom(armedAutolandTarget, null);
  return true;
}

export function AutolandWhenReadyCheckbox({
  checked,
  onChange,
  resubmitting,
}: {
  checked: boolean;
  onChange: (checked: boolean) => void;
  resubmitting: boolean;
}) {
  const provider = useAtomValue(codeReviewProvider);
  const draft = useAtomValue(submitAsDraft);
  const isPublishWhenReady = useAtomValue(publishWhenReady);
  if (provider?.supportsLandWhenReady !== true) {
    return null;
  }
  const tooltip = [
    t('Land automatically once ready to land (e.g. approvals and checks pass).'),
    draft
      ? isPublishWhenReady
        ? t('Drafts are published when checks pass, and land only after that.')
        : t('Drafts land only after they are published.')
      : null,
    resubmitting
      ? t('Already-submitted diffs get a new version even if unchanged, which reruns checks.')
      : null,
  ]
    .filter(Boolean)
    .join(' ');
  return (
    <Checkbox checked={checked} onChange={onChange}>
      <Tooltip title={tooltip} delayMs={DOCUMENTATION_DELAY}>
        <T>Autoland when ready</T>
      </Tooltip>
    </Checkbox>
  );
}

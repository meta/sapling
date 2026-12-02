/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {Placement, TooltipProps} from 'isl-components/Tooltip';
import type {KeyboardEvent, ReactNode, SyntheticEvent} from 'react';
import type {ContextMenuItem} from 'shared/ContextMenu';
import type {OperationLock} from './platform';

import {Banner} from 'isl-components/Banner';
import {Icon} from 'isl-components/Icon';
import {Tooltip} from 'isl-components/Tooltip';
import {atom, useAtom, useAtomValue} from 'jotai';
import {Children, cloneElement, isValidElement, useEffect} from 'react';
import {cn} from 'shared/cn';
import {t} from './i18n';
import {readAtom, writeAtom} from './jotaiUtils';
import platform from './platform';
import {registerDisposable} from './utils';

import './operationLock.css';

/** The embedding host's lock on operations, or null when operations may run. */
export const operationLockAtom = atom<OperationLock | null>(
  platform.operationLock?.getLock() ?? null,
);
registerDisposable(
  operationLockAtom,
  platform.operationLock?.onDidChangeLock(lock => writeAtom(operationLockAtom, lock)) ?? {
    dispose: () => {},
  },
  import.meta.hot,
);

/** Why actions that change the repository are disabled, or undefined while they are not. */
export const operationLockReason = atom<string | undefined>(get => {
  const lock = get(operationLockAtom);
  if (lock == null) {
    return undefined;
  }
  return lock.reason ?? t('The agent is in control. Stop it to unlock, or send it a request.');
});

/**
 * The id of the lock banner's reason. A locked control is described by it (`aria-describedby`), so
 * a screen reader reads the reason when the control takes focus, not only in a hover tooltip.
 */
export const OPERATION_LOCK_REASON_ID = 'operation-lock-reason';

/** Props that lock a control the accessible way while `lockReason` is set; none otherwise. */
export function lockedControlProps(lockReason: string | undefined): {
  'aria-disabled'?: true;
  'aria-describedby'?: string;
} {
  return lockReason == null
    ? {}
    : {'aria-disabled': true, 'aria-describedby': OPERATION_LOCK_REASON_ID};
}

/** The lock banner's current nudge (a counter, so each nudge restarts it), or null at rest. */
export const operationLockNudge = atom<number | null>(null);

/**
 * How long a nudge stays set. The pulse itself runs for 280ms (`operationLock.css`); under
 * `prefers-reduced-motion` the banner is highlighted instead, for this long.
 */
const NUDGE_MS = 600;
let lastNudgeId = 0;

/** Point the person at the lock banner, after they tried something the lock does not allow. */
export function nudgeOperationLock() {
  lastNudgeId += 1;
  writeAtom(operationLockNudge, lastNudgeId);
}

/**
 * Whether operations are locked right now; if so, points the person at the lock banner, which says
 * why. An action that waits for the person (a confirmation) checks this again before it discards
 * their input for an operation that would be refused.
 */
export function refuseWhileLocked(): boolean {
  if (readAtom(operationLockReason) == null) {
    return false;
  }
  nudgeOperationLock();
  return true;
}

/** A slim banner, shown while operations are locked, with a padlock and the lock's reason. */
export function OperationLockBanner() {
  const reason = useOperationLockReason();
  const [nudge, setNudge] = useAtom(operationLockNudge);
  const locked = reason != null;
  useEffect(() => {
    // `operationLock.css` keys the locked cursor off this, in one rule for every locked control.
    document.documentElement.toggleAttribute('data-operation-locked', locked);
    return () => document.documentElement.removeAttribute('data-operation-locked');
  }, [locked]);
  useEffect(() => {
    if (nudge == null) {
      return;
    }
    const timer = setTimeout(() => setNudge(null), NUDGE_MS);
    return () => clearTimeout(timer);
  }, [nudge, setNudge]);
  if (reason == null) {
    return null;
  }
  return (
    <div
      // A new nudge remounts the banner, so its animation starts over.
      key={nudge ?? 0}
      role="status"
      data-testid="operation-lock-banner"
      className={cn('operation-lock-banner', nudge != null && 'operation-lock-banner-nudge')}>
      <Banner icon={<Icon icon="lock" />}>
        <span id={OPERATION_LOCK_REASON_ID}>{reason}</span>
      </Banner>
    </div>
  );
}

/** Why actions that change the repository are disabled, or undefined while they are not. */
export function useOperationLockReason(): string | undefined {
  return useAtomValue(operationLockReason);
}

type OperationLockTooltipProps = {children: ReactNode} & (
  TooltipProps | {title?: undefined; component?: undefined; placement?: Placement; inline?: boolean}
);

function hasOwnTooltip(
  props: OperationLockTooltipProps,
): props is {children: ReactNode} & TooltipProps {
  return props.title != null || props.component != null;
}

/**
 * A control for an action that changes the repository, while operations are locked: it looks
 * disabled and is announced as disabled (`aria-disabled`) and described by the lock's reason, but
 * stays focusable, and a click, Enter or Space does nothing but nudge the lock banner. Native `disabled` is not used, because a disabled
 * button fires no click and cannot be focused.
 */
function LockedControl({children}: {children: ReactNode}) {
  const refuse = (event: SyntheticEvent) => {
    event.preventDefault();
    event.stopPropagation();
    nudgeOperationLock();
  };
  return (
    <span
      className="operation-locked-control"
      onClickCapture={refuse}
      onMouseDownCapture={event => {
        // A native select opens on mousedown, before any click.
        if ((event.target as HTMLElement).closest('select') != null) {
          refuse(event);
        }
      }}
      onKeyDownCapture={(event: KeyboardEvent) => {
        const select = (event.target as HTMLElement).closest('select') != null;
        if (
          event.key === 'Enter' ||
          event.key === ' ' ||
          (select && (event.key === 'ArrowUp' || event.key === 'ArrowDown'))
        ) {
          refuse(event);
        }
      }}>
      {Children.map(children, child =>
        isValidElement<{
          disabled?: boolean;
          'aria-disabled'?: boolean;
          'aria-describedby'?: string;
        }>(child)
          ? cloneElement(child, {
              disabled: false,
              'aria-disabled': true,
              'aria-describedby': OPERATION_LOCK_REASON_ID,
            })
          : child,
      )}
    </span>
  );
}

/**
 * A tooltip for an action that changes the repository: while operations are locked, it shows the
 * lock's reason instead of its own content, and its control is locked (see `LockedControl`). With
 * no `title` or `component`, it adds a tooltip only while locked.
 */
export function OperationLockTooltip(props: OperationLockTooltipProps) {
  const reason = useOperationLockReason();
  if (reason != null) {
    return (
      <Tooltip title={reason} placement={props.placement} inline={props.inline}>
        <LockedControl>{props.children}</LockedControl>
      </Tooltip>
    );
  }
  if (!hasOwnTooltip(props)) {
    return <>{props.children}</>;
  }
  return <Tooltip {...props} />;
}

/**
 * A context menu item for an action that changes the repository: while operations are locked
 * (`reason` is the lock's reason), it is disabled with the reason as its tooltip, and clicking it
 * nudges the lock banner. A submenu becomes a disabled item of its own, so it does not open.
 */
export function lockedContextMenuItem(
  item: ContextMenuItem,
  reason: string | undefined,
): ContextMenuItem {
  if (reason == null || item.type === 'divider') {
    return item;
  }
  if (item.type === 'submenu') {
    return {
      label: item.label,
      disabled: true,
      tooltip: reason,
      onDisabledClick: nudgeOperationLock,
    };
  }
  return {...item, disabled: true, tooltip: reason, onDisabledClick: nudgeOperationLock};
}

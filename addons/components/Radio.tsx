/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type react from 'react';

import {useId} from 'react';
import {cn} from 'shared/cn';
import {Column} from './Flex';
import css from './Radio.module.css';
import {Tooltip} from './Tooltip';
import {layout} from './theme/layout';

import './Radio.css';

export function RadioGroup<T extends string>({
  title,
  choices,
  current,
  onChange,
  horizontal,
}: {
  title?: string;
  choices: Array<{
    value: T;
    title: react.ReactNode;
    tooltip?: string;
    disabled?: boolean;
    /** Looks and is announced as disabled, but stays focusable and still calls `onChange`. */
    ariaDisabled?: boolean;
    /** The id of an element that describes this choice to screen readers. */
    ariaDescribedBy?: string;
  }>;
  current: T;
  onChange: (t: T) => unknown;
  horizontal?: boolean;
}) {
  const inner = (
    <fieldset className={cn(layout.flexCol, css.group, horizontal === true && css.horizontal)}>
      {choices.map(({value, title, tooltip, disabled, ariaDisabled, ariaDescribedBy}) => (
        <Radio
          key={value}
          value={value}
          title={title}
          tooltip={tooltip}
          disabled={disabled}
          ariaDisabled={ariaDisabled}
          ariaDescribedBy={ariaDescribedBy}
          checked={current === value}
          onChange={() => onChange(value)}
        />
      ))}
    </fieldset>
  );
  return title == null ? (
    inner
  ) : (
    <Column alignStart>
      <strong>{title}</strong>
      {inner}
    </Column>
  );
}

function Radio({
  title,
  value,
  tooltip,
  checked,
  onChange,
  disabled,
  ariaDisabled,
  ariaDescribedBy,
}: {
  title: react.ReactNode;
  value: string;
  tooltip?: string;
  checked: boolean;
  onChange: () => unknown;
  disabled?: boolean;
  ariaDisabled?: boolean;
  ariaDescribedBy?: string;
}) {
  const id = useId();
  const inner = (
    <label
      htmlFor={id}
      className={cn(layout.flexRow, css.label, (disabled || ariaDisabled) && css.disabled)}>
      <input
        type="radio"
        id={id}
        name={value}
        value={value}
        checked={checked}
        onChange={onChange}
        className="isl-radio"
        disabled={disabled}
        aria-disabled={ariaDisabled || undefined}
        aria-describedby={ariaDescribedBy}
      />
      {title}
    </label>
  );
  return tooltip ? <Tooltip title={tooltip}>{inner}</Tooltip> : inner;
}

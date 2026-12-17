/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import type {ReactNode} from 'react';

import {Button} from 'isl-components/Button';
import {Icon} from 'isl-components/Icon';
import {useCallback, useLayoutEffect, useRef, useState} from 'react';
import {T} from '../i18n';

import './SeeMoreContainer.css';

const MAX_NON_EXPANDBLE_HEIGHT_PX = 375;

export function SeeMoreContainer({
  children,
  maxHeight = MAX_NON_EXPANDBLE_HEIGHT_PX,
  className,
}: {
  children: ReactNode;
  maxHeight?: number;
  className?: string;
}) {
  const ref = useRef<null | HTMLDivElement>(null);
  const contentRef = useRef<null | HTMLDivElement>(null);
  const [shouldShowExpandButton, setShouldShowExpandButton] = useState(false);
  const [isExpanded, setIsExpanded] = useState(false);

  const updateShouldShowExpandButton = useCallback(() => {
    const element = ref.current;
    setShouldShowExpandButton(element != null && element.scrollHeight > maxHeight);
  }, [maxHeight]);

  useLayoutEffect(() => {
    // Measure before paint whenever new children arrive, e.g. when another commit is selected.
    updateShouldShowExpandButton();
  }, [children, updateShouldShowExpandButton]);

  useLayoutEffect(() => {
    const content = contentRef.current;
    if (content == null) {
      return;
    }
    // Children can also change height without a re-render here,
    // e.g. when rendered markup arrives or an image inside it loads.
    const observer = new ResizeObserver(updateShouldShowExpandButton);
    observer.observe(content);
    return () => observer.disconnect();
  }, [updateShouldShowExpandButton]);

  return (
    <div className={'see-more-container ' + (className ?? '')}>
      <div
        className={`see-more-container-${isExpanded ? 'expanded' : 'collapsed'}`}
        ref={ref}
        style={{maxHeight: isExpanded ? undefined : maxHeight}}>
        <div ref={contentRef}>{children}</div>
      </div>
      {shouldShowExpandButton ? (
        <div className={`see-${isExpanded ? 'less' : 'more'}-button`}>
          <Button icon onClick={() => setIsExpanded(val => !val)}>
            <Icon icon={isExpanded ? 'fold-up' : 'fold-down'} slot="start" />
            {isExpanded ? <T>See less</T> : <T>See more</T>}
          </Button>
        </div>
      ) : null}
    </div>
  );
}

/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

import {act, render, screen} from '@testing-library/react';
import {SeeMoreContainer} from '../SeeMoreContainer';

class TestResizeObserver {
  static instances: Array<TestResizeObserver> = [];

  readonly targets = new Set<Element>();

  constructor(private callback: ResizeObserverCallback) {
    TestResizeObserver.instances.push(this);
  }

  observe(target: Element) {
    this.targets.add(target);
  }

  unobserve(target: Element) {
    this.targets.delete(target);
  }

  disconnect() {
    this.targets.clear();
  }

  trigger() {
    this.callback([], this as unknown as ResizeObserver);
  }
}

describe('SeeMoreContainer', () => {
  const defaultResizeObserver = global.ResizeObserver;
  /** jsdom does no layout, so the content height is faked through `scrollHeight`. */
  let contentHeight = 0;

  beforeEach(() => {
    TestResizeObserver.instances = [];
    global.ResizeObserver = TestResizeObserver as unknown as typeof ResizeObserver;
    contentHeight = 0;
    jest.spyOn(Element.prototype, 'scrollHeight', 'get').mockImplementation(() => contentHeight);
  });

  afterEach(() => {
    global.ResizeObserver = defaultResizeObserver;
    jest.restoreAllMocks();
  });

  /** The element wrapping the children, whose natural size tracks the content. */
  function getContent() {
    return screen.getByText('content');
  }

  function observersOf(element: Element) {
    return TestResizeObserver.instances.filter(instance => instance.targets.has(element));
  }

  /** Change the content height without re-rendering, then deliver the resize like a browser. */
  function resizeContentTo(height: number) {
    contentHeight = height;
    const observers = observersOf(getContent());
    act(() => {
      observers.forEach(observer => observer.trigger());
    });
  }

  it('shows See more when the content is taller than maxHeight', () => {
    contentHeight = 200;
    render(<SeeMoreContainer maxHeight={100}>content</SeeMoreContainer>);
    expect(screen.getByText('See more')).toBeInTheDocument();
  });

  it('does not show See more when the content fits', () => {
    contentHeight = 50;
    render(<SeeMoreContainer maxHeight={100}>content</SeeMoreContainer>);
    expect(screen.queryByText('See more')).not.toBeInTheDocument();
  });

  it('measures again when given new children', () => {
    contentHeight = 50;
    const {rerender} = render(<SeeMoreContainer maxHeight={100}>content</SeeMoreContainer>);
    expect(screen.queryByText('See more')).not.toBeInTheDocument();

    contentHeight = 300;
    rerender(<SeeMoreContainer maxHeight={100}>other content</SeeMoreContainer>);
    expect(screen.getByText('See more')).toBeInTheDocument();
  });

  it('shows See more when the content grows after rendering', () => {
    contentHeight = 50;
    render(<SeeMoreContainer maxHeight={100}>content</SeeMoreContainer>);
    expect(screen.queryByText('See more')).not.toBeInTheDocument();

    // For example, rendered markup arriving from the server, or an image in it loading.
    resizeContentTo(300);
    expect(screen.getByText('See more')).toBeInTheDocument();
  });

  it('hides See more when the content shrinks to fit', () => {
    contentHeight = 300;
    render(<SeeMoreContainer maxHeight={100}>content</SeeMoreContainer>);
    expect(screen.getByText('See more')).toBeInTheDocument();

    resizeContentTo(50);
    expect(screen.queryByText('See more')).not.toBeInTheDocument();
  });

  it('stops observing the content when unmounted', () => {
    const {unmount} = render(<SeeMoreContainer maxHeight={100}>content</SeeMoreContainer>);
    const content = getContent();
    expect(observersOf(content)).toHaveLength(1);

    unmount();
    expect(observersOf(content)).toHaveLength(0);
  });
});

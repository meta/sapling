/**
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 *
 * @jest-environment jsdom
 */

import '@testing-library/jest-dom';
import {act, fireEvent, render, screen} from '@testing-library/react';
import {Provider} from 'jotai';
import {computeContextMenuStyle, ContextMenus, useContextMenu} from '../ContextMenu';

const onClick1 = jest.fn();
const onClick2 = jest.fn();
const onDisabledItemClick = jest.fn();
const onDisabledClick = jest.fn();
const onOpen = jest.fn();
const onDismiss = jest.fn();

function TestComponent() {
  const menu = useContextMenu(
    () => [
      {label: 'Context item 1', onClick: onClick1},
      {label: 'Context item 2', onClick: onClick2},
      {
        label: 'Disabled item',
        disabled: true,
        onClick: onDisabledItemClick,
        onDisabledClick,
      },
    ],
    {onOpen, onDismiss},
  );
  return (
    <div data-testid="test-component" onContextMenu={menu}>
      Hello click me
    </div>
  );
}

function TestApp() {
  return (
    <Provider>
      <div>
        <TestComponent />
        <ContextMenus />
      </div>
    </Provider>
  );
}

function rightClick(el: HTMLElement) {
  fireEvent.contextMenu(el);
}

describe('Context Menu', () => {
  beforeEach(() => {
    onClick1.mockClear();
    onClick2.mockClear();
    onDisabledItemClick.mockClear();
    onDisabledClick.mockClear();
    onOpen.mockClear();
    onDismiss.mockClear();
  });

  afterEach(() => {
    // A right-button pick leaves a window-level contextmenu swallower armed until the next press.
    fireEvent.mouseDown(window);
  });

  it('shows context menu items on right click', () => {
    render(<TestApp />);

    act(() => {
      const component = screen.getByTestId('test-component');
      rightClick(component);
    });

    expect(screen.getByText('Context item 1')).toBeInTheDocument();
    expect(screen.getByText('Context item 2')).toBeInTheDocument();
    expect(onOpen).toHaveBeenCalledTimes(1);
    expect(onDismiss).not.toHaveBeenCalled();
  });

  it('runs callbacks on clicking an item', () => {
    render(<TestApp />);

    act(() => {
      const component = screen.getByTestId('test-component');
      rightClick(component);
    });

    act(() => {
      fireEvent.click(screen.getByText('Context item 1'));
    });
    expect(onClick1).toHaveBeenCalled();
    expect(onClick2).not.toHaveBeenCalled();
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });

  it('dismisses on escape key', () => {
    render(<TestApp />);

    act(() => {
      const component = screen.getByTestId('test-component');
      rightClick(component);
    });

    act(() => {
      fireEvent.keyUp(window, {key: 'Escape'});
    });

    expect(screen.queryByText('Context item 1')).not.toBeInTheDocument();
    expect(screen.queryByText('Context item 2')).not.toBeInTheDocument();
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });

  it('dismisses on click outside', () => {
    render(<TestApp />);

    act(() => {
      const component = screen.getByTestId('test-component');
      rightClick(component);
    });

    act(() => {
      fireEvent.click(screen.getByTestId('test-component'));
    });

    expect(screen.queryByText('Context item 1')).not.toBeInTheDocument();
    expect(screen.queryByText('Context item 2')).not.toBeInTheDocument();
    expect(onDismiss).toHaveBeenCalledTimes(1);
  });

  describe('right button on an item', () => {
    function openMenu() {
      render(<TestApp />);
      act(() => {
        const component = screen.getByTestId('test-component');
        fireEvent.mouseDown(component, {button: 2});
        rightClick(component);
      });
    }

    it('picks the item when right-clicked inside the open menu', () => {
      openMenu();

      act(() => {
        const item = screen.getByText('Context item 2');
        fireEvent.mouseDown(item, {button: 2});
        fireEvent.mouseUp(item, {button: 2});
      });

      expect(onClick2).toHaveBeenCalledTimes(1);
      expect(onClick1).not.toHaveBeenCalled();
      expect(screen.queryByText('Context item 2')).not.toBeInTheDocument();
    });

    it('picks the item when the opening right press is dragged onto it and released', () => {
      openMenu();

      act(() => {
        fireEvent.mouseUp(screen.getByText('Context item 1'), {button: 2});
      });

      expect(onClick1).toHaveBeenCalledTimes(1);
      expect(screen.queryByText('Context item 1')).not.toBeInTheDocument();
    });

    it("doesn't pick the item when a left press is dragged onto it and released", () => {
      openMenu();

      act(() => {
        fireEvent.mouseUp(screen.getByText('Context item 1'), {button: 0});
      });

      expect(onClick1).not.toHaveBeenCalled();
      expect(screen.getByText('Context item 1')).toBeInTheDocument();
    });

    it('opens the menu again on the next right-click when no contextmenu follows the pick, as on macOS and Linux', () => {
      openMenu();

      act(() => {
        const item = screen.getByText('Context item 2');
        fireEvent.mouseDown(item, {button: 2});
        fireEvent.mouseUp(item, {button: 2});
      });
      act(() => {
        const component = screen.getByTestId('test-component');
        fireEvent.mouseDown(component, {button: 2});
        rightClick(component);
      });

      expect(screen.getByText('Context item 1')).toBeInTheDocument();
    });

    it("doesn't show the browser's menu", () => {
      openMenu();

      expect(fireEvent.contextMenu(screen.getByText('Context item 1'))).toBe(false);
    });

    it('swallows the contextmenu that Windows sends after a right-click pick, until the next press', () => {
      openMenu();

      act(() => {
        const item = screen.getByText('Context item 2');
        fireEvent.mouseDown(item, {button: 2});
        fireEvent.mouseUp(item, {button: 2});
      });
      act(() => {
        expect(fireEvent.contextMenu(screen.getByTestId('test-component'))).toBe(false);
      });
      expect(screen.queryByText('Context item 1')).not.toBeInTheDocument();

      act(() => {
        const component = screen.getByTestId('test-component');
        fireEvent.mouseDown(component, {button: 2});
        rightClick(component);
      });
      expect(screen.getByText('Context item 1')).toBeInTheDocument();
    });

    it('stops swallowing contextmenu at the next key press, so Shift+F10 still opens a menu', () => {
      openMenu();

      act(() => {
        const item = screen.getByText('Context item 2');
        fireEvent.mouseDown(item, {button: 2});
        fireEvent.mouseUp(item, {button: 2});
      });
      act(() => {
        const component = screen.getByTestId('test-component');
        fireEvent.keyDown(component, {key: 'F10', shiftKey: true});
        rightClick(component);
      });
      expect(screen.getByText('Context item 1')).toBeInTheDocument();
    });

    it('stops swallowing contextmenu at the next touch, so long-press still opens a menu', () => {
      openMenu();

      act(() => {
        const item = screen.getByText('Context item 2');
        fireEvent.mouseDown(item, {button: 2});
        fireEvent.mouseUp(item, {button: 2});
      });
      act(() => {
        const component = screen.getByTestId('test-component');
        fireEvent.touchStart(component);
        rightClick(component);
      });
      expect(screen.getByText('Context item 1')).toBeInTheDocument();
    });

    it("doesn't pick a disabled item or arm the window suppressor on right-click", () => {
      openMenu();
      const add = jest.spyOn(window, 'addEventListener');
      try {
        act(() => {
          const item = screen.getByText('Disabled item');
          fireEvent.mouseDown(item, {button: 2});
          fireEvent.mouseUp(item, {button: 2});
        });

        expect(onDisabledClick).toHaveBeenCalledTimes(1);
        expect(onDisabledItemClick).not.toHaveBeenCalled();
        expect(onDismiss).not.toHaveBeenCalled();
        expect(screen.getByText('Disabled item')).toBeInTheDocument();
        expect(add).not.toHaveBeenCalled();
      } finally {
        add.mockRestore();
      }
    });

    it('removes every window listener a right-click pick adds at the next press', () => {
      openMenu();
      const add = jest.spyOn(window, 'addEventListener');
      const remove = jest.spyOn(window, 'removeEventListener');
      try {
        act(() => {
          const item = screen.getByText('Context item 2');
          fireEvent.mouseDown(item, {button: 2});
          fireEvent.mouseUp(item, {button: 2});
        });
        act(() => {
          fireEvent.mouseDown(screen.getByTestId('test-component'), {button: 2});
        });

        expect(add.mock.calls.map(([type]) => type)).toEqual([
          'contextmenu',
          'mousedown',
          'keydown',
          'touchstart',
        ]);
        for (const [type, listener] of add.mock.calls) {
          expect(remove).toHaveBeenCalledWith(type, listener, true);
        }
      } finally {
        add.mockRestore();
        remove.mockRestore();
      }
    });

    it('removes every window listener immediately when the swallowed contextmenu fires', () => {
      openMenu();
      const add = jest.spyOn(window, 'addEventListener');
      const remove = jest.spyOn(window, 'removeEventListener');
      try {
        act(() => {
          const item = screen.getByText('Context item 2');
          fireEvent.mouseDown(item, {button: 2});
          fireEvent.mouseUp(item, {button: 2});
        });
        act(() => {
          expect(fireEvent.contextMenu(screen.getByTestId('test-component'))).toBe(false);
        });

        expect(add.mock.calls.map(([type]) => type)).toEqual([
          'contextmenu',
          'mousedown',
          'keydown',
          'touchstart',
        ]);
        for (const [type, listener] of add.mock.calls) {
          expect(remove).toHaveBeenCalledWith(type, listener, true);
        }
      } finally {
        add.mockRestore();
        remove.mockRestore();
      }
    });
  });
});

describe('computeContextMenuStyle', () => {
  const wideWindow = {innerWidth: 1400, innerHeight: 900};
  const narrowWindow = {innerWidth: 460, innerHeight: 900};

  it('opens the menu 10px away from the click, so the release of that right-click lands outside it', () => {
    expect(computeContextMenuStyle({x: 300, y: 449}, wideWindow, 1).position.top).toBe(459);
    expect(computeContextMenuStyle({x: 300, y: 451}, wideWindow, 1).position.bottom).toBe(459);
  });

  it('keeps the 500px width cap when the viewport has room', () => {
    const {position, leftOrRight} = computeContextMenuStyle({x: 800, y: 430}, wideWindow, 1);
    expect(leftOrRight).toBe('right');
    expect(position.maxWidth).toBe(500);
  });

  it('clamps a right-anchored menu so it never crosses the left edge of a narrow pane', () => {
    // Regression test: the "Rebase onto…" menu used to grow off the left edge in
    // a narrow pane because only the height was clamped to the viewport.
    const {position, leftOrRight} = computeContextMenuStyle({x: 355, y: 430}, narrowWindow, 1);
    expect(leftOrRight).toBe('right');
    const right = position.right as number;
    const maxWidth = position.maxWidth as number;
    expect(maxWidth).toBeLessThan(500);
    // The menu's left edge is innerWidth - right - maxWidth; it must stay >= 0.
    expect(right + maxWidth).toBeLessThanOrEqual(narrowWindow.innerWidth);
  });

  it('clamps a left-anchored menu so it never crosses the right edge of a narrow pane', () => {
    const {position, leftOrRight} = computeContextMenuStyle({x: 100, y: 430}, narrowWindow, 1);
    expect(leftOrRight).toBe('left');
    const left = position.left as number;
    const maxWidth = position.maxWidth as number;
    expect(left + maxWidth).toBeLessThanOrEqual(narrowWindow.innerWidth);
  });

  it('still clamps the height to the viewport', () => {
    const {position, topOrBottom} = computeContextMenuStyle({x: 355, y: 430}, narrowWindow, 1);
    expect(topOrBottom).toBe('top');
    expect(position.maxHeight).toBe(narrowWindow.innerHeight - (position.top as number));
  });

  it('accounts for the zoom level when clamping to the viewport', () => {
    // Click coordinates are already divided by zoom (see useContextMenu) and the
    // window size is divided here too, so the clamp is computed in the same space.
    const zoom = 2;
    const {position} = computeContextMenuStyle(
      {x: 355, y: 430},
      {innerWidth: 920, innerHeight: 1800},
      zoom,
    );
    const anchor = (position.right as number | undefined) ?? (position.left as number);
    expect((position.maxWidth as number) + anchor).toBeLessThanOrEqual(920 / zoom);
  });
});

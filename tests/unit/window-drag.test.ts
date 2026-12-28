import { describe, expect, it, vi } from 'vitest';
import { windowDragHandlers } from '../../src/frontend/react/bridge/window-drag';
import type { DragRegionEvent } from '../../src/frontend/react/bridge/window-drag';

const bar = { name: 'title bar' };
const button = { name: 'window control' };

function press(overrides: Partial<DragRegionEvent> = {}) {
  const preventDefault = vi.fn();
  const event: DragRegionEvent = {
    button: 0,
    detail: 1,
    target: bar,
    currentTarget: bar,
    clientX: 100,
    clientY: 12,
    preventDefault,
    ...overrides,
  };
  return { event, preventDefault };
}

function fixture(mac: boolean) {
  const toggleMaximize = vi.fn();
  const startDragging = vi.fn();
  return { ...windowDragHandlers({ mac, toggleMaximize, startDragging }), toggleMaximize, startDragging };
}

describe('window drag region', () => {
  it('moves the window on a primary press on the bar itself', () => {
    const { onMouseDown, startDragging, toggleMaximize } = fixture(false);
    const { event, preventDefault } = press();
    onMouseDown(event);
    expect(startDragging).toHaveBeenCalledTimes(1);
    expect(preventDefault).toHaveBeenCalledTimes(1);
    expect(toggleMaximize).not.toHaveBeenCalled();
  });

  it('leaves presses on children and other buttons alone', () => {
    const { onMouseDown, onMouseUp, startDragging, toggleMaximize } = fixture(false);
    for (const overrides of [{ target: button }, { button: 1 }, { button: 2 }, { detail: 3 }]) {
      const { event, preventDefault } = press(overrides);
      onMouseDown(event);
      onMouseUp(event);
      expect(preventDefault).not.toHaveBeenCalled();
    }
    const { event } = press({ target: button, detail: 2 });
    onMouseDown(event);
    onMouseUp(event);
    expect(startDragging).not.toHaveBeenCalled();
    expect(toggleMaximize).not.toHaveBeenCalled();
  });

  it('maximizes or restores through the window command on a double click', () => {
    const { onMouseDown, onMouseUp, startDragging, toggleMaximize } = fixture(false);
    onMouseDown(press().event);
    onMouseUp(press().event);
    const second = press({ detail: 2 });
    onMouseDown(second.event);
    expect(toggleMaximize).toHaveBeenCalledTimes(1);
    expect(second.preventDefault).toHaveBeenCalledTimes(1);
    onMouseUp(second.event);
    expect(toggleMaximize).toHaveBeenCalledTimes(1);
    // Only the first press started a move.
    expect(startDragging).toHaveBeenCalledTimes(1);
  });

  it('waits for the release on macOS and gives up when the pointer moved', () => {
    const { onMouseDown, onMouseUp, toggleMaximize } = fixture(true);
    onMouseDown(press({ detail: 2 }).event);
    expect(toggleMaximize).not.toHaveBeenCalled();
    onMouseUp(press({ detail: 2 }).event);
    expect(toggleMaximize).toHaveBeenCalledTimes(1);

    onMouseDown(press({ detail: 2 }).event);
    onMouseUp(press({ detail: 2, clientX: 140 }).event);
    expect(toggleMaximize).toHaveBeenCalledTimes(1);
    // A release without the press that armed it does nothing.
    onMouseUp(press({ detail: 2 }).event);
    expect(toggleMaximize).toHaveBeenCalledTimes(1);
    // Nor does a release over a child of the bar.
    onMouseDown(press({ detail: 2 }).event);
    onMouseUp(press({ detail: 2, target: button }).event);
    expect(toggleMaximize).toHaveBeenCalledTimes(1);
  });
});

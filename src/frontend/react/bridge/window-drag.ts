import { isTauri } from '@tauri-apps/api/core';
import { getCurrentWindow } from '@tauri-apps/api/window';

/** The parts of a mouse event the drag region reads. React and DOM mouse events both fit. */
export interface DragRegionEvent {
  readonly button: number;
  /** The click count: 1 for a press, 2 for the second press of a double click. */
  readonly detail: number;
  readonly target: unknown;
  readonly currentTarget: unknown;
  readonly clientX: number;
  readonly clientY: number;
  preventDefault(): void;
}

export interface WindowDragOptions {
  /** macOS maximizes on release, so that moving the pointer cancels the double click. */
  readonly mac: boolean;
  /** Runs the existing `window:command` request; the renderer never maximizes the window itself. */
  readonly toggleMaximize: () => void;
  /** Hands the pointer to the window manager. Defaults to the Tauri window of this document. */
  readonly startDragging?: () => void;
}

function startNativeDrag(): void {
  if (!isTauri()) return;
  // A refused or failed drag leaves the window where it is; there is nothing to report.
  void getCurrentWindow()
    .startDragging()
    .catch(() => undefined);
}

/**
 * Mouse handlers that make an element a window drag region, replacing `-webkit-app-region: drag`.
 *
 * Only a press on the element itself counts. Its interactive children (the menu bar, the window
 * controls, a menu portalled out of it) are therefore not draggable, exactly as their `no-drag`
 * regions were, while the title text lets the pointer through to the bar. A single press moves the
 * window and a double click maximizes or restores it.
 */
export function windowDragHandlers(options: WindowDragOptions) {
  const startDragging = options.startDragging ?? startNativeDrag;
  let armed: { readonly x: number; readonly y: number } | undefined;

  const onBar = (event: DragRegionEvent) => event.button === 0 && event.target === event.currentTarget;

  return {
    onMouseDown(event: DragRegionEvent): void {
      armed = undefined;
      if (!onBar(event)) return;
      if (event.detail === 1) {
        // Keep the press from starting a text selection before the window manager takes over.
        event.preventDefault();
        startDragging();
      } else if (event.detail === 2) {
        if (options.mac) armed = { x: event.clientX, y: event.clientY };
        else {
          event.preventDefault();
          options.toggleMaximize();
        }
      }
    },
    onMouseUp(event: DragRegionEvent): void {
      const press = armed;
      armed = undefined;
      if (!press || !onBar(event) || event.detail !== 2) return;
      if (event.clientX === press.x && event.clientY === press.y) options.toggleMaximize();
    },
  };
}

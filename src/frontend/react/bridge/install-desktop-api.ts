import { isTauri } from '@tauri-apps/api/core';
import { createDesktopApi } from './create-desktop-api';
import { createTauriTransport, currentWindowBindings } from './tauri-transport';

function freeze<Value extends object>(value: Value): Value {
  for (const member of Object.values(value)) {
    if (typeof member === 'object' && member !== null) freeze(member);
  }
  return Object.freeze(value);
}

/**
 * Publishes the desktop API as `window.desktop`, where the renderer has always found it.
 *
 * The Electron preload script used to do this from an isolated world. In the Tauri shell the same
 * validated API object is built here, in the page, on top of the shell's single `ipc` command. It is
 * installed once, before any component is imported, and cannot be replaced afterwards.
 */
export function installDesktopApi(): void {
  if (window.desktop !== undefined || !isTauri()) return;
  Object.defineProperty(window, 'desktop', {
    value: freeze(createDesktopApi(createTauriTransport(currentWindowBindings()))),
    enumerable: true,
    writable: false,
    configurable: false,
  });
}

installDesktopApi();

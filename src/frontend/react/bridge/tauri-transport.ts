import { invoke } from '@tauri-apps/api/core';
import { getCurrentWebviewWindow } from '@tauri-apps/api/webviewWindow';
import type { IpcTransport } from './create-desktop-api';

type TransportListener = Parameters<IpcTransport['on']>[1];

/** The two Tauri functions the transport is built on. Tests substitute them. */
export interface TauriBindings {
  /** Calls a Tauri command. The shell exposes exactly one, `ipc`. */
  invoke(command: string, args: Record<string, unknown>): Promise<unknown>;
  /** Starts listening for an event sent to this window. Resolves to the function that stops it. */
  listen(channel: string, handler: (event: { readonly payload: unknown }) => void): Promise<() => void>;
}

interface Registration {
  /** Cleared by `removeListener`. An inactive registration never calls its listener again. */
  active: boolean;
  /** Present once Tauri has confirmed the subscription. */
  stop?: () => void;
}

/** The name of the shell's only command. Every request goes through it with its channel name. */
export const ipcCommand = 'ipc';

/**
 * Adapts Tauri's asynchronous event subscription to the synchronous `on`/`removeListener` pair the
 * desktop API is written against.
 *
 * Cleanup is exact. A listener removed before its subscription is confirmed is unsubscribed as soon as
 * the confirmation arrives and receives nothing in between; removing a listener that is not registered
 * does nothing; and a listener registered twice is delivered twice and has to be removed twice, as with
 * an event emitter.
 *
 * A request waits for the subscriptions that are still being set up. A page that subscribes and asks for
 * the present state therefore gets a state from after it began to listen: an event sent before that is in
 * the answer, and none is lost between the two.
 */
export function createTauriTransport(bindings: TauriBindings): IpcTransport {
  const registrations = new Map<string, Map<TransportListener, Registration[]>>();
  const pending = new Set<Promise<void>>();

  const forget = (channel: string, listener: TransportListener, registration: Registration) => {
    const listeners = registrations.get(channel);
    const entries = listeners?.get(listener);
    if (!listeners || !entries) return;
    const index = entries.indexOf(registration);
    if (index >= 0) entries.splice(index, 1);
    if (!entries.length) listeners.delete(listener);
    if (!listeners.size) registrations.delete(channel);
  };

  return {
    async invoke(channel, payload) {
      if (pending.size) await Promise.all(pending);
      return bindings.invoke(ipcCommand, { channel, payload });
    },
    on(channel, listener) {
      const registration: Registration = { active: true };
      let listeners = registrations.get(channel);
      if (!listeners) {
        listeners = new Map();
        registrations.set(channel, listeners);
      }
      const entries = listeners.get(listener);
      if (entries) entries.push(registration);
      else listeners.set(listener, [registration]);

      // `Promise.resolve().then` also turns a synchronous failure of `listen` into a rejection.
      const subscription = Promise.resolve()
        .then(() =>
          bindings.listen(channel, (event) => {
            if (registration.active) listener(event, event.payload);
          }),
        )
        .then(
          (stop) => {
            // Removed while the subscription was still being set up: release it now.
            if (registration.active) registration.stop = stop;
            else stop();
          },
          () => {
            // The subscription could not be created, so there is nothing to release later.
            registration.active = false;
            forget(channel, listener, registration);
          },
        )
        .finally(() => pending.delete(subscription));
      pending.add(subscription);
    },
    removeListener(channel, listener) {
      const registration = registrations.get(channel)?.get(listener)?.at(-1);
      if (!registration) return;
      registration.active = false;
      forget(channel, listener, registration);
      const stop = registration.stop;
      delete registration.stop;
      stop?.();
    },
  };
}

/** The bindings of the window this document runs in. Events are scoped to that window alone. */
export function currentWindowBindings(): TauriBindings {
  const current = getCurrentWebviewWindow();
  return {
    invoke: (command, args) => invoke(command, args),
    listen: (channel, handler) => current.listen(channel, handler),
  };
}

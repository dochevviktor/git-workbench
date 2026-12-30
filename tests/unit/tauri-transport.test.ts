import { beforeEach, describe, expect, it, vi } from 'vitest';
import { createDesktopApi } from '../../src/frontend/react/bridge/create-desktop-api';
import {
  createTauriTransport,
  currentWindowBindings,
  ipcCommand,
} from '../../src/frontend/react/bridge/tauri-transport';
import type { TauriBindings } from '../../src/frontend/react/bridge/tauri-transport';
import { events } from '../../src/common/ipc/contracts';

const tauri = vi.hoisted(() => ({
  invoke: vi.fn(),
  windowListen: vi.fn(),
  getCurrentWebviewWindow: vi.fn(),
}));

vi.mock('@tauri-apps/api/core', () => ({ invoke: tauri.invoke, isTauri: () => true }));
vi.mock('@tauri-apps/api/webviewWindow', () => ({ getCurrentWebviewWindow: tauri.getCurrentWebviewWindow }));

type Handler = Parameters<TauriBindings['listen']>[1];

interface Subscription {
  readonly channel: string;
  readonly handler: Handler;
  readonly stop: ReturnType<typeof vi.fn<() => void>>;
  /** Tauri confirms the subscription. */
  confirm(): void;
  /** Tauri refuses the subscription. */
  refuse(): void;
}

/** Bindings whose subscriptions are confirmed by the test, like Tauri's asynchronous `listen`. */
function fakeTauri() {
  const subscriptions: Subscription[] = [];
  const invoke = vi.fn<TauriBindings['invoke']>().mockResolvedValue({ ok: true, value: null });
  const bindings: TauriBindings = {
    invoke,
    listen: (channel, handler) =>
      new Promise((resolve, reject) => {
        const stop = vi.fn<() => void>();
        subscriptions.push({
          channel,
          handler,
          stop,
          confirm: () => resolve(stop),
          refuse: () => reject(new Error('not allowed')),
        });
      }),
  };
  /** Subscriptions Tauri still holds: confirmed and not stopped. */
  const live = () => subscriptions.filter((subscription) => subscription.stop.mock.calls.length === 0);
  return { bindings, invoke, subscriptions, live };
}

/** Lets the promise chains of `on` run. */
const settle = async () => {
  for (let turn = 0; turn < 5; turn++) await Promise.resolve();
};

beforeEach(() => {
  tauri.invoke.mockReset();
  tauri.windowListen.mockReset();
  tauri.getCurrentWebviewWindow.mockReset();
  tauri.getCurrentWebviewWindow.mockReturnValue({ listen: tauri.windowListen });
});

describe('Tauri transport', () => {
  it('sends every request through the one command with its channel and payload', async () => {
    const { bindings, invoke } = fakeTauri();
    const transport = createTauriTransport(bindings);
    const envelope = { ok: false, error: { code: 'UNAVAILABLE', message: 'Not yet.' } };
    invoke.mockResolvedValueOnce(envelope);
    expect(await transport.invoke('workspace:open', { id: 'default', newWindow: false })).toBe(envelope);
    expect(invoke).toHaveBeenLastCalledWith('ipc', {
      channel: 'workspace:open',
      payload: { id: 'default', newWindow: false },
    });
    expect(ipcCommand).toBe('ipc');
    // A request without input carries no payload at all.
    await transport.invoke('app:get-info', undefined);
    expect(invoke).toHaveBeenLastCalledWith('ipc', { channel: 'app:get-info', payload: undefined });
    expect(JSON.parse(JSON.stringify(invoke.mock.lastCall?.[1]))).toEqual({ channel: 'app:get-info' });
    // A refusal by the shell rejects; the desktop API turns that into its own failure.
    invoke.mockRejectedValueOnce('ipc not allowed');
    await expect(transport.invoke('app:get-info', undefined)).rejects.toBe('ipc not allowed');
  });

  it('delivers events to a listener until it is removed, and stops the subscription once', async () => {
    const { bindings, subscriptions, live } = fakeTauri();
    const transport = createTauriTransport(bindings);
    const listener = vi.fn();
    transport.on('window:state-changed', listener);
    await settle();
    expect(subscriptions).toHaveLength(1);
    const [subscription] = subscriptions;
    expect(subscription?.channel).toBe('window:state-changed');
    subscription?.confirm();
    await settle();

    const event = { payload: { maximized: true, focused: true, fullScreen: false } };
    subscription?.handler(event);
    expect(listener).toHaveBeenCalledTimes(1);
    expect(listener).toHaveBeenLastCalledWith(event, event.payload);

    transport.removeListener('window:state-changed', listener);
    expect(subscription?.stop).toHaveBeenCalledTimes(1);
    expect(live()).toHaveLength(0);
    // An event Tauri had already queued for the stopped subscription is not delivered.
    subscription?.handler(event);
    expect(listener).toHaveBeenCalledTimes(1);
    // Removing again, or removing something that was never registered, does nothing.
    transport.removeListener('window:state-changed', listener);
    transport.removeListener('window:state-changed', vi.fn());
    transport.removeListener('repository:activated', listener);
    expect(subscription?.stop).toHaveBeenCalledTimes(1);
  });

  it('stops a subscription that was removed before Tauri confirmed it, without delivering anything', async () => {
    const { bindings, subscriptions, live } = fakeTauri();
    const transport = createTauriTransport(bindings);
    const listener = vi.fn();
    transport.on('repository:activated', listener);
    await settle();
    const [subscription] = subscriptions;
    transport.removeListener('repository:activated', listener);
    // Still unconfirmed: there is nothing to stop yet, and nothing may be delivered.
    expect(subscription?.stop).not.toHaveBeenCalled();
    subscription?.handler({ payload: 'early' });
    expect(listener).not.toHaveBeenCalled();

    subscription?.confirm();
    await settle();
    expect(subscription?.stop).toHaveBeenCalledTimes(1);
    expect(live()).toHaveLength(0);
    subscription?.handler({ payload: 'late' });
    expect(listener).not.toHaveBeenCalled();
    // The late confirmation left nothing behind that a second removal could stop again.
    transport.removeListener('repository:activated', listener);
    expect(subscription?.stop).toHaveBeenCalledTimes(1);
  });

  it('keeps exactly one subscription across a strict-mode double mount', async () => {
    const { bindings, subscriptions, live } = fakeTauri();
    const transport = createTauriTransport(bindings);
    const listener = vi.fn();
    // Mount, unmount and mount again in one tick, with the same listener.
    transport.on('workspace:changed', listener);
    transport.removeListener('workspace:changed', listener);
    transport.on('workspace:changed', listener);
    await settle();
    expect(subscriptions).toHaveLength(2);
    // Tauri may confirm them in either order.
    subscriptions[1]?.confirm();
    subscriptions[0]?.confirm();
    await settle();
    expect(subscriptions[0]?.stop).toHaveBeenCalledTimes(1);
    expect(subscriptions[1]?.stop).not.toHaveBeenCalled();
    expect(live()).toHaveLength(1);

    subscriptions[0]?.handler({ payload: 1 });
    expect(listener).not.toHaveBeenCalled();
    subscriptions[1]?.handler({ payload: 2 });
    expect(listener).toHaveBeenCalledTimes(1);
    expect(listener).toHaveBeenLastCalledWith({ payload: 2 }, 2);

    transport.removeListener('workspace:changed', listener);
    expect(live()).toHaveLength(0);
    for (const subscription of subscriptions) expect(subscription.stop).toHaveBeenCalledTimes(1);
  });

  it('treats a listener registered twice like an event emitter does', async () => {
    const { bindings, subscriptions, live } = fakeTauri();
    const transport = createTauriTransport(bindings);
    const listener = vi.fn();
    transport.on('settings:changed', listener);
    transport.on('settings:changed', listener);
    await settle();
    for (const subscription of subscriptions) subscription.confirm();
    await settle();
    for (const subscription of subscriptions) subscription.handler({ payload: null });
    expect(listener).toHaveBeenCalledTimes(2);

    // The registration made last is removed first.
    transport.removeListener('settings:changed', listener);
    expect(subscriptions[1]?.stop).toHaveBeenCalledTimes(1);
    expect(subscriptions[0]?.stop).not.toHaveBeenCalled();
    transport.removeListener('settings:changed', listener);
    expect(live()).toHaveLength(0);
    transport.removeListener('settings:changed', listener);
    for (const subscription of subscriptions) expect(subscription.stop).toHaveBeenCalledTimes(1);
  });

  it('forgets a subscription Tauri refuses, whether it rejects or throws', async () => {
    const { bindings, subscriptions } = fakeTauri();
    const transport = createTauriTransport(bindings);
    const listener = vi.fn();
    transport.on('workspace:changed', listener);
    await settle();
    subscriptions[0]?.refuse();
    await settle();
    subscriptions[0]?.handler({ payload: null });
    expect(listener).not.toHaveBeenCalled();
    transport.removeListener('workspace:changed', listener);
    expect(subscriptions[0]?.stop).not.toHaveBeenCalled();

    const throwing = createTauriTransport({
      invoke: bindings.invoke,
      listen: () => {
        throw new Error('no window');
      },
    });
    expect(() => throwing.on('workspace:changed', listener)).not.toThrow();
    await settle();
    expect(() => throwing.removeListener('workspace:changed', listener)).not.toThrow();
  });

  it('asks for the present state only once the page listens', async () => {
    const { bindings, invoke, subscriptions } = fakeTauri();
    const api = createDesktopApi(createTauriTransport(bindings), 1_000);
    // The order in which a page subscribes and asks does not matter within one tick.
    api.window.onStateChanged(vi.fn());
    const answer = api.window.getState();
    api.settings.onChanged(vi.fn());
    await settle();
    subscriptions[0]?.confirm();
    await settle();
    expect(invoke).not.toHaveBeenCalled();
    // A subscription that Tauri refuses does not hold a request back for ever.
    subscriptions[1]?.refuse();
    await answer;
    expect(invoke).toHaveBeenCalledTimes(1);
    await api.window.getState();
    expect(invoke).toHaveBeenCalledTimes(2);
  });

  it('keeps channels and listeners apart', async () => {
    const { bindings, subscriptions } = fakeTauri();
    const transport = createTauriTransport(bindings);
    const first = vi.fn();
    const second = vi.fn();
    transport.on('workspace:changed', first);
    transport.on('settings:changed', second);
    await settle();
    for (const subscription of subscriptions) subscription.confirm();
    await settle();
    transport.removeListener('settings:changed', first);
    transport.removeListener('workspace:changed', second);
    for (const subscription of subscriptions) expect(subscription.stop).not.toHaveBeenCalled();
    transport.removeListener('workspace:changed', first);
    expect(subscriptions[0]?.stop).toHaveBeenCalledTimes(1);
    expect(subscriptions[1]?.stop).not.toHaveBeenCalled();
  });

  it('gives the desktop API exact cleanup and validated payloads over Tauri events', async () => {
    const { bindings, subscriptions, live } = fakeTauri();
    const api = createDesktopApi(createTauriTransport(bindings), 100);
    for (let mount = 0; mount < 20; mount++) {
      const listener = vi.fn();
      const release = api.window.onStateChanged(listener);
      await settle();
      const subscription = subscriptions.at(-1);
      expect(subscription?.channel).toBe(events.windowStateChanged.channel);
      subscription?.confirm();
      await settle();
      subscription?.handler({ payload: { maximized: false, focused: true, fullScreen: false } });
      subscription?.handler({ payload: { maximized: 'no' } });
      expect(listener).toHaveBeenCalledTimes(1);
      expect(listener).toHaveBeenLastCalledWith({ maximized: false, focused: true, fullScreen: false });
      release();
      release();
      expect(live()).toHaveLength(0);
      subscription?.handler({ payload: { maximized: true, focused: true, fullScreen: false } });
      expect(listener).toHaveBeenCalledTimes(1);
    }
    expect(subscriptions).toHaveLength(20);
  });

  it('turns a refused or failed command into the desktop API failure', async () => {
    const { bindings, invoke } = fakeTauri();
    const api = createDesktopApi(createTauriTransport(bindings), 100);
    invoke.mockRejectedValueOnce('ipc not allowed');
    expect(await api.app.getInfo()).toEqual({
      ok: false,
      error: { code: 'UNAVAILABLE', message: 'The application connection is unavailable.' },
    });
    invoke.mockResolvedValueOnce({
      ok: false,
      error: { code: 'FORBIDDEN', message: 'This window cannot make that request.' },
    });
    expect(await api.window.getState()).toEqual({
      ok: false,
      error: { code: 'FORBIDDEN', message: 'This window cannot make that request.' },
    });
  });
});

describe('Tauri bindings of the current window', () => {
  it('invokes through the core API and listens on this window only', async () => {
    const stop = vi.fn();
    tauri.windowListen.mockResolvedValue(stop);
    tauri.invoke.mockResolvedValue({ ok: true, value: null });
    const bindings = currentWindowBindings();
    expect(tauri.getCurrentWebviewWindow).toHaveBeenCalledTimes(1);

    expect(await bindings.invoke('ipc', { channel: 'app:get-info' })).toEqual({ ok: true, value: null });
    expect(tauri.invoke).toHaveBeenCalledWith('ipc', { channel: 'app:get-info' });

    const handler = vi.fn();
    expect(await bindings.listen('window:state-changed', handler)).toBe(stop);
    expect(tauri.windowListen).toHaveBeenCalledWith('window:state-changed', handler);
  });
});

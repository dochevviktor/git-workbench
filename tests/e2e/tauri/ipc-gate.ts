import { randomUUID } from 'node:crypto';
import { expect } from '../support';
import type { Application } from '../support';

/**
 * Delays only selected IPC calls. The real handlers still validate and do the real work.
 *
 * The counterpart of `tests/e2e/ipc-gate.ts`, which wraps Electron's handlers in the main process:
 * here the test build of the shell holds the calls itself (`src-tauri/src/e2e/gate.rs`), asked over
 * the control channel. A gate holds nothing until it is paused.
 */
export async function installIpcGate(
  application: Application,
  rules: readonly { channel: string; phase: 'before' | 'after' }[],
) {
  const id = randomUUID();
  const control = application.control;
  await control.send('gate.install', { id, rules: [...rules] });
  return {
    pause: () => control.send('gate.pause', { id }),
    release: () => control.send('gate.release', { id }),
    /** How many calls are, or were, held since the last pause. */
    entered: async () => Number(await control.send('gate.entered', { id })),
    wait: () =>
      expect.poll(async () => Number(await control.send('gate.entered', { id }))).toBeGreaterThan(0),
    dispose: () =>
      control.closed ? Promise.resolve() : control.send('gate.dispose', { id }).then(() => undefined),
  };
}

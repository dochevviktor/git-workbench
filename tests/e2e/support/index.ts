/**
 * What an end-to-end test imports: `test`, `expect` and `launch`.
 *
 * A test file written against this module runs on both targets. Which one is decided by the
 * Playwright project (`playwright.config.ts`, switched by `GW_E2E_TARGET`):
 *
 * - `electron`: `launch` is Playwright's `_electron.launch`, and the pages and locators are
 *   Playwright's own objects.
 * - `tauri`: `launch` starts the Tauri binary on the private headless desktop through WebDriver,
 *   and the pages and locators are those of `tauri-page.ts`, typed as Playwright's.
 *
 * `expect` is Playwright's in both cases. Every application a test launches is closed when the
 * test ends, and a failed test keeps a picture and the document of every window, the windows'
 * consoles and the application's output in its output directory.
 */

import { spawn } from 'node:child_process';
import { mkdir, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { _electron as electron, expect, test as base } from '@playwright/test';
import type { ElectronApplication, Page, TestInfo } from '@playwright/test';
import type { AskedDialog, ControlConnection, DialogRule, OpenedTarget, WindowInfo } from './control.ts';
import { electronDesktop } from './electron-desktop.ts';
import { FakeHttpServer } from './fake-http.ts';
import type { FakeHttpAnswer, FakeHttpRequest, SentHttpRequest } from './fake-http.ts';
import { isRunning, privateEnvironment, ProcessGroup, startDesktop } from './headless-desktop.ts';
import type { Desktop } from './headless-desktop.ts';
import { UnsupportedError } from './progress.ts';
import { TauriApplication } from './tauri-app.ts';
import type { TauriPage } from './tauri-page.ts';
import type { TauriRun } from './tauri-app.ts';

export type Target = 'electron' | 'tauri';

export { expect };
export type { AskedDialog, DialogRule, FakeHttpRequest, OpenedTarget, SentHttpRequest, WindowInfo };

const repository = resolve(import.meta.dirname, '../../..');

/** The Tauri binary the suite drives. `scripts/e2e.ts` builds it and may name another. */
export function tauriBinary(): string {
  return process.env.GW_E2E_TAURI_BINARY ?? join(repository, 'src-tauri/target/e2e/debug/git-workbench');
}

/** The shell on its scripted backend (`src-tauri/examples/shell-harness.rs`), for shell-only cases. */
export function shellHarnessBinary(): string {
  return (
    process.env.GW_E2E_SHELL_HARNESS ?? join(repository, 'src-tauri/target/e2e/debug/examples/shell-harness')
  );
}

/**
 * The desktop around the application, as a test scripts and inspects it: native dialogs, what was
 * handed to the system, the clipboard, the windows. Under Tauri this is the control channel of the
 * test build; under Electron the same calls are answered by doubles in the main process.
 */
export interface DesktopDouble {
  /** Adds rules that answer native dialogs. Without a matching rule a dialog is cancelled. */
  scriptDialogs(rules: DialogRule[]): Promise<void>;
  /** Every native dialog asked so far, with its answer. */
  dialogsAsked(): Promise<AskedDialog[]>;
  /** Links and folders handed to the system: recorded, never opened. */
  opened(): Promise<OpenedTarget[]>;
  readClipboard(): Promise<string>;
  writeClipboard(text: string): Promise<void>;
  /** The application's windows as the system reports them. */
  windows(): Promise<WindowInfo[]>;
  /** Zooms the page of a window (the oldest one without `page`). The application does not remember it. */
  setZoom(factor: number, page?: Page): Promise<void>;
}

export interface LaunchOptions {
  /** The profile directory of this launch. */
  profile: string;
  /** Arguments after the standard ones: repositories to open, for one. */
  args?: readonly string[];
  /** Added to the environment the application gets. */
  env?: Record<string, string | undefined>;
  /**
   * Tauri only: the double of the system's credential store at the start. `key` is what it holds
   * (base64 of 32 bytes; give two launches the same one and the second reads what the first saved),
   * `failure` makes it fail until `secrets.set-failure` says otherwise. Without either it is a
   * working store without a key.
   */
  credentialStore?: { key?: string; failure?: 'unreachable' | 'denied' | 'invalid-key' };
  /** Tauri only: another binary than the application, such as {@link shellHarnessBinary}. */
  binary?: string;
}

export interface Application {
  readonly target: Target;
  firstWindow(): Promise<Page>;
  windows(): Page[];
  /** Resolves with the next window the application opens. */
  waitForWindow(options?: { timeout?: number }): Promise<Page>;
  close(): Promise<void>;
  /** Tauri only: the label of a window, by which the commands of {@link control} name it. */
  labelOf(page: Page): Promise<string>;
  readonly desktop: DesktopDouble;
  /**
   * The control channel of the Tauri test build, for what {@link DesktopDouble} does not cover:
   * window commands and bounds, zoom, theme, IPC gates, the HTTP route, the secret store.
   * Throws under Electron.
   */
  readonly control: ControlConnection;
  /** Playwright's application object. Throws under Tauri: there is no main process to evaluate in. */
  readonly electron: ElectronApplication;
  /** The Tauri application object (process, exit status, output). Throws under Electron. */
  readonly tauri: TauriApplication;
}

interface WorkerTauri {
  readonly group: ProcessGroup;
  readonly desktop: Desktop;
}

interface Running {
  readonly target: Target;
  readonly tauri: WorkerTauri | undefined;
  readonly testInfo: TestInfo;
  readonly started: number;
  readonly applications: {
    application: Application;
    evidence: (directory: string, prefix: string) => Promise<string[]>;
  }[];
  readonly servers: FakeHttpServer[];
  tearingDown: boolean;
}

let running: Running | undefined;

function current(): Running {
  if (!running)
    throw new Error(
      'launch() was called outside a test of tests/e2e/support. Import `test` from ./support, not from @playwright/test.',
    );
  return running;
}

/** Leaves the last moments of the test to its own failure message instead of the runner's timeout. */
const closingMargin = 1500;

function ceilingOf(state: Running): number {
  if (state.tearingDown) return Date.now() + 20_000;
  const { timeout } = state.testInfo;
  return timeout > 0 ? state.started + timeout - closingMargin : Number.MAX_SAFE_INTEGER;
}

/** The environment Electron gets on Linux: no display at all, as `launch-options.ts` runs it. */
function electronEnvironment(extra: Record<string, string | undefined>): Record<string, string> {
  const environment: Record<string, string> = {};
  for (const [key, value] of Object.entries({ ...process.env, ELECTRON_RENDERER_URL: '', ...extra })) {
    if (value === undefined) continue;
    if (
      process.platform === 'linux' &&
      !process.env.ELECTRON_TEST_OZONE_PLATFORM &&
      ['DISPLAY', 'WAYLAND_DISPLAY'].includes(key)
    )
      continue;
    environment[key] = value;
  }
  return environment;
}

async function launchElectron(state: Running, options: LaunchOptions): Promise<Application> {
  const executablePath = process.env.ELECTRON_TEST_EXECUTABLE;
  const ozone = process.env.ELECTRON_TEST_OZONE_PLATFORM ?? 'headless';
  const application = await electron.launch({
    chromiumSandbox: true,
    ...(executablePath ? { executablePath } : {}),
    args: [
      ...(executablePath ? [] : ['.']),
      `--user-data-dir=${options.profile}`,
      ...(process.platform === 'linux'
        ? [
            `--ozone-platform=${ozone}`,
            ...(ozone === 'headless' || process.env.ELECTRON_TEST_DISABLE_GPU ? ['--disable-gpu'] : []),
          ]
        : []),
      ...(options.args ?? []),
    ],
    env: electronEnvironment(options.env ?? {}),
  });
  const wrapped: Application = {
    target: 'electron',
    firstWindow: () => application.firstWindow(),
    windows: () => application.windows(),
    waitForWindow: (waitOptions) => application.waitForEvent('window', waitOptions),
    close: () => application.close(),
    labelOf: () => {
      throw new UnsupportedError('A window has a label only when the target is Tauri.');
    },
    desktop: electronDesktop(application),
    get control(): ControlConnection {
      throw new UnsupportedError(
        'application.control is the control channel of the Tauri test build. Under Electron use application.electron.evaluate(...).',
      );
    },
    electron: application,
    get tauri(): TauriApplication {
      throw new UnsupportedError('application.tauri exists only when the target is Tauri.');
    },
  };
  state.applications.push({ application: wrapped, evidence: () => Promise.resolve([]) });
  return wrapped;
}

function tauriRun(state: Running): TauriRun {
  if (!state.tauri) throw new Error('The private desktop of the Tauri target was not started.');
  return {
    group: state.tauri.group,
    desktop: state.tauri.desktop,
    binary: tauriBinary(),
    ceiling: () => ceilingOf(state),
    annotate: (type, description) => {
      if (!state.testInfo.annotations.some((note) => note.type === type && note.description === description))
        state.testInfo.annotations.push({ type, description });
    },
  };
}

async function launchTauri(state: Running, options: LaunchOptions): Promise<Application> {
  const { credentialStore, ...rest } = options;
  const application = await TauriApplication.launch(tauriRun(state), {
    ...rest,
    env: {
      ...options.env,
      GIT_WORKBENCH_E2E_SECRET_KEY: credentialStore?.key,
      GIT_WORKBENCH_E2E_SECRET_FAILURE: credentialStore?.failure,
    },
  });
  const control = application.control;
  const wrapped: Application = {
    target: 'tauri',
    // The pages are typed as Playwright's: tests are written once, against Playwright's types.
    firstWindow: () => application.firstWindow() as unknown as Promise<Page>,
    windows: () => application.windows() as unknown as Page[],
    waitForWindow: (waitOptions) =>
      application.waitForEvent('window', waitOptions) as unknown as Promise<Page>,
    close: () => application.close(),
    labelOf: (page) => application.labelOf(page as unknown as TauriPage),
    desktop: {
      scriptDialogs: (rules) => control.scriptDialogs(rules),
      dialogsAsked: () => control.dialogsAsked(),
      opened: () => control.opened(),
      readClipboard: () => control.readClipboard(),
      writeClipboard: (text) => control.writeClipboard(text),
      windows: () => control.windows(),
      setZoom: async (factor, page) => {
        const subject = (page as unknown as TauriPage | undefined) ?? (await application.firstWindow());
        await control.setZoom(factor, await application.labelOf(subject));
      },
    },
    control,
    get electron(): ElectronApplication {
      throw new UnsupportedError(
        "application.electron is Playwright's Electron application. The Tauri application has no main process to evaluate in: use application.desktop or application.control.",
      );
    },
    tauri: application,
  };
  state.applications.push({
    application: wrapped,
    evidence: (directory, prefix) => application.evidence(directory, prefix),
  });
  return wrapped;
}

/** Starts the application under test on the target of the running project. */
export function launch(options: LaunchOptions): Promise<Application> {
  const state = current();
  return state.target === 'tauri' ? launchTauri(state, options) : launchElectron(state, options);
}

/**
 * Answers every HTTP request of the application's backend from the test, as the Electron tests did
 * by replacing `fetch`. See `fake-http.ts`. The server is closed when the test ends; an application
 * that is started again needs its own call.
 */
export async function fakeHttp(application: Application, answer: FakeHttpAnswer): Promise<FakeHttpServer> {
  const server = await FakeHttpServer.start(application.control, answer);
  current().servers.push(server);
  return server;
}

/** The target the running test drives. */
export function target(): Target {
  return current().target;
}

export interface SecondLaunch {
  /** The exit status of the second process, `null` if a signal ended it. */
  readonly exited: Promise<number | null>;
  readonly output: () => string;
}

/**
 * Starts the application a second time on a profile that is in use, as a user does who opens a
 * repository from a file manager. The second process hands its arguments to the first and ends.
 * It is not driven: it shows no window of its own. `cwd` is the directory it is started in, which
 * relative paths among the arguments refer to.
 */
export function launchSecondInstance(options: LaunchOptions & { cwd?: string }): SecondLaunch {
  const state = current();
  let output = '';
  const collect = (chunk: Buffer) => (output += chunk.toString('utf8'));
  if (state.target === 'electron') {
    const executablePath = process.env.ELECTRON_TEST_EXECUTABLE;
    const electronBinary = executablePath ?? join(repository, 'node_modules/.bin/electron');
    const child = spawn(
      electronBinary,
      [
        ...(executablePath ? [] : [repository]),
        `--user-data-dir=${options.profile}`,
        ...(process.platform === 'linux' ? ['--ozone-platform=headless', '--disable-gpu'] : []),
        ...(options.args ?? []),
      ],
      {
        cwd: options.cwd ?? repository,
        env: electronEnvironment(options.env ?? {}),
        stdio: ['ignore', 'pipe', 'pipe'],
      },
    );
    child.stdout.on('data', collect);
    child.stderr.on('data', collect);
    return { exited: new Promise((done) => child.once('exit', (code) => done(code))), output: () => output };
  }
  const run = tauriRun(state);
  const started = run.group.start(
    `second-launch-${Date.now()}`,
    options.binary ?? run.binary,
    [`--user-data-dir=${options.profile}`, ...(options.args ?? [])],
    privateEnvironment(run.desktop.display, run.desktop.bus, options.env ?? {}),
    options.cwd,
  );
  started.child.stdout?.on('data', collect);
  started.child.stderr?.on('data', collect);
  return {
    exited: new Promise((done) => started.child.once('exit', (code) => done(code))),
    output: () => output,
  };
}

interface WorkerFixtures {
  /** Which application the tests drive. Set per project in `playwright.config.ts`. */
  target: Target;
  tauriDesktop: WorkerTauri | undefined;
}

interface TestFixtures {
  applicationsOfTheTest: undefined;
}

export const test = base.extend<TestFixtures, WorkerFixtures>({
  target: ['electron', { option: true, scope: 'worker' }],

  // One private desktop per worker: its own session bus and its own headless compositor. Nothing
  // of it is visible on the desktop the run was started from.
  tauriDesktop: [
    async ({ target: selected }, use) => {
      if (selected !== 'tauri') {
        await use(undefined);
        return;
      }
      const group = new ProcessGroup();
      group.startReaper();
      let mine: number[];
      try {
        // Larger than any window a test asks for, so that the compositor never maximizes one.
        const desktop = await startDesktop(group, { monitor: process.env.GW_E2E_MONITOR ?? '2560x1600' });
        await use({ group, desktop });
      } finally {
        mine = group.survivors();
        await group.stopAll();
      }
      const left = mine.filter(isRunning);
      if (left.length) throw new Error(`Processes of the test desktop are still running: ${left.join(', ')}`);
    },
    { scope: 'worker' },
  ],

  applicationsOfTheTest: [
    async ({ target: selected, tauriDesktop }, use, testInfo) => {
      const state: Running = {
        target: selected,
        tauri: tauriDesktop,
        testInfo,
        started: Date.now(),
        applications: [],
        servers: [],
        tearingDown: false,
      };
      running = state;
      try {
        await use(undefined);
      } finally {
        state.tearingDown = true;
        const failed = testInfo.status !== testInfo.expectedStatus;
        const traffic = state.servers.flatMap((server) => server.log);
        if (failed && traffic.length) {
          const file = join(testInfo.outputDir, 'failure-http.log');
          await mkdir(testInfo.outputDir, { recursive: true });
          await writeFile(file, `${traffic.join('\n')}\n`);
          await testInfo.attach('failure-http.log', { path: file }).catch(() => undefined);
        }
        let index = 0;
        for (const { application, evidence } of state.applications) {
          index += 1;
          if (failed) {
            const files = await evidence(testInfo.outputDir, `failure-application-${index}`).catch(() => []);
            for (const file of files)
              await testInfo
                .attach(file.slice(testInfo.outputDir.length + 1), { path: file })
                .catch(() => undefined);
          }
          // Whatever the test left open is closed here, so that no run leaves a process behind.
          await application.close().catch(() => undefined);
        }
        for (const server of state.servers) await server.close();
        if (running === state) running = undefined;
      }
    },
    { auto: true },
  ],
});

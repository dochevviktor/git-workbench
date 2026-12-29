/**
 * The Tauri application under test: started on the private desktop through a WebDriver server of
 * its own, with the control channel connected, and stopped again by process id.
 *
 * It answers to what tests use of Playwright's `ElectronApplication` (`firstWindow`, `windows`,
 * `waitForEvent('window')`, `close`, `process`), and adds `control`, the replacement for reaching
 * into Electron's main process.
 */

import { existsSync, readFileSync } from 'node:fs';
import { mkdir, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { ControlListener } from './control.ts';
import type { ControlConnection } from './control.ts';
import { descendantsOf, isRunning, startDriver, startTimeOf } from './headless-desktop.ts';
import type { Desktop, ProcessGroup, Started } from './headless-desktop.ts';
import { sleep, TargetClosedError, TimeoutError, UnsupportedError } from './progress.ts';
import { TauriPage } from './tauri-page.ts';
import type { PageOwner } from './tauri-page.ts';
import { WebDriverSession } from './webdriver.ts';
import type { WebDriverEndpoint } from './webdriver.ts';

export interface TauriLaunchOptions {
  /** The profile directory (`--user-data-dir`). */
  profile: string;
  /** Arguments after the profile: repositories to open, for one. */
  args?: readonly string[];
  /** Added to the environment of the private desktop. */
  env?: Record<string, string | undefined>;
  /** Another binary than the application, such as the shell on its scripted backend. */
  binary?: string;
  /** How long the first window and the control channel may take, in milliseconds. */
  timeout?: number;
}

/** What a launch needs from the run it is part of. */
export interface TauriRun {
  readonly group: ProcessGroup;
  readonly desktop: Desktop;
  /** The application binary, built with the `e2e` feature. */
  readonly binary: string;
  /** When the running test ends. */
  ceiling(): number;
  /** Notes on the running test that something was substituted. */
  annotate(type: string, description: string): void;
}

/**
 * How the binary is started and where the WebDriver server for it is. Linux: WebKitWebDriver
 * starts the binary named in `webkitgtk:browserOptions`. Windows would start `tauri-driver` (which
 * runs msedgedriver) and name the binary in `tauri:options`; see the notes in the report.
 */
function linuxEndpoint(
  base: string,
  binary: string,
  args: readonly string[],
  exitFile: string,
): WebDriverEndpoint {
  return {
    base,
    capabilities: {
      'webkitgtk:browserOptions': {
        // The server is the parent of what it starts, so the exit status of the application is
        // not ours to read. A shell in between writes it down.
        binary: '/bin/sh',
        args: ['-c', 'file=$1; shift; "$@"; printf %s "$?" > "$file"', 'gw-e2e', exitFile, binary, ...args],
      },
      timeouts: { script: 180_000 },
    },
    quirks: { secondaryReleaseIsPrimary: true, pointerIgnoresZoom: true },
  };
}

let launches = 0;

interface Waiter {
  event: 'window' | 'close';
  predicate: ((payload: unknown) => boolean) | undefined;
  done: (payload: unknown) => void;
}

export interface ApplicationProcess {
  readonly pid: number;
  /** The exit status once the application has ended, as a shell reports it (128 + n for signal n). */
  readonly exitCode: number | null;
}

export interface ProcessMemory {
  readonly pid: number;
  /** The kernel's name of the program, cut off after 15 characters. */
  readonly name: string;
  readonly proportional: number;
  readonly private: number;
}

export class TauriApplication implements PageOwner {
  readonly session: WebDriverSession;
  /** The control channel of the test build: dialogs, opened links, clipboard, windows, HTTP. */
  readonly control: ControlConnection;
  readonly pid: number;
  private readonly run: TauriRun;
  private readonly driver: Started;
  private readonly exitFile: string;
  private readonly startTime: string;
  private readonly pages = new Map<string, TauriPage>();
  private readonly order: string[] = [];
  private readonly waiters = new Set<Waiter>();
  private readonly outputLines: string[] = [];
  private readonly unsubscribe: () => void;
  private polling = true;
  private readonly poller: Promise<void>;
  private closing: Promise<void> | undefined;
  private readonly labels = new WeakMap<TauriPage, string>();
  private kept: { name: string; content: string | Buffer }[] | undefined;

  private constructor(
    run: TauriRun,
    session: WebDriverSession,
    control: ControlConnection,
    driver: Started,
    exitFile: string,
    outputLines: string[],
    unsubscribe: () => void,
  ) {
    this.run = run;
    this.session = session;
    this.control = control;
    this.driver = driver;
    this.exitFile = exitFile;
    this.pid = control.hello.pid;
    this.startTime = startTimeOf(this.pid);
    this.outputLines = outputLines;
    this.unsubscribe = unsubscribe;
    this.poller = this.poll();
  }

  static async launch(run: TauriRun, options: TauriLaunchOptions): Promise<TauriApplication> {
    if (process.platform !== 'linux')
      throw new UnsupportedError('The Tauri end-to-end driver is implemented for Linux (WebKitWebDriver).');
    const binary = options.binary ?? run.binary;
    if (!existsSync(binary))
      throw new Error(
        `The application binary is missing: ${binary}. Run \`npm run test:e2e\`, which builds it.`,
      );
    launches += 1;
    const name = `application-${launches}`;
    const timeout = options.timeout ?? 30_000;
    const listener = await ControlListener.listen();
    const outputLines: string[] = [];
    const unsubscribe = run.group.onLine((source, line) => {
      if (source === name) outputLines.push(line);
    });
    const scratch = run.group.temporaryDirectory('gw-e2e-launch-');
    const exitFile = join(scratch, 'exit-status');
    let driver: Started | undefined;
    try {
      const automation = await startDriver(
        run.group,
        run.desktop,
        { ...options.env, ...listener.environment() },
        name,
      );
      driver = automation.driver;
      const args = [`--user-data-dir=${options.profile}`, '--enable-logging', ...(options.args ?? [])];
      const session = await WebDriverSession.create(
        linuxEndpoint(automation.base, binary, args, exitFile),
        timeout + 30_000,
      );
      const control = await listener.accept(timeout);
      run.group.watch(control.hello.pid);
      return new TauriApplication(run, session, control, driver, exitFile, outputLines, unsubscribe);
    } catch (error) {
      listener.close();
      unsubscribe();
      if (driver) await run.group.stop(driver);
      const output = outputLines.slice(-30).join('\n');
      throw new Error(
        `The application did not start: ${error instanceof Error ? error.message : String(error)}${output ? `\nIts output:\n${output}` : ''}`,
        { cause: error },
      );
    }
  }

  // PageOwner --------------------------------------------------------------------------------------

  ceiling(): number {
    return this.run.ceiling();
  }

  async labelOf(page: TauriPage): Promise<string> {
    const known = this.labels.get(page);
    if (known) return known;
    // Past the page's own runtime: its calls may be waiting for something that needs the label.
    const label = await this.session.execute(
      page.handle,
      'return window.__TAURI_INTERNALS__?.metadata?.currentWindow?.label',
    );
    if (typeof label !== 'string')
      throw new Error('The window does not know its label: is this the application document?');
    this.labels.set(page, label);
    return label;
  }

  async pressButton(
    page: TauriPage,
    action: 'press' | 'release',
    button: 'middle' | 'right',
    x: number,
    y: number,
    modifiers: readonly string[],
  ): Promise<void> {
    await this.control.send('pointer.button', {
      window: await this.labelOf(page),
      action,
      button,
      x,
      y,
      modifiers,
    });
  }

  async windowCommand(page: TauriPage, action: string): Promise<void> {
    await this.control.send('window.command', { window: await this.labelOf(page), action });
  }

  async liftMinimumSize(page: TauriPage): Promise<void> {
    await this.control.send('window.lift-minimum-size', { window: await this.labelOf(page) });
  }

  async setTheme(theme: 'light' | 'dark' | null): Promise<void> {
    await this.control.send('window.set-theme', { theme });
  }

  async setAnimations(enabled: boolean): Promise<void> {
    await this.control.send('window.set-animations', { enabled });
  }

  async watchRequests(page: TauriPage): Promise<void> {
    await this.control.send('window.watch-requests', { window: await this.labelOf(page) });
  }

  async takeRequests(page: TauriPage): Promise<string[]> {
    return (await this.control.send('window.requests', { window: await this.labelOf(page) })) as string[];
  }

  substituted(what: string): void {
    this.run.annotate('driver-substitute', what);
  }

  // Windows ------------------------------------------------------------------------------------------

  private emit(event: Waiter['event'], payload: unknown): void {
    for (const waiter of [...this.waiters]) {
      if (waiter.event !== event || (waiter.predicate && !waiter.predicate(payload))) continue;
      this.waiters.delete(waiter);
      waiter.done(payload);
    }
  }

  /** Looks at the windows the session has now: new ones become pages, missing ones are closed. */
  private async refresh(): Promise<void> {
    let handles: string[];
    try {
      handles = await this.session.windowHandles();
    } catch {
      handles = [];
    }
    const opened = handles.filter((handle) => !this.pages.has(handle));
    const closed = [...this.pages].filter(([handle, page]) => !handles.includes(handle) && !page.isClosed());
    // A new window takes the keyboard focus, and a closed one gives it back, as on a desktop. The
    // headless compositor has no keyboard, so the test build emulates the focus (`e2e/focus.rs`).
    // Asked at every look: a window can only take the focus once it is shown, and asking again
    // changes nothing when the right window has it.
    if (handles.length && !this.control.closed)
      await this.control.send('window.emulate-focus').catch(() => undefined);
    for (const [, page] of closed) page.markClosed();
    for (const handle of opened) {
      const page = new TauriPage(this, handle);
      this.pages.set(handle, page);
      this.order.push(handle);
      this.emit('window', page);
    }
  }

  private async poll(): Promise<void> {
    while (this.polling) {
      await this.refresh();
      if (!this.polling) break;
      if (this.exitCode() !== null || !isRunning(this.pid)) {
        this.polling = false;
        for (const page of this.pages.values()) page.markClosed();
        this.emit('close', this);
        break;
      }
      await sleep(100);
    }
  }

  /** The open windows, oldest first. */
  windows(): TauriPage[] {
    return this.order.flatMap((handle) => {
      const page = this.pages.get(handle);
      return page && !page.isClosed() ? [page] : [];
    });
  }

  async firstWindow(options: { timeout?: number } = {}): Promise<TauriPage> {
    const open = this.windows()[0];
    if (open) return open;
    return (await this.waitForEvent('window', options)) as TauriPage;
  }

  waitForEvent(
    event: string,
    options:
      { timeout?: number; predicate?: (payload: unknown) => boolean } | ((payload: unknown) => boolean) = {},
  ): Promise<unknown> {
    if (event !== 'window' && event !== 'close')
      throw new UnsupportedError(
        `application.waitForEvent('${event}') is not implemented by the Tauri driver: it knows 'window' and 'close'.`,
      );
    const { timeout = 0, predicate } = typeof options === 'function' ? { predicate: options } : options;
    if (event === 'close' && !this.polling) return Promise.resolve(this);
    if (!this.polling) return Promise.reject(new TargetClosedError());
    const limit = Math.max(
      0,
      (timeout > 0 ? Math.min(Date.now() + timeout, this.ceiling()) : this.ceiling()) - Date.now(),
    );
    return new Promise((done, failed) => {
      const waiter: Waiter = {
        event,
        predicate,
        done: (payload) => {
          clearTimeout(timer);
          done(payload);
        },
      };
      const timer = setTimeout(() => {
        this.waiters.delete(waiter);
        failed(
          new TimeoutError(
            `application.waitForEvent: Timeout ${Math.round(limit)}ms exceeded while waiting for event "${event}"`,
          ),
        );
      }, limit);
      this.waiters.add(waiter);
    });
  }

  // The process --------------------------------------------------------------------------------------

  private exitCode(): number | null {
    try {
      const text = readFileSync(this.exitFile, 'utf8').trim();
      return text ? Number(text) : null;
    } catch {
      return null;
    }
  }

  process(): ApplicationProcess {
    return { pid: this.pid, exitCode: this.exitCode() };
  }

  /** Waits until the application has ended and answers its exit status. */
  async waitForExit(timeoutMs = 30_000): Promise<number> {
    const deadline = Date.now() + timeoutMs;
    for (;;) {
      const code = this.exitCode();
      if (code !== null) return code;
      if (Date.now() > deadline)
        throw new TimeoutError(`The application did not exit within ${timeoutMs} ms.`);
      await sleep(50);
    }
  }

  /** What the application and its windows printed: standard error, and the consoles of the windows. */
  output(): string[] {
    return [...this.outputLines];
  }

  /** Process ids of the web view's helper processes (Linux). */
  webProcesses(): number[] {
    return descendantsOf(this.pid).filter((pid) => {
      try {
        return readFileSync(`/proc/${pid}/comm`, 'utf8').trim().startsWith('WebKitWebProces');
      } catch {
        return false;
      }
    });
  }

  /**
   * The memory of the application and of every process below it (Linux), in MiB. Pages that several
   * processes map are divided among them, so the numbers can be added up. `private` is what the
   * process alone holds, which for a web process follows the heap of its page.
   */
  memory(): ProcessMemory[] {
    const measured: ProcessMemory[] = [];
    for (const pid of [this.pid, ...descendantsOf(this.pid)]) {
      try {
        const rollup = readFileSync(`/proc/${pid}/smaps_rollup`, 'utf8');
        const kibibytes = (field: string) =>
          Number(new RegExp(`^${field}:\\s+(\\d+) kB`, 'mu').exec(rollup)?.[1] ?? 0);
        measured.push({
          pid,
          name: readFileSync(`/proc/${pid}/comm`, 'utf8').trim(),
          proportional: kibibytes('Pss') / 1024,
          private: (kibibytes('Private_Clean') + kibibytes('Private_Dirty')) / 1024,
        });
      } catch {
        // It ended meanwhile: a Git command, for one.
      }
    }
    return measured;
  }

  evaluate(): never {
    throw new UnsupportedError(
      "application.evaluate() runs code in Electron's main process, which the Tauri application does not have. " +
        'Use `application.control` (dialogs, opened links, clipboard, windows, HTTP route, IPC gates) instead.',
    );
  }

  // Ending -------------------------------------------------------------------------------------------

  /**
   * Quits the application as its menu does, and stops everything that was started for it. Safe to
   * call more than once.
   */
  close(): Promise<void> {
    this.closing ??= this.stop();
    return this.closing;
  }

  private async stop(): Promise<void> {
    const mine = () => isRunning(this.pid) && startTimeOf(this.pid) === this.startTime;
    // A test closes its application in a `finally`, before anyone knows that it failed: keep what
    // the windows show now, in case the test turns out to have failed.
    this.kept = await this.capture().catch(() => undefined);
    if (mine() && !this.control.closed) {
      await this.control.send('app.quit').catch(() => undefined);
      for (let waited = 0; waited < 10_000 && mine(); waited += 50) await sleep(50);
    }
    this.polling = false;
    await this.poller.catch(() => undefined);
    // The server may have nothing left to end the session on.
    await this.session.delete(5000).catch(() => this.session.abandon());
    this.control.close();
    await this.run.group.stop(this.driver);
    if (mine()) {
      // It survived its server: stop it by its id. Its helpers go with it.
      const below = descendantsOf(this.pid);
      process.kill(this.pid, 'SIGKILL');
      for (const pid of below) if (isRunning(pid)) process.kill(pid, 'SIGKILL');
    }
    this.unsubscribe();
    for (const page of this.pages.values()) page.markClosed();
    this.emit('close', this);
  }

  /**
   * Writes what is known about the application into `directory`: a picture and the document of
   * every window, what the windows logged, and what the process printed. Answers the files.
   */
  async evidence(directory: string, prefix: string): Promise<string[]> {
    const captured = this.closing ? (this.kept ?? []) : await this.capture();
    await mkdir(directory, { recursive: true });
    const files: string[] = [];
    for (const { name, content } of [
      ...captured,
      { name: 'application.log', content: this.outputLines.join('\n') },
    ]) {
      const file = join(directory, `${prefix}-${name}`);
      await writeFile(file, content);
      files.push(file);
    }
    return files;
  }

  /** A picture and the document of every open window, and what each window logged. */
  private async capture(): Promise<{ name: string; content: string | Buffer }[]> {
    const captured: { name: string; content: string | Buffer }[] = [];
    let index = 0;
    for (const page of this.windows()) {
      index += 1;
      try {
        captured.push({ name: `window-${index}.png`, content: await this.session.screenshot(page.handle) });
      } catch (error) {
        captured.push({ name: `window-${index}.png.txt`, content: `No picture: ${String(error)}` });
      }
      try {
        captured.push({ name: `window-${index}.html`, content: await page.content() });
      } catch (error) {
        captured.push({ name: `window-${index}.html.txt`, content: `No document: ${String(error)}` });
      }
      await page.drain();
      captured.push({ name: `window-${index}.console.log`, content: page.consoleLines.join('\n') });
    }
    // A page that shows an error does not say which of its requests was refused.
    const failures = await this.control
      .send('ipc.failures')
      .catch((error: unknown) => `Not read: ${String(error)}`);
    captured.push({ name: 'ipc-failures.json', content: `${JSON.stringify(failures, null, 2)}\n` });
    return captured;
  }
}

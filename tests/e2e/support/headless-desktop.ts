/**
 * The private desktop every graphical run of the Tauri build uses on Linux: its own session bus, which
 * can activate no service, and its own headless Wayland compositor. Nothing started here can appear
 * on the desktop the command was started from, and nothing here talks to that desktop's services.
 *
 * `scripts/tauri-headless.ts` and the end-to-end runner both start their processes through a
 * {@link ProcessGroup}, which stops every one of them again by its process id. A group can also hand
 * its process ids to a {@link startReaper | reaper}, a small detached process that stops them when the
 * owner dies without cleaning up (a worker killed after a timeout, for one).
 */

import { spawn } from 'node:child_process';
import type { ChildProcess } from 'node:child_process';
import {
  appendFileSync,
  existsSync,
  mkdtempSync,
  readdirSync,
  readFileSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

export const webKitWebDriver = '/usr/bin/WebKitWebDriver';

export interface Started {
  readonly name: string;
  readonly child: ChildProcess;
}

export const sleep = (milliseconds: number) => new Promise<void>((done) => setTimeout(done, milliseconds));

export function isRunning(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

/** Waits until `probe` answers something other than `undefined`. */
export async function until<Value>(
  what: string,
  probe: () => Value | undefined | Promise<Value | undefined>,
  milliseconds = 20_000,
): Promise<Value> {
  const deadline = Date.now() + milliseconds;
  for (;;) {
    const value = await probe();
    if (value !== undefined) return value;
    if (Date.now() > deadline) throw new Error(`Timed out waiting for ${what}.`);
    await sleep(100);
  }
}

export function freePort(): Promise<number> {
  return new Promise((done, failed) => {
    const server = createServer();
    server.once('error', failed);
    server.listen(0, '127.0.0.1', () => {
      const address = server.address();
      server.close(() =>
        typeof address === 'object' && address ? done(address.port) : failed(new Error('no port')),
      );
    });
  });
}

/** The direct children of a process (Linux). */
export function childrenOf(pid: number): number[] {
  try {
    return readdirSync(`/proc/${pid}/task`)
      .flatMap((task) => readFileSync(`/proc/${pid}/task/${task}/children`, 'utf8').trim().split(/\s+/u))
      .filter(Boolean)
      .map(Number);
  } catch {
    return [];
  }
}

/** A process and everything below it, parents before children (Linux). */
export function descendantsOf(pid: number): number[] {
  const found: number[] = [];
  const visit = (parent: number) => {
    for (const child of childrenOf(parent)) {
      found.push(child);
      visit(child);
    }
  };
  visit(pid);
  return found;
}

/**
 * When a process started, in clock ticks since boot (Linux). Together with the process id it names
 * one process for good: a recycled id has another start time.
 */
export function startTimeOf(pid: number): string {
  try {
    const stat = readFileSync(`/proc/${pid}/stat`, 'utf8');
    // The second field is the command in parentheses and may itself hold spaces and parentheses.
    return stat.slice(stat.lastIndexOf(')') + 2).split(' ')[19] ?? '';
  } catch {
    return '';
  }
}

export function commandOf(pid: number): string {
  try {
    return readFileSync(`/proc/${pid}/cmdline`, 'utf8').split('\0').filter(Boolean).join(' ');
  } catch {
    return '';
  }
}

/**
 * Processes started for one purpose, their output, and the temporary directories they use.
 * {@link stopAll} stops what is still running, newest first, by process id.
 */
export class ProcessGroup {
  readonly started: Started[] = [];
  /** Every line the processes printed, as `[name] line`. */
  readonly output: string[] = [];
  private readonly temporary: string[] = [];
  private readonly listeners = new Set<(name: string, line: string) => void>();
  private reaperFile: string | undefined;

  start(
    name: string,
    command: string,
    args: readonly string[],
    environment: NodeJS.ProcessEnv,
    cwd?: string,
  ): Started {
    const child = spawn(command, args, { env: environment, stdio: ['ignore', 'pipe', 'pipe'], cwd });
    // A line can arrive in pieces: keep the unfinished end of each stream until its line break comes.
    const lines = (stream: NodeJS.ReadableStream | null) => {
      let pending = '';
      const record = (line: string) => {
        if (!line.trim()) return;
        this.output.push(`[${name}] ${line}`);
        for (const listener of this.listeners) listener(name, line);
      };
      stream?.on('data', (chunk: Buffer) => {
        const pieces = (pending + chunk.toString('utf8')).split('\n');
        pending = pieces.pop() ?? '';
        pieces.forEach(record);
      });
      stream?.on('end', () => record(pending));
    };
    lines(child.stdout);
    lines(child.stderr);
    child.on('error', (error) => this.output.push(`[${name}] could not start: ${error.message}`));
    const entry = { name, child };
    this.started.push(entry);
    if (child.pid !== undefined) this.watch(child.pid);
    return entry;
  }

  /** Calls `listener` for every line a process of this group prints from now on. */
  onLine(listener: (name: string, line: string) => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  /** A directory to remove when everything has stopped. */
  temporaryDirectory(prefix: string): string {
    const directory = mkdtempSync(join(tmpdir(), prefix));
    this.temporary.push(directory);
    return directory;
  }

  removeLater(directory: string): void {
    this.temporary.push(directory);
  }

  /** Also stops a process this group did not spawn itself (a grandchild) when the owner dies. */
  watch(pid: number): void {
    if (this.reaperFile) appendFileSync(this.reaperFile, `${pid} ${startTimeOf(pid)}\n`);
  }

  /**
   * Starts the reaper for this group: a detached process that waits for this process to end and
   * then stops whatever of the group is still running. A normal {@link stopAll} leaves it nothing.
   */
  startReaper(): void {
    if (this.reaperFile || process.platform !== 'linux') return;
    const directory = this.temporaryDirectory('gw-e2e-reaper-');
    this.reaperFile = join(directory, 'pids');
    writeFileSync(this.reaperFile, '');
    for (const { child } of this.started) if (child.pid !== undefined) this.watch(child.pid);
    const reaper = spawn(
      process.execPath,
      [join(import.meta.dirname, 'reaper.ts'), String(process.pid), this.reaperFile],
      { detached: true, stdio: 'ignore', env: { PATH: process.env.PATH ?? '' } },
    );
    reaper.unref();
  }

  /** Stops one process of the group and waits until it is gone. */
  async stop(entry: Started): Promise<void> {
    const { name, child } = entry;
    const pid = child.pid;
    if (pid !== undefined && child.exitCode === null && child.signalCode === null) {
      // The process may have children of its own (the driver starts the application): take their
      // ids first, since they are no longer its children once it is gone.
      const below = descendantsOf(pid);
      child.kill('SIGTERM');
      for (let waited = 0; waited < 5000 && isRunning(pid) && child.exitCode === null; waited += 50)
        await sleep(50);
      if (child.exitCode === null && child.signalCode === null && isRunning(pid)) {
        this.output.push(`[${name}] did not stop on request; killed`);
        child.kill('SIGKILL');
      }
      for (const orphan of below.reverse()) {
        if (!isRunning(orphan)) continue;
        try {
          process.kill(orphan, 'SIGTERM');
        } catch {
          // It ended in the meantime.
        }
      }
      for (let waited = 0; waited < 3000 && below.some(isRunning); waited += 50) await sleep(50);
      for (const orphan of below) {
        if (!isRunning(orphan)) continue;
        this.output.push(`[${name}] left process ${orphan} behind; killed`);
        try {
          process.kill(orphan, 'SIGKILL');
        } catch {
          // It ended in the meantime.
        }
      }
    }
    const index = this.started.indexOf(entry);
    if (index >= 0) this.started.splice(index, 1);
  }

  /** Stops what this group started, newest first, by process id, and removes its directories. */
  async stopAll(): Promise<void> {
    for (const entry of [...this.started].reverse()) await this.stop(entry);
    this.started.length = 0;
    this.reaperFile = undefined;
    for (const directory of this.temporary.splice(0)) rmSync(directory, { recursive: true, force: true });
  }

  /** Process ids of the group, and of their descendants, that are still running. */
  survivors(): number[] {
    return this.started
      .flatMap(({ child }) => (child.pid === undefined ? [] : [child.pid, ...descendantsOf(child.pid)]))
      .filter(isRunning);
  }
}

/** The environment of everything that runs on the private desktop. */
export function privateEnvironment(
  display: string,
  bus: string,
  extra: NodeJS.ProcessEnv = {},
): NodeJS.ProcessEnv {
  if (display === process.env.WAYLAND_DISPLAY)
    throw new Error('Refusing to use the display of this session.');
  const environment: NodeJS.ProcessEnv = { ...process.env, ...extra };
  // No X display at all, and only the private Wayland display and session bus.
  delete environment.DISPLAY;
  environment.WAYLAND_DISPLAY = display;
  environment.GDK_BACKEND = 'wayland';
  environment.DBUS_SESSION_BUS_ADDRESS = bus;
  // Keep GTK from starting desktop services on the private bus.
  environment.NO_AT_BRIDGE = '1';
  environment.GTK_USE_PORTAL = '0';
  environment.GIO_USE_VFS = 'local';
  environment.GSETTINGS_BACKEND = 'memory';
  // The page writes numbers and dates as the language of the system does, and the tests read them.
  for (const name of Object.keys(environment))
    if (name.startsWith('LC_') || name === 'LANGUAGE') delete environment[name];
  environment.LANG = 'en_US.UTF-8';
  return environment;
}

export interface Desktop {
  readonly display: string;
  readonly bus: string;
}

export interface DesktopOptions {
  /** The size of the one virtual monitor, as `<width>x<height>`. */
  readonly monitor?: string;
}

/**
 * A session bus that can start no service. The stock session configuration lists the desktop's
 * activatable services, and a GTK application asks for the desktop portal: on a second bus that
 * would start a second document portal, which takes the FUSE mount in the runtime directory away
 * from the one of the real session.
 */
const privateBusConfiguration = `<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
`;

let desktops = 0;

/** Starts the private session bus and the headless compositor. */
export async function startDesktop(group: ProcessGroup, options: DesktopOptions = {}): Promise<Desktop> {
  if (process.platform !== 'linux') throw new Error('The headless desktop is a Linux recipe.');
  const runtime = process.env.XDG_RUNTIME_DIR;
  if (!runtime) throw new Error('XDG_RUNTIME_DIR is not set.');
  desktops += 1;
  const display = `gw-shell-${process.pid}${desktops > 1 ? `-${desktops}` : ''}`;
  if (display === process.env.WAYLAND_DISPLAY)
    throw new Error('Refusing to use the display of this session.');

  const busDirectory = group.temporaryDirectory('gw-tauri-bus-');
  const busConfiguration = join(busDirectory, 'session.conf');
  writeFileSync(busConfiguration, privateBusConfiguration);
  const daemon = group.start(
    'dbus',
    'dbus-daemon',
    [`--config-file=${busConfiguration}`, '--nofork', '--nopidfile', '--print-address=1'],
    { ...process.env },
  );
  let printed = '';
  daemon.child.stdout?.on('data', (chunk: Buffer) => (printed += chunk.toString('utf8')));
  const bus = await until('the private session bus', () =>
    printed.split('\n').find((line) => line.includes('=')),
  );

  group.start(
    'mutter',
    'mutter',
    [
      '--headless',
      '--wayland',
      '--no-x11',
      '--wayland-display',
      display,
      '--virtual-monitor',
      options.monitor ?? '1440x900',
    ],
    privateEnvironment(display, bus),
  );
  await until('the private Wayland display', () => (existsSync(join(runtime, display)) ? true : undefined));
  return { display, bus };
}

export interface Automation {
  readonly environment: NodeJS.ProcessEnv;
  readonly driver: Started;
  /** The address of the WebDriver server, without a trailing slash. */
  readonly base: string;
}

/**
 * Starts a WebDriver server on a private desktop. The application it launches for a session
 * inherits `extra` on top of the desktop's environment.
 */
export async function startDriver(
  group: ProcessGroup,
  desktop: Desktop,
  extra: NodeJS.ProcessEnv = {},
  name = 'driver',
): Promise<Automation> {
  const environment = privateEnvironment(desktop.display, desktop.bus, {
    ...extra,
    TAURI_WEBVIEW_AUTOMATION: 'true',
  });
  const port = await freePort();
  const driver = group.start(name, webKitWebDriver, [`--port=${port}`, '--host=127.0.0.1'], environment);
  const base = `http://127.0.0.1:${port}`;
  await until('the WebDriver server', async () => {
    if (driver.child.exitCode !== null) throw new Error(`${webKitWebDriver} exited at once.`);
    const ready = await fetch(`${base}/status`).then(
      (response) => response.ok,
      () => false,
    );
    return ready ? true : undefined;
  });
  return { environment, driver, base };
}

/** Starts the private desktop and a WebDriver server on it. */
export async function startAutomation(
  group: ProcessGroup,
  options: DesktopOptions = {},
): Promise<Automation> {
  return startDriver(group, await startDesktop(group, options));
}

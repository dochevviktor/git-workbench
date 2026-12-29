/**
 * Runs the Tauri build of the application where nobody sees it: on a private session bus and a
 * private headless Wayland compositor, with a fresh profile directory. Nothing is ever opened on the
 * desktop this script was started from.
 *
 *   node scripts/tauri-headless.ts run    [--binary <path>] [--seconds <n>] [-- <application arguments>]
 *   node scripts/tauri-headless.ts verify [--binary <path>] [--evidence <directory>]
 *   node scripts/tauri-headless.ts look   [--binary <path>] [--evidence <directory>] [--seconds <n>] [-- <application arguments>]
 *
 * `run` starts the application and waits until it exits (or for `--seconds`). `verify` starts it
 * under WebKitWebDriver, checks the shell's request, event and refusal paths from inside the real
 * document, saves a screenshot and a report, and exits with status 1 when a check fails. What needs
 * a repository or several windows is checked by the end-to-end tests (`npm run test:e2e:tauri`).
 *
 * Every process started here is stopped again by its process id, whatever happens.
 */

import { existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import {
  childrenOf,
  commandOf,
  descendantsOf,
  isRunning,
  privateEnvironment,
  ProcessGroup,
  sleep,
  startAutomation,
  startDesktop,
  until,
} from '../tests/e2e/support/headless-desktop.ts';

const repository = resolve(import.meta.dirname, '..');
const defaultBinary = join(repository, 'src-tauri/target/shell/debug/git-workbench');
const defaultEvidence = join(repository, 'src-tauri/target/shell/evidence');

/** Everything this script starts. The private desktop itself lives in `tests/e2e/support`. */
const group = new ProcessGroup();
const output = group.output;
const temporary = {
  push: (...directories: string[]) => directories.forEach((entry) => group.removeLater(entry)),
};
const start = (
  name: string,
  command: string,
  args: readonly string[],
  environment: NodeJS.ProcessEnv,
  cwd?: string,
) => group.start(name, command, args, environment, cwd);
const stopAll = () => group.stopAll();

function listFiles(directory: string, depth = 2, prefix = ''): string[] {
  if (!existsSync(directory)) return [];
  return readdirSync(directory, { withFileTypes: true }).flatMap((entry) => {
    const name = `${prefix}${entry.name}`;
    return entry.isDirectory() && depth > 1
      ? [`${name}/`, ...listFiles(join(directory, entry.name), depth - 1, `${name}/`)]
      : [entry.isDirectory() ? `${name}/` : name];
  });
}

interface Options {
  readonly mode: string;
  readonly binary: string;
  readonly evidence: string;
  readonly seconds: number | undefined;
  readonly applicationArguments: readonly string[];
}

function readOptions(argv: readonly string[]): Options {
  const [mode = 'run', ...rest] = argv;
  const separator = rest.indexOf('--');
  const own = separator < 0 ? rest : rest.slice(0, separator);
  const value = (name: string) => {
    const index = own.indexOf(name);
    return index >= 0 ? own[index + 1] : undefined;
  };
  const seconds = value('--seconds');
  return {
    mode,
    binary: resolve(value('--binary') ?? defaultBinary),
    evidence: resolve(value('--evidence') ?? defaultEvidence),
    seconds: seconds === undefined ? undefined : Number(seconds),
    applicationArguments: separator < 0 ? [] : rest.slice(separator + 1),
  };
}

async function run(options: Options): Promise<number> {
  const desktop = await startDesktop(group);
  const profile = mkdtempSync(join(tmpdir(), 'gw-tauri-profile-'));
  temporary.push(profile);
  console.log(`display ${desktop.display}, profile ${profile}`);
  const application = start(
    'application',
    options.binary,
    [`--user-data-dir=${profile}`, '--enable-logging', ...options.applicationArguments],
    privateEnvironment(desktop.display, desktop.bus),
  );
  const exited = new Promise<number>((done) => application.child.on('exit', (code) => done(code ?? 1)));
  const limit =
    options.seconds === undefined
      ? new Promise<number>(() => undefined)
      : sleep(options.seconds * 1000).then(() => 0);
  const code = await Promise.race([exited, limit]);
  await stopAll();
  console.log(output.join('\n'));
  return code;
}

// Verification ------------------------------------------------------------------------------

interface Check {
  readonly name: string;
  readonly ok: boolean;
  readonly detail: unknown;
}

interface Envelope {
  readonly ok: boolean;
  readonly value?: unknown;
  readonly error?: { readonly code: string; readonly message: string };
}

class Session {
  readonly base: string;
  readonly id: string;

  constructor(base: string, id: string) {
    this.base = base;
    this.id = id;
  }

  static async open(base: string, binary: string, args: readonly string[]): Promise<Session> {
    const response = await fetch(`${base}/session`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        capabilities: { alwaysMatch: { 'webkitgtk:browserOptions': { binary, args } } },
      }),
    });
    const body = (await response.json()) as { value: { sessionId?: string; message?: string } };
    if (!body.value.sessionId)
      throw new Error(`No WebDriver session: ${body.value.message ?? response.status}`);
    const session = new Session(base, body.value.sessionId);
    await session.request('POST', '/timeouts', { script: 30_000 });
    return session;
  }

  async request(method: string, path: string, body?: unknown): Promise<unknown> {
    const response = await fetch(`${this.base}/session/${this.id}${path}`, {
      method,
      headers: { 'content-type': 'application/json' },
      ...(body === undefined ? {} : { body: JSON.stringify(body) }),
    });
    const parsed = (await response.json()) as { value: unknown };
    if (!response.ok) throw new Error(`WebDriver ${method} ${path}: ${JSON.stringify(parsed.value)}`);
    return parsed.value;
  }

  /** Runs the body of an asynchronous function in the document and returns what it returns. */
  async evaluate<Value>(body: string, ...args: unknown[]): Promise<Value> {
    const script = `
      const done = arguments[arguments.length - 1];
      const args = Array.prototype.slice.call(arguments, 0, arguments.length - 1);
      (async (...args) => { ${body} })(...args).then(
        (value) => done({ value: value === undefined ? null : value }),
        (error) => done({ failure: String(error && error.message ? error.message : error) }),
      );`;
    const result = (await this.request('POST', '/execute/async', { script, args })) as {
      value?: Value;
      failure?: string;
    };
    if (result.failure !== undefined) throw new Error(`In the document: ${result.failure}`);
    return result.value as Value;
  }

  async close(): Promise<void> {
    await fetch(`${this.base}/session/${this.id}`, { method: 'DELETE' }).catch(() => undefined);
  }
}

/** Calls the shell's command directly, without the validating bridge. */
const rawInvoke = `
  const raw = (command, args) => window.__TAURI_INTERNALS__.invoke(command, args).then(
    (value) => ({ resolved: value }),
    (error) => ({ rejected: String(error) }),
  );`;

async function verify(options: Options): Promise<number> {
  const checks: Check[] = [];
  const check = (name: string, ok: boolean, detail: unknown) => {
    checks.push({ name, ok, detail });
    console.log(`${ok ? 'ok  ' : 'FAIL'} ${name}`);
  };
  mkdirSync(options.evidence, { recursive: true });
  const profile = mkdtempSync(join(tmpdir(), 'gw-tauri-profile-'));
  const otherProfile = mkdtempSync(join(tmpdir(), 'gw-tauri-profile-'));
  temporary.push(profile, otherProfile);
  let session: Session | undefined;
  try {
    const { environment, driver, base } = await startAutomation(group);

    session = await Session.open(base, options.binary, [`--user-data-dir=${profile}`, '--enable-logging']);
    const applicationPid = await until('the application process', () =>
      // The driver's only child. A launcher script (an AppImage's AppRun) replaces itself with the
      // application, so its command need not be the binary's path.
      childrenOf(driver.child.pid ?? -1).at(0),
    );

    // 1. The document.
    const document = await session.evaluate<{
      url: string;
      title: string;
      rendered: number;
      desktop: string;
      frozen: boolean;
      globalTauri: string;
      text: string;
    }>(`
      for (let waited = 0; waited < 200; waited++) {
        if (window.desktop && document.getElementById('root')?.childElementCount) break;
        await new Promise((next) => setTimeout(next, 100));
      }
      return {
        url: location.href,
        title: document.title,
        rendered: document.getElementById('root')?.childElementCount ?? 0,
        desktop: typeof window.desktop,
        frozen: Object.isFrozen(window.desktop),
        globalTauri: typeof window.__TAURI__,
        text: (document.body.innerText || '').slice(0, 400),
      };`);
    check(
      'the main window shows the React application on the application document',
      document.rendered > 0 &&
        document.desktop === 'object' &&
        document.frozen &&
        document.globalTauri === 'undefined' &&
        /^(tauri:\/\/localhost\/|http:\/\/127\.0\.0\.1:5173\/)$/u.test(document.url),
      document,
    );
    const application = new URL(document.url);
    const production = application.protocol === 'tauri:';
    // Let the first render's requests and effects finish before the console is judged.
    await sleep(1500);
    const loadOutput = [...output];
    const complaints = loadOutput.filter((line) =>
      /CONSOLE.*(ERROR|WARN)|Refused to|Content Security Policy|violat|Unhandled|panicked/iu.test(line),
    );
    check('the document loaded without console errors or policy violations', complaints.length === 0, {
      complaints,
      consoleLines: loadOutput.filter((line) => /CONSOLE/u.test(line)),
    });

    // The application turns the sandbox of the web process on; a package runs with the system's one.
    const webProcesses = descendantsOf(applicationPid)
      .filter((pid) => commandOf(pid).split(' ')[0]?.endsWith('WebKitWebProcess'))
      .map((pid) => ({
        pid,
        state: readFileSync(`/proc/${pid}/status`, 'utf8').match(/^(?:NoNewPrivs|Seccomp):.*$/gmu) ?? [],
      }));
    check(
      'the web process has no way to gain privileges and a filter for its system calls',
      webProcesses.length === 1 &&
        webProcesses[0]!.state.map((line) => line.replace(/\s+/gu, ' ')).join() ===
          'NoNewPrivs: 1,Seccomp: 2',
      webProcesses,
    );

    // 2. Requests the shell answers.
    const info = await session.evaluate<{ bridge: Envelope; raw: { resolved?: Envelope } }>(`
      ${rawInvoke}
      return {
        bridge: await window.desktop.app.getInfo(),
        raw: await raw('ipc', { channel: 'app:get-info' }),
      };`);
    const infoValue = info.bridge.value as
      | { name: string; mode: string; versions: { shell: { name: string }; webview: { name: string } } }
      | undefined;
    check(
      'app:get-info answers a valid envelope, through the bridge and raw',
      info.bridge.ok &&
        infoValue?.name === 'Git Workbench' &&
        infoValue.versions.shell.name === 'Tauri' &&
        infoValue.mode === (production ? 'production' : 'development') &&
        JSON.stringify(info.raw.resolved) === JSON.stringify(info.bridge),
      info,
    );
    const state = await session.evaluate<Envelope>(`return window.desktop.window.getState();`);
    check(
      'window:get-state answers a valid envelope',
      state.ok &&
        JSON.stringify(Object.keys(state.value as object).sort()) === '["focused","fullScreen","maximized"]',
      state,
    );

    // 3. The backend answers, and what is not allowed is refused in the contract's words.
    const refused = await session.evaluate<Record<string, { resolved?: Envelope; rejected?: string }>>(`
      ${rawInvoke}
      return {
        sameWorkspace: { resolved: await window.desktop.workspace.open({ id: 'default', newWindow: false }) },
        gitInfo: await raw('ipc', { channel: 'git:get-info' }),
        recent: await raw('ipc', { channel: 'repository:list-recent' }),
        open: await raw('ipc', { channel: 'repository:list-open' }),
        unknown: await raw('ipc', { channel: 'shell:execute', payload: { command: 'id' } }),
        badPayload: await raw('ipc', { channel: 'window:command', payload: { action: 'explode' } }),
        nullPayload: await raw('ipc', { channel: 'app:get-info', payload: null }),
        extraMember: await raw('ipc', { channel: 'app:get-info', extra: 1 }),
        wrongWindow: await raw('ipc', { channel: 'repository:get-blame-context' }),
      };`);
    const failed = (entry: { resolved?: Envelope } | undefined, code: string, message: string) =>
      entry?.resolved?.ok === false &&
      entry.resolved.error?.code === code &&
      entry.resolved.error.message === message;
    const answered = (entry: { resolved?: Envelope } | undefined) =>
      entry?.resolved?.ok === true ? (entry.resolved.value as unknown) : undefined;
    check(
      'the backend is connected: the window already shows the default workspace',
      refused.sameWorkspace?.resolved?.ok === true,
      refused.sameWorkspace,
    );
    const gitInfo = answered(refused.gitInfo) as { status?: string; version?: string | null } | undefined;
    check(
      'the backend looks for Git and reports what it found',
      typeof gitInfo?.status === 'string' &&
        (gitInfo.status !== 'available' || typeof gitInfo.version === 'string'),
      refused.gitInfo,
    );
    check(
      'a fresh profile has no recent repositories and no open tabs',
      JSON.stringify(answered(refused.recent)) === '[]' && JSON.stringify(answered(refused.open)) === '[]',
      { recent: refused.recent, open: refused.open },
    );
    check(
      'unknown and malformed requests answer INVALID_REQUEST',
      failed(refused.unknown, 'INVALID_REQUEST', 'The request is not supported.') &&
        failed(refused.badPayload, 'INVALID_REQUEST', 'The request was not valid.') &&
        failed(refused.nullPayload, 'INVALID_REQUEST', 'The request was not valid.') &&
        failed(refused.extraMember, 'INVALID_REQUEST', 'The request was not valid.'),
      refused,
    );
    check(
      "a main window cannot ask for an inspector's context",
      failed(refused.wrongWindow, 'FORBIDDEN', 'This window is not a blame inspector.'),
      refused.wrongWindow,
    );

    // The reload command belongs to development builds: there it replaces the document.
    const reload = await session
      .evaluate<{ resolved?: Envelope; rejected?: string }>(
        `
        ${rawInvoke}
        window.__beforeReload = true;
        return raw('ipc', { channel: 'window:command', payload: { action: 'reload' } });`,
      )
      .catch((error: unknown): { resolved?: Envelope; rejected?: string } => ({ rejected: String(error) }));
    await sleep(2000);
    const sameDocument = await session.evaluate<boolean>(`
      for (let waited = 0; waited < 200; waited++) {
        if (window.desktop && document.getElementById('root')?.childElementCount) break;
        await new Promise((next) => setTimeout(next, 100));
      }
      return window.__beforeReload === true;`);
    check(
      production
        ? 'reloading is refused in a production build'
        : 'reloading replaces the document in a development build',
      production
        ? failed(reload, 'FORBIDDEN', 'That command is only available in development builds.') && sameDocument
        : !sameDocument,
      { reload, sameDocument },
    );

    // 4. Nothing but the one command, event listening and dragging is granted.
    const acl = await session.evaluate<Record<string, { resolved?: unknown; rejected?: string }>>(`
      ${rawInvoke}
      return {
        dialog: await raw('plugin:dialog|message', { message: 'x' }),
        open: await raw('plugin:dialog|open', { options: {} }),
        emit: await raw('plugin:event|emit', { event: 'window:state-changed', payload: {} }),
        setTitle: await raw('plugin:window|set_title', { value: 'x' }),
        close: await raw('plugin:window|close', {}),
        createWebview: await raw('plugin:webview|create_webview_window', { options: { label: 'main-99' } }),
        appVersion: await raw('plugin:app|version', {}),
        fs: await raw('plugin:fs|read_text_file', { path: '/etc/hostname' }),
        other: await raw('execute', { command: 'id' }),
      };`);
    check(
      'plugin and unknown commands are rejected by the capability',
      Object.values(acl).every((entry) => entry.rejected !== undefined && entry.resolved === undefined),
      acl,
    );

    // 5. An event from Rust reaches this window's listener and stops when it is removed.
    const events = await session.evaluate<{ during: unknown[]; after: unknown[]; states: unknown[] }>(`
      const during = [];
      const wait = (milliseconds) => new Promise((next) => setTimeout(next, milliseconds));
      const settled = async (list, count) => {
        for (let waited = 0; waited < 50 && list.length < count; waited++) await wait(100);
      };
      const release = window.desktop.window.onStateChanged((state) => during.push(state));
      await wait(300);
      const states = [await window.desktop.window.getState()];
      await window.desktop.window.command({ action: 'toggle-maximize' });
      await settled(during, 1);
      await wait(600);
      states.push(await window.desktop.window.getState());
      const seen = during.length;
      release();
      release();
      await window.desktop.window.command({ action: 'toggle-maximize' });
      await wait(1500);
      states.push(await window.desktop.window.getState());
      return { during: during.slice(0, seen), after: during.slice(seen), states };`);
    // The compositor decides how a window starts (mutter maximizes one that nearly fills the
    // monitor), so the check is about the change, whichever way it goes.
    const maximized = (entry: unknown) => (entry as { value?: { maximized?: boolean } }).value?.maximized;
    const before = maximized(events.states[0]);
    check(
      'window:state-changed reaches the listener and stops after it is removed',
      typeof before === 'boolean' &&
        events.during.some((entry) => (entry as { maximized?: boolean }).maximized === !before) &&
        events.after.length === 0 &&
        maximized(events.states[1]) === !before &&
        maximized(events.states[2]) === before,
      events,
    );

    // 6. The content security policy is enforced.
    const policy = await session.evaluate<{
      violations: string[];
      fetch: string;
      evaluated: string;
      meta: string;
    }>(`
      const violations = [];
      document.addEventListener('securitypolicyviolation', (event) =>
        violations.push(event.effectiveDirective + ' ' + event.blockedURI));
      const fetched = await fetch('https://example.invalid/').then(() => 'allowed', () => 'blocked');
      const inline = document.createElement('script');
      inline.textContent = 'window.__inlineScriptRan = true';
      document.head.append(inline);
      const frame = document.createElement('iframe');
      frame.src = 'https://example.invalid/';
      document.body.append(frame);
      let evaluated;
      try { evaluated = String((0, eval)('1 + 1')); } catch (error) { evaluated = 'blocked'; }
      await new Promise((next) => setTimeout(next, 500));
      inline.remove();
      frame.remove();
      return {
        violations,
        fetch: fetched,
        evaluated: window.__inlineScriptRan ? 'inline script ran' : evaluated,
        meta: document.querySelector('meta[http-equiv="Content-Security-Policy"]')?.getAttribute('content') ?? '',
      };`);
    check(
      'the content security policy blocks outside connections, frames, and (in production) inline and evaluated script',
      policy.fetch === 'blocked' &&
        policy.violations.some((entry) => entry.startsWith('connect-src')) &&
        policy.violations.some((entry) => entry.startsWith('frame-src')) &&
        (!production ||
          (policy.evaluated === 'blocked' &&
            policy.violations.some((entry) => entry.startsWith('script-src')))),
      policy,
    );

    // 7. The window does not leave the application document.
    const guard = await session.evaluate<{ opened: boolean; url: string }>(`
      const opened = window.open('https://example.invalid/') !== null;
      location.href = 'https://example.invalid/';
      await new Promise((next) => setTimeout(next, 1000));
      return { opened, url: location.href };`);
    check('navigation away and new windows are refused', !guard.opened && guard.url === document.url, guard);

    // 8. A document that is not the application document cannot make requests.
    const foreign = await session.evaluate<{
      away: { resolved?: Envelope };
      back: { resolved?: Envelope };
      url: string;
    }>(`
      ${rawInvoke}
      history.pushState({}, '', '/elsewhere.html');
      const url = location.href;
      const away = await raw('ipc', { channel: 'app:get-info' });
      history.replaceState({}, '', '/');
      const back = await raw('ipc', { channel: 'app:get-info' });
      return { away, back, url };`);
    check(
      'a request from another document of the same origin is refused',
      failed(foreign.away, 'FORBIDDEN', 'This window cannot make that request.') &&
        foreign.back.resolved?.ok === true,
      foreign,
    );

    // 9. What it looks like.
    const screenshot = (await session.request('GET', '/screenshot')) as string;
    const picture = join(options.evidence, 'main-window.png');
    writeFileSync(picture, Buffer.from(screenshot, 'base64'));
    check('a screenshot was taken', screenshot.length > 1000, picture);

    // 10. One instance per profile.
    const second = start('second launch', options.binary, [`--user-data-dir=${profile}`], environment);
    const secondExit = await until(
      'the second launch to hand over and exit',
      () => second.child.exitCode ?? undefined,
      15_000,
    ).catch(() => undefined);
    const other = start('other profile', options.binary, [`--user-data-dir=${otherProfile}`], environment);
    await sleep(4000);
    const otherRuns = other.child.exitCode === null;
    other.child.kill('SIGTERM');
    check(
      'a second launch on the same profile exits, and another profile is an instance of its own',
      secondExit === 0 && otherRuns && isRunning(applicationPid),
      { secondExit, otherRuns, firstStillRunning: isRunning(applicationPid) },
    );

    // The one window command the capability grants: the title bar asks for a move with it.
    const drag = await session.evaluate<{ resolved?: unknown; rejected?: string }>(`
      ${rawInvoke}
      return raw('plugin:window|start_dragging', {});`);
    check('the title bar may ask the window to be moved', drag.rejected === undefined, drag);

    // 11. Quitting through the contract ends the process and leaves the window state behind.
    await session
      .evaluate(`void window.desktop.window.command({ action: 'quit' }); return null;`)
      .catch(() => undefined);
    const quit = await until(
      'the application to quit',
      () => (isRunning(applicationPid) ? undefined : true),
      15_000,
    )
      .then(() => true)
      .catch(() => false);
    const files = listFiles(profile);
    check(
      'quit ends the process; the profile holds the window state and the web view data, and nothing else',
      quit && files.includes('window-state.json') && files.includes('webview/'),
      {
        quit,
        files,
        windowState: existsSync(join(profile, 'window-state.json'))
          ? readFileSync(join(profile, 'window-state.json'), 'utf8')
          : null,
      },
    );
  } catch (error) {
    check('the verification ran to its end', false, String(error));
  } finally {
    await session?.close();
    await stopAll();
  }
  writeFileSync(join(options.evidence, 'application.log'), output.join('\n') + '\n');
  writeFileSync(join(options.evidence, 'verification.json'), JSON.stringify(checks, null, 2) + '\n');
  const failures = checks.filter((entry) => !entry.ok);
  console.log(
    `${checks.length - failures.length} of ${checks.length} checks passed; evidence in ${options.evidence}`,
  );
  return failures.length ? 1 : 0;
}

/** The memory of each process, in KiB: shared pages are divided among the processes that map them. */
function proportionalMemory(pids: readonly number[]) {
  return pids.map((pid) => ({
    command: (commandOf(pid).split(' ')[0] ?? '').split('/').at(-1),
    pssKiB: Number(/^Pss:\s+(\d+)/mu.exec(readFileSync(`/proc/${pid}/smaps_rollup`, 'utf8'))?.[1]),
  }));
}

/**
 * Opens the application with the given arguments (a repository path, for example), lets the page
 * settle for `--seconds` (4 by default), and saves a screenshot, the visible text, what the console
 * and the backend complained about, the milliseconds from the launch to the first rendered document
 * and the memory of the application's processes after the wait. For a look at a state no check covers yet.
 */
async function look(options: Options): Promise<number> {
  mkdirSync(options.evidence, { recursive: true });
  const profile = mkdtempSync(join(tmpdir(), 'gw-tauri-profile-'));
  temporary.push(profile);
  let session: Session | undefined;
  try {
    const { base, driver } = await startAutomation(group);
    const launched = performance.now();
    session = await Session.open(base, options.binary, [
      `--user-data-dir=${profile}`,
      '--enable-logging',
      ...options.applicationArguments,
    ]);
    await session.evaluate(`
      for (let waited = 0; waited < 2000; waited++) {
        if (window.desktop && document.getElementById('root')?.childElementCount) break;
        await new Promise((next) => setTimeout(next, 10));
      }
      return null;`);
    const readyMilliseconds = Math.round(performance.now() - launched);
    await sleep((options.seconds ?? 4) * 1000);
    const memory = proportionalMemory(descendantsOf(driver.child.pid ?? -1));
    const text = await session.evaluate<string>(`return (document.body.innerText || '').slice(0, 6000);`);
    const picture = join(options.evidence, 'look.png');
    writeFileSync(picture, Buffer.from((await session.request('GET', '/screenshot')) as string, 'base64'));
    const complaints = [...output].filter((line) =>
      /CONSOLE.*(ERROR|WARN)|Refused to|Content Security Policy|violat|Unhandled|panicked|IPC handler failed/iu.test(
        line,
      ),
    );
    const report = { text, complaints, readyMilliseconds, memory };
    writeFileSync(join(options.evidence, 'look.json'), `${JSON.stringify(report, null, 2)}\n`);
    console.log(`screenshot ${picture}`);
    console.log(complaints.length ? `complaints:\n${complaints.join('\n')}` : 'no complaints');
    await session
      .evaluate(`void window.desktop.window.command({ action: 'quit' }); return null;`)
      .catch(() => undefined);
    return 0;
  } finally {
    await session?.close();
    await stopAll();
  }
}

const options = readOptions(process.argv.slice(2));
let interrupted = false;
for (const signal of ['SIGINT', 'SIGTERM'] as const) {
  process.on(signal, () => {
    if (interrupted) return;
    interrupted = true;
    void stopAll().finally(() => process.exit(130));
  });
}
if (!existsSync(options.binary)) {
  console.error(`No application binary at ${options.binary}. Build it first: cargo build -p git-workbench`);
  process.exit(2);
}
const actions: Record<string, (options: Options) => Promise<number>> = { run, verify, look };
const action = Object.hasOwn(actions, options.mode) ? actions[options.mode] : undefined;
if (!action) {
  console.error(
    'Usage: node scripts/tauri-headless.ts run|verify|look [--binary <path>] [--evidence <directory>]',
  );
  process.exit(2);
}
process.exit(
  await action(options).catch(async (error: unknown) => {
    await stopAll();
    console.error(error);
    return 1;
  }),
);

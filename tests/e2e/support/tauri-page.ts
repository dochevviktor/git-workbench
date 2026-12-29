/**
 * `Page`, `Locator` and `JSHandle` for a window of the Tauri application, with the meaning and
 * the waiting of Playwright's.
 *
 * A locator is selector text, built as Playwright's client builds it and resolved in the page by
 * Playwright's own injected script (`playwright-internals.ts`, `page-runtime.ts`). Actions wait
 * for what Playwright waits for (attached, visible, stable, enabled, receiving events), scroll the
 * element into view and then use real input through WebDriver. Assertions are Playwright's own
 * matchers: they call `_expect`, as they do on a Playwright locator, and get the same answer shape.
 *
 * The classes are typed loosely on purpose. Tests keep Playwright's `Page` and `Locator` types
 * (`index.ts` hands these objects out as such); a member that is not implemented here throws when
 * called, with its name, instead of doing nothing.
 */

import { mkdir, writeFile } from 'node:fs/promises';
import { dirname } from 'node:path';
import { TauriKeyboard, TauriMouse } from './input.ts';
import type { MouseButton } from './input.ts';
import { callScript, decodeValue, encodeValue, evaluateScript, installScript } from './page-runtime.ts';
import { checkSelector, describeLocator, injectedScriptSource, selectors } from './playwright-internals.ts';
import type { ByRoleOptions, ByTextOptions, LocatorFilter } from './playwright-internals.ts';
import {
  again,
  backoff,
  isFinal,
  PageScriptError,
  Progress,
  retry,
  sleep,
  TargetClosedError,
  TimeoutError,
  UnsupportedError,
} from './progress.ts';
import { WebDriverError } from './webdriver.ts';
import type { WebDriverSession } from './webdriver.ts';

/** What a page needs from the application it belongs to. */
export interface PageOwner {
  readonly session: WebDriverSession;
  /** When the running test ends, as a time. Calls without a limit of their own stop just before. */
  ceiling(): number;
  /** The label of the window in the shell, for the control channel. */
  labelOf(page: TauriPage): Promise<string>;
  windowCommand(page: TauriPage, action: string): Promise<void>;
  /** Lets the window become smaller than the application allows a user to make it. */
  liftMinimumSize(page: TauriPage): Promise<void>;
  setTheme(theme: 'light' | 'dark' | null): Promise<void>;
  /** Turns the animations of the desktop on or off, for the application alone. */
  setAnimations(enabled: boolean): Promise<void>;
  /** Starts to record what the page asks the web view to load. */
  watchRequests(page: TauriPage): Promise<void>;
  /** The addresses asked for since the last call. */
  takeRequests(page: TauriPage): Promise<string[]>;
  /** Records that a substitute stood in for something the driver cannot do. */
  substituted(what: string): void;
  /** Presses or releases the right or middle button in the page's web view, as the display would. */
  pressButton(
    page: TauriPage,
    action: 'press' | 'release',
    button: 'middle' | 'right',
    x: number,
    y: number,
    modifiers: readonly string[],
  ): Promise<void>;
}

interface PageEvent {
  kind: 'console' | 'pageerror';
  type?: string;
  text?: string;
  name?: string;
  message?: string;
  stack?: string;
}

interface Answer {
  absent?: boolean;
  timeout?: boolean;
  ok?: unknown;
  error?: { name: string; message: string; stack: string };
  events?: PageEvent[];
}

interface ActionResult {
  status: string;
  state?: string;
  by?: string;
  point?: { x: number; y: number };
  value?: unknown;
  handle?: number;
  log?: string[];
}

export interface ExpectResult {
  matches: boolean;
  received?: { value?: unknown; ariaSnapshot?: string | undefined };
  log?: string[];
  timedOut?: boolean;
  errorMessage?: string;
}

type Listener = (payload: unknown) => void;
type PageFunction = string | ((...args: never[]) => unknown);

/** Members a formatter or an assertion library probes for. They are absent, not unsupported. */
const probed = new Set([
  'then',
  'toJSON',
  'asymmetricMatch',
  'nodeType',
  'tagName',
  'constructor',
  'inspect',
]);

/**
 * Makes an unimplemented member say so when it is called. Reading it is allowed: formatters and
 * `expect` look at objects they are given.
 */
function guarded<Target extends object>(target: Target, kind: string): Target {
  return new Proxy(target, {
    get(inner, property, receiver) {
      if (typeof property === 'symbol' || property in inner)
        return Reflect.get(inner, property, receiver) as unknown;
      if (probed.has(property) || /^[_$@]/u.test(property)) return undefined;
      return () => {
        throw new UnsupportedError(
          `${kind}.${property} is not implemented by the Tauri driver (tests/e2e/support). ` +
            'Add it there, or express the step with what the driver has.',
        );
      };
    },
  });
}

function closedWindow(error: unknown): boolean {
  return (
    error instanceof WebDriverError &&
    ['no such window', 'invalid session id', 'session not created'].includes(error.code)
  );
}

export class TauriJSHandle {
  readonly page: TauriPage;
  readonly id: number;
  private disposed = false;

  constructor(page: TauriPage, id: number) {
    this.page = page;
    this.id = id;
  }

  evaluate(callable: PageFunction, argument?: unknown): Promise<unknown> {
    if (this.disposed) throw new Error('JSHandle is disposed');
    return this.page.run('jsHandle.evaluate', callable, { handle: this.id }, argument, false);
  }

  async dispose(): Promise<void> {
    if (this.disposed) return;
    this.disposed = true;
    await this.page.call('disposeHandle', [this.id]).catch(() => undefined);
  }
}

export class TauriPage {
  readonly _apiName = 'Page';
  readonly owner: PageOwner;
  readonly handle: string;
  readonly keyboard: TauriKeyboard;
  readonly mouse: TauriMouse;
  private readonly listeners = new Map<string, Set<Listener>>();
  private closed = false;
  private pump: NodeJS.Timeout | undefined;
  private viewport: { width: number; height: number } | null = null;
  /** Set once something listens for requests; the page is not used before the recording started. */
  private watching: Promise<void> | undefined;
  /** Console messages of the page, for the evidence of a failed test. */
  readonly consoleLines: string[] = [];

  constructor(owner: PageOwner, handle: string) {
    this.owner = owner;
    this.handle = handle;
    const input = {
      session: owner.session,
      handle,
      activate: () => Promise.resolve(),
      insertText: async (text: string) => {
        await this.call('insertText', [text]);
      },
      // The monitor of the private desktop has one device pixel per pixel, so the ratio is the zoom.
      ...(owner.session.quirks.pointerIgnoresZoom
        ? { pixelScale: () => this.evaluate('devicePixelRatio') as Promise<number> }
        : {}),
      ...(owner.session.quirks.secondaryReleaseIsPrimary
        ? {
            nativeButton: (
              action: 'press' | 'release',
              button: 'middle' | 'right',
              x: number,
              y: number,
              modifiers: readonly string[],
            ) => owner.pressButton(this, action, button, x, y, modifiers),
          }
        : {}),
    };
    this.keyboard = new TauriKeyboard(input);
    this.mouse = new TauriMouse(input, this.keyboard);
    return guarded(this, 'page');
  }

  // The page as an assertion sees it -------------------------------------------------------------

  mainFrame(): this {
    return this;
  }

  page(): this {
    return this;
  }

  _expect(expression: string, options: Record<string, unknown>): Promise<ExpectResult> {
    return expectLoop(this, null, expression, options);
  }

  toString(): string {
    return `Page(${this.handle})`;
  }

  // Events ---------------------------------------------------------------------------------------

  on(event: string, listener: Listener): this {
    if (!['console', 'pageerror', 'request', 'close'].includes(event))
      throw new UnsupportedError(
        `page.on('${event}') is not implemented by the Tauri driver: it reports 'console', 'pageerror', 'request' and 'close'.`,
      );
    if (event === 'request' && !this.watching) {
      this.watching = this.owner.watchRequests(this);
      // The next use of the page reports the failure.
      this.watching.catch(() => undefined);
    }
    let known = this.listeners.get(event);
    if (!known) this.listeners.set(event, (known = new Set()));
    known.add(listener);
    if (event !== 'close') this.listen();
    return this;
  }

  /**
   * What the page logs comes back with the answer of a call. While something listens, the page is
   * asked regularly, so that a message arrives without the test touching the page.
   */
  private listen(): void {
    if (this.pump || this.closed) return;
    const ask = async () => {
      this.pump = undefined;
      const listening = ['console', 'pageerror', 'request'].some((event) => this.listeners.get(event)?.size);
      if (this.closed || !listening) return;
      await this.drain();
      this.pump = setTimeout(() => void ask(), 150);
      this.pump.unref();
    };
    this.pump = setTimeout(() => void ask(), 150);
    this.pump.unref();
  }

  addListener(event: string, listener: Listener): this {
    return this.on(event, listener);
  }

  off(event: string, listener: Listener): this {
    this.listeners.get(event)?.delete(listener);
    return this;
  }

  removeListener(event: string, listener: Listener): this {
    return this.off(event, listener);
  }

  once(event: string, listener: Listener): this {
    const wrapped: Listener = (payload) => {
      this.off(event, wrapped);
      listener(payload);
    };
    return this.on(event, wrapped);
  }

  private emit(event: string, payload: unknown): void {
    for (const listener of [...(this.listeners.get(event) ?? [])]) listener(payload);
  }

  private deliver(events: PageEvent[] | undefined): void {
    for (const event of events ?? []) {
      if (event.kind === 'console') {
        const type = event.type ?? 'log';
        const text = event.text ?? '';
        this.consoleLines.push(`[${type}] ${text}`);
        this.emit('console', { type: () => type, text: () => text, args: () => [], location: () => ({}) });
      } else {
        const error = new Error(event.message ?? '');
        error.name = event.name ?? 'Error';
        if (event.stack) error.stack = `${error.name}: ${error.message}\n${event.stack}`;
        this.consoleLines.push(`[pageerror] ${error.name}: ${error.message}`);
        this.emit('pageerror', error);
      }
    }
  }

  /**
   * Reports the requests the page has made. Done after every answer of the page, so that a request
   * that came before the answer is known when the test goes on. Only `url()` of a request is known.
   */
  private async deliverRequests(): Promise<void> {
    if (!this.watching || this.closed) return;
    for (const url of await this.owner.takeRequests(this).catch(() => []))
      this.emit('request', guarded({ url: () => url }, 'request'));
  }

  /** The window is gone. Called by the application when its handle disappears. */
  markClosed(): void {
    if (this.closed) return;
    this.closed = true;
    this.emit('close', this);
  }

  isClosed(): boolean {
    return this.closed;
  }

  waitForEvent(
    event: string,
    options:
      { timeout?: number; predicate?: (payload: unknown) => boolean } | ((payload: unknown) => boolean) = {},
  ): Promise<unknown> {
    const { timeout = 0, predicate } = typeof options === 'function' ? { predicate: options } : options;
    const progress = this.progress('page.waitForEvent', timeout);
    if (event === 'close' && this.closed) return Promise.resolve(this);
    return new Promise((done, failed) => {
      const listener: Listener = (payload) => {
        if (predicate && !predicate(payload)) return;
        clearTimeout(timer);
        this.off(event, listener);
        done(payload);
      };
      const timer = setTimeout(
        () => {
          this.off(event, listener);
          failed(
            new TimeoutError(
              `page.waitForEvent: Timeout ${progress.timeout}ms exceeded while waiting for event "${event}"`,
            ),
          );
        },
        Math.max(0, progress.remaining()),
      );
      this.on(event, listener);
    });
  }

  // The runtime in the page ----------------------------------------------------------------------

  progress(title: string, timeout = 0): Progress {
    return new Progress(title, timeout, this.owner.ceiling());
  }

  private async install(): Promise<void> {
    await this.owner.session.execute(this.handle, installScript(injectedScriptSource()));
  }

  private async exchange(script: string, args: unknown[]): Promise<unknown> {
    if (this.closed) throw new TargetClosedError();
    await this.watching;
    for (let attempt = 0; ; attempt += 1) {
      let answer: Answer;
      try {
        answer = (await this.owner.session.executeAsync(this.handle, script, args)) as Answer;
      } catch (error) {
        if (closedWindow(error)) {
          this.markClosed();
          throw new TargetClosedError();
        }
        throw error;
      }
      if (answer.absent) {
        // A new document: the runtime of the old one went with it.
        if (attempt > 3) throw new Error('The page runtime could not be installed.');
        await this.install();
        continue;
      }
      this.deliver(answer.events);
      await this.deliverRequests();
      if (answer.timeout) throw new Error('the page did not answer in time');
      if (answer.error)
        throw new PageScriptError(answer.error.name, answer.error.message, answer.error.stack);
      return answer.ok;
    }
  }

  /** Runs one operation of the page runtime. */
  call(operation: string, args: unknown[], budget = 30_000): Promise<unknown> {
    return this.exchange(callScript, [operation, args, budget]);
  }

  /** Collects what the page logged since the last call. */
  async drain(): Promise<void> {
    if (!this.closed) await this.call('count', [':root']).catch(() => undefined);
  }

  /**
   * Runs a function or an expression of the test in the page: with nothing, with the element of a
   * locator, with every element of one, or with a handle.
   */
  async run(
    title: string,
    callable: PageFunction,
    target: { selector?: string; all?: boolean; handle?: number },
    argument: unknown,
    keep: boolean,
    timeout = 0,
  ): Promise<unknown> {
    const isFunction = typeof callable === 'function';
    const text = isFunction ? callable.toString() : callable;
    const script = evaluateScript(text, isFunction || looksLikeFunction(text));
    const encoded = encodeValue(argument, (value) => (value instanceof TauriJSHandle ? value.id : undefined));
    const progress = this.progress(title, timeout);
    if (target.selector !== undefined) progress.log(`waiting for ${describeLocator(target.selector)}`);
    try {
      return await retry(progress, backoff(progress.timeout), async () => {
        const budget = Math.max(1000, Math.min(progress.remaining(), 600_000));
        let result: ActionResult;
        try {
          result = (await this.exchange(script, [target, encoded, keep, budget])) as ActionResult;
        } catch (error) {
          // The function may have run in part: it is never run a second time.
          if (isFinal(error)) throw error;
          throw new PageScriptError('Error', error instanceof Error ? error.message : String(error), '');
        }
        // Only a locator can be missing: its element is waited for, as Playwright does.
        if (result.status === 'missing') return again;
        if (result.handle !== undefined) return new TauriJSHandle(this, result.handle);
        return decodeValue(result.value);
      });
    } catch (error) {
      throw wrapFailure(progress, error);
    }
  }

  evaluate(callable: PageFunction, argument?: unknown): Promise<unknown> {
    return this.run('page.evaluate', callable, {}, argument, false);
  }

  evaluateHandle(callable: PageFunction, argument?: unknown): Promise<unknown> {
    return this.run('page.evaluateHandle', callable, {}, argument, true);
  }

  /** Polls the function in the page until it answers something truthy. */
  async waitForFunction(
    callable: PageFunction,
    argument?: unknown,
    options: { timeout?: number; polling?: number | 'raf' } = {},
  ): Promise<unknown> {
    const progress = this.progress('page.waitForFunction', options.timeout ?? 0);
    const interval = typeof options.polling === 'number' ? options.polling : 100;
    try {
      return await retry(progress, [interval], async () => {
        const value = await this.run('page.waitForFunction', callable, {}, argument, false);
        return value ? value : again;
      });
    } catch (error) {
      throw wrapFailure(progress, error);
    }
  }

  async waitForTimeout(milliseconds: number): Promise<void> {
    await sleep(milliseconds);
  }

  // Locators -------------------------------------------------------------------------------------

  locator(selector: string, options?: LocatorOptions): TauriLocator {
    return new TauriLocator(this, selector, options);
  }

  getByRole(role: string, options?: ByRoleOptions): TauriLocator {
    return this.locator(selectors.role(role, options));
  }

  getByTestId(testId: string | RegExp): TauriLocator {
    return this.locator(selectors.testId(testId));
  }

  getByText(text: string | RegExp, options?: ByTextOptions): TauriLocator {
    return this.locator(selectors.text(text, options));
  }

  getByLabel(text: string | RegExp, options?: ByTextOptions): TauriLocator {
    return this.locator(selectors.label(text, options));
  }

  getByTitle(text: string | RegExp, options?: ByTextOptions): TauriLocator {
    return this.locator(selectors.title(text, options));
  }

  getByPlaceholder(text: string | RegExp, options?: ByTextOptions): TauriLocator {
    return this.locator(selectors.placeholder(text, options));
  }

  getByAltText(text: string | RegExp, options?: ByTextOptions): TauriLocator {
    return this.locator(selectors.altText(text, options));
  }

  // The window -----------------------------------------------------------------------------------

  url(): never {
    // Playwright's `url()` is synchronous; WebDriver can only ask.
    throw new UnsupportedError(
      'page.url() is synchronous in Playwright and cannot be under WebDriver. Use `await page.evaluate(() => location.href)` or `expect(page).toHaveURL(...)`.',
    );
  }

  async title(): Promise<string> {
    return (await this.evaluate('document.title')) as string;
  }

  async content(): Promise<string> {
    return (await this.evaluate(
      '(document.doctype ? new XMLSerializer().serializeToString(document.doctype) : "") + document.documentElement.outerHTML',
    )) as string;
  }

  async reload(): Promise<null> {
    await this.watching;
    try {
      await this.owner.session.refresh(this.handle);
    } catch (error) {
      if (closedWindow(error)) {
        this.markClosed();
        throw new TargetClosedError();
      }
      throw error;
    }
    return null;
  }

  /** Asks the window to close, as its close button does, and waits until it is gone. */
  async close(): Promise<void> {
    if (this.closed) return;
    const gone = this.waitForEvent('close', { timeout: 30_000 });
    await this.owner.windowCommand(this, 'close');
    await gone;
  }

  async bringToFront(): Promise<void> {
    await this.owner.windowCommand(this, 'focus');
  }

  viewportSize(): { width: number; height: number } | null {
    return this.viewport;
  }

  /**
   * Resizes the window so that its content area has this size. Playwright under Electron emulates
   * a viewport without touching the window; here the window itself changes. Its minimum size does
   * not count, as it did not for the emulated viewport: to test the minimum, use
   * `window.set-bounds` of the control channel.
   */
  async setViewportSize(size: { width: number; height: number }): Promise<void> {
    const inner = () =>
      this.evaluate('({ width: window.innerWidth, height: window.innerHeight })') as Promise<{
        width: number;
        height: number;
      }>;
    await this.owner.liftMinimumSize(this);
    const before = await inner();
    const rect = await this.owner.session.windowRect(this.handle);
    // The frame around the content, if the window has one.
    const target = {
      width: size.width + (rect.width - before.width),
      height: size.height + (rect.height - before.height),
    };
    await this.owner.session.setWindowRect(this.handle, target);
    const deadline = Date.now() + 5000;
    let now = await inner();
    while ((now.width !== size.width || now.height !== size.height) && Date.now() < deadline) {
      await sleep(50);
      now = await inner();
    }
    if (now.width !== size.width || now.height !== size.height)
      throw new UnsupportedError(
        `page.setViewportSize: the window could not be given a content area of ${size.width}x${size.height}; ` +
          `it is ${now.width}x${now.height}. A window cannot be larger than the virtual monitor, and a maximized window does not resize.`,
      );
    this.viewport = { ...size };
    await this.call('frames', []);
  }

  /**
   * `colorScheme` follows the theme of the windows and `reducedMotion` the desktop's setting for
   * animations: the page sees both as a user's page does. WebKitGTK knows no forced colours. There
   * `forcedColors: 'active'` applies what the style sheets of the current document say under
   * `@media (forced-colors: active)`, and no more: the palette of the browser that replaces every
   * other colour is not there, and a reload ends it.
   */
  async emulateMedia(
    options: {
      colorScheme?: 'light' | 'dark' | 'no-preference' | null;
      reducedMotion?: 'reduce' | 'no-preference' | null;
      forcedColors?: 'active' | 'none' | null;
    } & Record<string, unknown> = {},
  ): Promise<void> {
    const known = ['colorScheme', 'reducedMotion', 'forcedColors'];
    const other = Object.keys(options).filter((key) => !known.includes(key) && options[key] !== undefined);
    if (other.length)
      throw new UnsupportedError(
        `page.emulateMedia: ${other.join(', ')} cannot be emulated in WebKitGTK through WebDriver. It knows ${known.join(', ')}.`,
      );
    const { colorScheme, reducedMotion, forcedColors } = options;
    if (colorScheme === 'no-preference')
      throw new UnsupportedError(
        "page.emulateMedia: colorScheme 'no-preference' does not exist in WebKitGTK.",
      );
    if (colorScheme !== undefined) {
      await this.owner.setTheme(colorScheme);
      if (colorScheme) await this.waitForMedia(`(prefers-color-scheme: ${colorScheme})`);
    }
    if (reducedMotion !== undefined) {
      await this.owner.setAnimations(reducedMotion !== 'reduce');
      await this.waitForMedia(`(prefers-reduced-motion: ${reducedMotion ?? 'no-preference'})`);
    }
    if (forcedColors !== undefined) await this.applyForcedColors(forcedColors === 'active');
  }

  private async waitForMedia(query: string): Promise<void> {
    const progress = this.progress('page.emulateMedia', 5000);
    progress.log(`waiting for the page to match ${query}`);
    try {
      await retry(progress, [50], async () =>
        (await this.evaluate(`matchMedia(${JSON.stringify(query)}).matches`)) ? true : again,
      );
    } catch (error) {
      throw wrapFailure(progress, error);
    }
  }

  private async applyForcedColors(active: boolean): Promise<void> {
    const changed = await this.evaluate((on: boolean) => {
      // The rules that were made to apply, kept with the document they belong to.
      const page = window as unknown as { forcedColorRules?: CSSMediaRule[] };
      for (const rule of page.forcedColorRules ?? []) rule.media.mediaText = '(forced-colors: active)';
      const rules: CSSMediaRule[] = [];
      const visit = (list: CSSRuleList) => {
        for (const rule of list) {
          if (
            rule instanceof CSSMediaRule &&
            /^\(\s*forced-colors\s*:\s*active\s*\)$/u.test(rule.media.mediaText)
          )
            rules.push(rule);
          else if ('cssRules' in rule) visit((rule as CSSGroupingRule).cssRules);
        }
      };
      if (on) for (const sheet of document.styleSheets) visit(sheet.cssRules);
      for (const rule of rules) rule.media.mediaText = 'all';
      page.forcedColorRules = rules;
      return rules.length;
    }, active);
    if (active && !changed)
      throw new UnsupportedError(
        'page.emulateMedia: no style sheet of the page has a rule under @media (forced-colors: active).',
      );
    this.owner.substituted('Forced colours: the rules of the application apply, not the system palette.');
  }

  /** A picture of the window's content, as the compositor received it. */
  async screenshot(
    options: { path?: string; timeout?: number } & Record<string, unknown> = {},
  ): Promise<Buffer> {
    const other = Object.keys(options).filter((key) => !['path', 'timeout', 'type'].includes(key));
    if (other.length || (options.type !== undefined && options.type !== 'png'))
      throw new UnsupportedError(
        `page.screenshot: only { path, timeout } are implemented by the Tauri driver (asked for ${[...other, 'type'].join(', ')}).`,
      );
    if (this.closed) throw new TargetClosedError();
    // What changed last is drawn before the picture is taken.
    await this.call('frames', [], 5000).catch(() => undefined);
    const image = await this.owner.session.screenshot(this.handle);
    if (options.path) {
      await mkdir(dirname(options.path), { recursive: true });
      await writeFile(options.path, image);
    }
    return image;
  }
}

function looksLikeFunction(text: string): boolean {
  const trimmed = text.trim();
  return /^(?:async\s+)?(?:function\b|\([^)]*\)\s*=>|[\w$]+\s*=>)/u.test(trimmed);
}

/** The error a failed call throws: Playwright's title, the cause and the call log. */
function wrapFailure(progress: Progress, error: unknown): Error {
  if (error instanceof TimeoutError && error.message.startsWith(`${progress.title}:`)) return error;
  if (error instanceof UnsupportedError || error instanceof TargetClosedError) return error;
  if (error instanceof Error) return progress.failure(error);
  return progress.failure(new Error(String(error)));
}

async function expectLoop(
  page: TauriPage,
  selector: string | null,
  expression: string,
  options: Record<string, unknown>,
): Promise<ExpectResult> {
  const { timeout, ...rest } = options;
  // Playwright's own bookkeeping, which the page has no use for.
  delete rest.signal;
  delete rest.title;
  const isNot = !!rest.isNot;
  const parameters = { ...rest, expression, isNot };
  const progress = page.progress('expect', typeof timeout === 'number' ? timeout : 0);
  if (selector !== null) progress.log(`waiting for ${describeLocator(selector)}`);
  const isArray = expression === 'to.have.count' || expression.endsWith('.array');
  let last: { received: ExpectResult['received'] | undefined; errorMessage: string | undefined } | undefined;

  const once = async (): Promise<boolean> => {
    const budget = Math.max(1000, Math.min(progress.remaining() + 1000, 30_000));
    const result = (await page.call('expectOnce', [selector, parameters], budget)) as {
      matches: boolean;
      missing: boolean;
      log: string[];
      received?: { value: unknown; ariaSnapshot?: string };
    };
    for (const line of result.log) progress.log(line);
    if (result.matches !== isNot) return true;
    const received = result.received
      ? { value: decodeValue(result.received.value), ariaSnapshot: result.received.ariaSnapshot }
      : undefined;
    last = { received, errorMessage: result.missing ? 'element(s) not found' : undefined };
    if (!result.missing && !isArray && !Array.isArray(received?.value))
      progress.log(`  unexpected value "${String(received?.value)}"`);
    return false;
  };

  try {
    // One attempt at once, then Playwright's pauses.
    try {
      if (await once()) return { matches: !isNot };
    } catch (error) {
      if (isFinal(error)) throw error;
    }
    await retry(progress, backoff(progress.timeout), async () => ((await once()) ? true : again));
    return { matches: !isNot };
  } catch (error) {
    if (error instanceof UnsupportedError) throw error;
    const result: ExpectResult = { matches: isNot, log: progress.lines };
    if (error instanceof PageScriptError) result.errorMessage = `Error: ${error.message}`;
    else if (error instanceof TargetClosedError) {
      progress.log(error.message);
      result.errorMessage = `Error: ${error.message}`;
    } else if (last) {
      if (last.received) result.received = last.received;
      if (last.errorMessage) result.errorMessage = `Error: ${last.errorMessage}`;
    }
    if (error instanceof TimeoutError) result.timedOut = true;
    else if (!(error instanceof PageScriptError) && !(error instanceof TargetClosedError)) throw error;
    return result;
  }
}

export interface LocatorOptions {
  hasText?: string | RegExp;
  hasNotText?: string | RegExp;
  has?: TauriLocator;
  hasNot?: TauriLocator;
  visible?: boolean;
}

interface ActionOptions {
  timeout?: number;
  force?: boolean;
  trial?: boolean;
  position?: { x: number; y: number };
  modifiers?: string[];
  button?: MouseButton;
  clickCount?: number;
  delay?: number;
}

/** Leaves out what was not given, for callers that pass options on. */
function given<Options extends object>(
  options: Options,
): { [Key in keyof Options]: Exclude<Options[Key], undefined> } {
  return Object.fromEntries(Object.entries(options).filter(([, value]) => value !== undefined)) as {
    [Key in keyof Options]: Exclude<Options[Key], undefined>;
  };
}

const forcedScroll = [
  undefined,
  { block: 'end', inline: 'end', behavior: 'instant' },
  { block: 'center', inline: 'center', behavior: 'instant' },
  { block: 'start', inline: 'start', behavior: 'instant' },
] as const;

/** Playwright's pauses between attempts of one action on an element that was found. */
const actionPauses = [0, 20, 100, 100, 500];

export class TauriLocator {
  readonly _apiName = 'Locator';
  readonly _selector: string;
  private readonly owner: TauriPage;

  constructor(page: TauriPage, selector: string, options?: LocatorOptions) {
    this.owner = page;
    const filter: LocatorFilter | undefined = options && {
      hasText: options.hasText,
      hasNotText: options.hasNotText,
      has: options.has && { selector: sameFrame(page, options.has, 'has')._selector },
      hasNot: options.hasNot && { selector: sameFrame(page, options.hasNot, 'hasNot')._selector },
      visible: options.visible,
    };
    this._selector = selectors.filtered(selector, filter);
    // Fails here, where the test wrote it, with Playwright's own message.
    checkSelector(this._selector);
    return guarded(this, 'locator');
  }

  get selector(): string {
    return this._selector;
  }

  page(): TauriPage {
    return this.owner;
  }

  toString(): string {
    return describeLocator(this._selector);
  }

  _expect(expression: string, options: Record<string, unknown>): Promise<ExpectResult> {
    return expectLoop(this.owner, this._selector, expression, options);
  }

  // Narrowing ------------------------------------------------------------------------------------

  locator(selectorOrLocator: string | TauriLocator, options?: LocatorOptions): TauriLocator {
    if (typeof selectorOrLocator === 'string')
      return new TauriLocator(this.owner, selectors.chained(this._selector, selectorOrLocator), options);
    return new TauriLocator(
      this.owner,
      selectors.chainedLocator(this._selector, sameFrame(this.owner, selectorOrLocator, 'inner')._selector),
      options,
    );
  }

  filter(options?: LocatorOptions): TauriLocator {
    return new TauriLocator(this.owner, this._selector, options);
  }

  first(): TauriLocator {
    return new TauriLocator(this.owner, selectors.nth(this._selector, 0));
  }

  last(): TauriLocator {
    return new TauriLocator(this.owner, selectors.nth(this._selector, -1));
  }

  nth(index: number): TauriLocator {
    return new TauriLocator(this.owner, selectors.nth(this._selector, index));
  }

  and(other: TauriLocator): TauriLocator {
    return new TauriLocator(
      this.owner,
      selectors.and(this._selector, sameFrame(this.owner, other, 'and')._selector),
    );
  }

  or(other: TauriLocator): TauriLocator {
    return new TauriLocator(
      this.owner,
      selectors.or(this._selector, sameFrame(this.owner, other, 'or')._selector),
    );
  }

  getByRole(role: string, options?: ByRoleOptions): TauriLocator {
    return this.locator(selectors.role(role, options));
  }

  getByTestId(testId: string | RegExp): TauriLocator {
    return this.locator(selectors.testId(testId));
  }

  getByText(text: string | RegExp, options?: ByTextOptions): TauriLocator {
    return this.locator(selectors.text(text, options));
  }

  getByLabel(text: string | RegExp, options?: ByTextOptions): TauriLocator {
    return this.locator(selectors.label(text, options));
  }

  getByTitle(text: string | RegExp, options?: ByTextOptions): TauriLocator {
    return this.locator(selectors.title(text, options));
  }

  getByPlaceholder(text: string | RegExp, options?: ByTextOptions): TauriLocator {
    return this.locator(selectors.placeholder(text, options));
  }

  getByAltText(text: string | RegExp, options?: ByTextOptions): TauriLocator {
    return this.locator(selectors.altText(text, options));
  }

  // Reading --------------------------------------------------------------------------------------

  async count(): Promise<number> {
    return (await this.owner.call('count', [this._selector])) as number;
  }

  async all(): Promise<TauriLocator[]> {
    return Array.from({ length: await this.count() }, (_, index) => this.nth(index));
  }

  evaluate(callable: PageFunction, argument?: unknown, options: { timeout?: number } = {}): Promise<unknown> {
    return this.owner.run(
      'locator.evaluate',
      callable,
      { selector: this._selector },
      argument,
      false,
      options.timeout,
    );
  }

  evaluateAll(callable: PageFunction, argument?: unknown): Promise<unknown> {
    return this.owner.run(
      'locator.evaluateAll',
      callable,
      { selector: this._selector, all: true },
      argument,
      false,
    );
  }

  evaluateHandle(callable: PageFunction, argument?: unknown): Promise<unknown> {
    return this.owner.run('locator.evaluateHandle', callable, { selector: this._selector }, argument, true);
  }

  private read(title: string, body: string, argument?: unknown, timeout?: number): Promise<unknown> {
    return this.owner.run(
      title,
      `(element, argument) => ${body}`,
      { selector: this._selector },
      argument,
      false,
      timeout,
    );
  }

  textContent(options: { timeout?: number } = {}): Promise<string | null> {
    return this.read('locator.textContent', 'element.textContent', undefined, options.timeout) as Promise<
      string | null
    >;
  }

  innerText(options: { timeout?: number } = {}): Promise<string> {
    return this.read('locator.innerText', 'element.innerText', undefined, options.timeout) as Promise<string>;
  }

  innerHTML(options: { timeout?: number } = {}): Promise<string> {
    return this.read('locator.innerHTML', 'element.innerHTML', undefined, options.timeout) as Promise<string>;
  }

  getAttribute(name: string, options: { timeout?: number } = {}): Promise<string | null> {
    return this.read(
      'locator.getAttribute',
      'element.getAttribute(argument)',
      name,
      options.timeout,
    ) as Promise<string | null>;
  }

  inputValue(options: { timeout?: number } = {}): Promise<string> {
    return this.read(
      'locator.inputValue',
      `(() => {
        const control = element.matches('input, textarea, select') ? element : element.closest('label')?.control;
        if (!control) throw new Error('Node is not an <input>, <textarea> or <select> element');
        return control.value;
      })()`,
      undefined,
      options.timeout,
    ) as Promise<string>;
  }

  allTextContents(): Promise<string[]> {
    return this.evaluateAll('(elements) => elements.map((element) => element.textContent || "")') as Promise<
      string[]
    >;
  }

  allInnerTexts(): Promise<string[]> {
    return this.evaluateAll('(elements) => elements.map((element) => element.innerText)') as Promise<
      string[]
    >;
  }

  /** The element's box in the viewport, or `null` when it is not rendered. */
  async boundingBox(
    options: { timeout?: number } = {},
  ): Promise<{ x: number; y: number; width: number; height: number } | null> {
    return (await this.read(
      'locator.boundingBox',
      `(() => {
        if (!element.getClientRects().length) return null;
        const rect = element.getBoundingClientRect();
        return { x: rect.x, y: rect.y, width: rect.width, height: rect.height };
      })()`,
      undefined,
      options.timeout,
    )) as { x: number; y: number; width: number; height: number } | null;
  }

  async ariaSnapshot(options: { timeout?: number } = {}): Promise<string> {
    return (await this.simple('locator.ariaSnapshot', 'ariaSnapshot', [], options.timeout)) as string;
  }

  /** A state without waiting for it. A locator that matches nothing is not visible. */
  private async stateNow(name: string): Promise<{ matches: boolean } | undefined> {
    const result = (await this.owner.call('state', [this._selector, name])) as ActionResult;
    return result.status === 'done' ? (result.value as { matches: boolean }) : undefined;
  }

  async isVisible(): Promise<boolean> {
    return (await this.stateNow('visible'))?.matches ?? false;
  }

  async isHidden(): Promise<boolean> {
    return (await this.stateNow('hidden'))?.matches ?? true;
  }

  /** A state of an element that has to exist: waits for the element, not for the state. */
  private async stateOf(title: string, name: string, timeout?: number): Promise<boolean> {
    const progress = this.owner.progress(title, timeout ?? 0);
    progress.log(`waiting for ${this.toString()}`);
    try {
      return await retry(progress, backoff(progress.timeout), async () => {
        const result = await this.stateNow(name);
        return result ? result.matches : again;
      });
    } catch (error) {
      throw wrapFailure(progress, error);
    }
  }

  isChecked(options: { timeout?: number } = {}): Promise<boolean> {
    return this.stateOf('locator.isChecked', 'checked', options.timeout);
  }

  isEnabled(options: { timeout?: number } = {}): Promise<boolean> {
    return this.stateOf('locator.isEnabled', 'enabled', options.timeout);
  }

  isDisabled(options: { timeout?: number } = {}): Promise<boolean> {
    return this.stateOf('locator.isDisabled', 'disabled', options.timeout);
  }

  isEditable(options: { timeout?: number } = {}): Promise<boolean> {
    return this.stateOf('locator.isEditable', 'editable', options.timeout);
  }

  async waitFor(
    options: { state?: 'attached' | 'detached' | 'visible' | 'hidden'; timeout?: number } = {},
  ): Promise<void> {
    const state = options.state ?? 'visible';
    const result = await this._expect(`to.be.${state}`, { isNot: false, timeout: options.timeout ?? 0 });
    if (result.matches) return;
    const progress = this.owner.progress('locator.waitFor', options.timeout ?? 0);
    for (const line of result.log ?? []) progress.log(line);
    if (result.errorMessage && !result.timedOut)
      throw progress.failure(new Error(result.errorMessage.replace(/^Error: /u, '')));
    throw progress.timeoutError();
  }

  // Acting ---------------------------------------------------------------------------------------

  /**
   * An operation of the runtime on the one element of this locator, repeated while the element is
   * missing, detached or not yet in the state the operation needs.
   */
  private async simple(
    title: string,
    operation: string,
    args: unknown[],
    timeout?: number,
  ): Promise<unknown> {
    const progress = this.owner.progress(title, timeout ?? 0);
    progress.log(`waiting for ${this.toString()}`);
    let attempts = 0;
    try {
      return await retry(progress, backoff(progress.timeout), async () => {
        const result = (await this.owner.call(operation, [this._selector, ...args])) as ActionResult;
        for (const line of result.log ?? []) progress.log(line);
        switch (result.status) {
          case 'done':
            return result.value;
          case 'missing':
            return again;
          case 'error:notconnected':
            progress.log('element was detached from the DOM, retrying');
            return again;
          case 'missing-state':
            progress.log(`  element is not ${result.state}`);
            break;
          case 'error:optionsnotfound':
            progress.log('  did not find some options');
            break;
          case 'error:optionnotenabled':
            progress.log('  option being selected is not enabled');
            break;
          default:
            throw new PageScriptError('Error', describeStatus(result.status), '');
        }
        attempts += 1;
        await progress.pause(actionPauses[Math.min(attempts, actionPauses.length - 1)] ?? 500);
        return again;
      });
    } catch (error) {
      throw wrapFailure(progress, error);
    }
  }

  /** A pointer action: wait until the element can take it, perform it, and check that it did. */
  private async pointer(
    title: string,
    name: string,
    kind: 'mouse' | 'hover' | 'drag',
    waitForEnabled: boolean,
    options: ActionOptions,
    perform: (point: { x: number; y: number }) => Promise<void>,
  ): Promise<void> {
    const progress = this.owner.progress(title, options.timeout ?? 0);
    progress.log(`waiting for ${this.toString()}`);
    let attempts = 0;
    try {
      await retry(progress, backoff(progress.timeout), async () => {
        if (attempts) {
          progress.log(`retrying ${name} action${options.trial ? ' (trial run)' : ''}`);
          const pause = actionPauses[Math.min(attempts - 1, actionPauses.length - 1)] ?? 500;
          if (pause) {
            progress.log(`  waiting ${pause}ms`);
            await progress.pause(pause);
          }
        } else progress.log(`attempting ${name} action${options.trial ? ' (trial run)' : ''}`);
        const expected = waitForEnabled ? 'visible, enabled and stable' : 'visible and stable';
        if (!options.force) progress.log(`  waiting for element to be ${expected}`);
        const prepared = (await this.owner.call('prepare', [
          this._selector,
          {
            strict: true,
            states: waitForEnabled ? ['visible', 'enabled', 'stable'] : ['visible', 'stable'],
            scroll: forcedScroll[attempts % forcedScroll.length],
            position: options.position,
            action: kind,
            force: !!options.force,
            trial: !!options.trial,
          },
        ])) as ActionResult;
        for (const line of prepared.log ?? []) progress.log(line);
        switch (prepared.status) {
          case 'ready':
            break;
          case 'missing':
            return again;
          case 'error:notconnected':
            progress.log('element was detached from the DOM, retrying');
            return again;
          case 'missing-state':
            progress.log(`  element is not ${prepared.state}`);
            attempts += 1;
            return again;
          case 'error:notvisible':
            progress.log('  element is not visible');
            attempts += 1;
            return again;
          case 'error:notinviewport':
            progress.log('  element is outside of the viewport');
            attempts += 1;
            return again;
          case 'intercepted':
            progress.log(`  ${prepared.by} intercepts pointer events`);
            attempts += 1;
            return again;
          default:
            throw new PageScriptError('Error', describeStatus(prepared.status), '');
        }
        if (!options.force) progress.log(`  element is ${expected}`);
        progress.log('  scrolling into view if needed');
        progress.log('  done scrolling');
        const point = prepared.point ?? { x: 0, y: 0 };
        if (options.trial) {
          await this.owner.call('finish', []);
          progress.log('  trial run finished');
          return true;
        }
        progress.log(`  performing ${name} action`);
        let failure: unknown;
        try {
          await perform(point);
        } catch (error) {
          failure = error;
        }
        // Always read the interceptor back: it must not stay on the page.
        const finished = (await this.owner
          .call('finish', [])
          .catch(() => ({ status: 'done' }))) as ActionResult;
        if (failure !== undefined) throw failure;
        if (finished.status === 'intercepted') {
          // The action did not reach the element: something else took the events. Repeat it.
          progress.log(`  ${finished.by} intercepts pointer events`);
          attempts += 1;
          return again;
        }
        progress.log(`  ${name} action done`);
        return true;
      });
    } catch (error) {
      throw wrapFailure(progress, error);
    }
  }

  private modifiers(options: ActionOptions) {
    return this.owner.keyboard.modifierTicks(options.modifiers ?? []);
  }

  click(options: ActionOptions = {}): Promise<void> {
    return this.pointer('locator.click', 'click', 'mouse', true, options, (point) =>
      this.owner.mouse.click(
        point.x,
        point.y,
        given({
          button: options.button,
          clickCount: options.clickCount,
          delay: options.delay,
          modifiers: this.modifiers(options),
        }),
      ),
    );
  }

  dblclick(options: ActionOptions = {}): Promise<void> {
    return this.pointer('locator.dblclick', 'dblclick', 'mouse', true, options, (point) =>
      this.owner.mouse.click(
        point.x,
        point.y,
        given({
          button: options.button,
          clickCount: 2,
          delay: options.delay,
          modifiers: this.modifiers(options),
        }),
      ),
    );
  }

  hover(options: ActionOptions = {}): Promise<void> {
    return this.pointer('locator.hover', 'hover', 'hover', false, options, (point) =>
      this.owner.mouse.moveWith(point.x, point.y, this.modifiers(options)),
    );
  }

  async fill(value: string, options: { timeout?: number; force?: boolean } = {}): Promise<void> {
    const result = await this.simple('locator.fill', 'fill', [value, !!options.force], options.timeout);
    // The field has the focus and its content is selected: an empty value is a real Delete.
    if (result === 'needsdelete') await this.owner.keyboard.press('Delete');
  }

  clear(options: { timeout?: number; force?: boolean } = {}): Promise<void> {
    return this.fill('', options);
  }

  async press(key: string, options: { timeout?: number; delay?: number } = {}): Promise<void> {
    await this.simple('locator.press', 'focus', [true], options.timeout);
    await this.owner.keyboard.press(key, given({ delay: options.delay }));
  }

  async pressSequentially(text: string, options: { timeout?: number; delay?: number } = {}): Promise<void> {
    await this.simple('locator.pressSequentially', 'focus', [true], options.timeout);
    await this.owner.keyboard.type(text, given({ delay: options.delay }));
  }

  async focus(options: { timeout?: number } = {}): Promise<void> {
    await this.simple('locator.focus', 'focus', [false], options.timeout);
  }

  async blur(options: { timeout?: number } = {}): Promise<void> {
    await this.simple('locator.blur', 'blur', [], options.timeout);
  }

  async selectText(options: { timeout?: number; force?: boolean } = {}): Promise<void> {
    await this.simple('locator.selectText', 'selectText', [!!options.force], options.timeout);
  }

  async scrollIntoViewIfNeeded(options: { timeout?: number } = {}): Promise<void> {
    await this.simple('locator.scrollIntoViewIfNeeded', 'scrollIntoView', [], options.timeout);
  }

  async selectOption(
    values:
      | string
      | string[]
      | { value?: string; label?: string; index?: number }
      | { value?: string; label?: string; index?: number }[]
      | null,
    options: { timeout?: number; force?: boolean } = {},
  ): Promise<string[]> {
    const list = values === null ? [] : Array.isArray(values) ? values : [values];
    const wanted = list.map((value) => (typeof value === 'string' ? { valueOrLabel: value } : value));
    return (await this.simple(
      'locator.selectOption',
      'selectOption',
      [wanted, !!options.force],
      options.timeout,
    )) as string[];
  }

  private async setCheckedState(title: string, checked: boolean, options: ActionOptions): Promise<void> {
    const read = async () => {
      const state = (await this.owner.call('state', [this._selector, 'checked'])) as ActionResult;
      return state.status === 'done' ? (state.value as { matches: boolean; isRadio?: boolean }) : undefined;
    };
    // The element is waited for by the click; a state that is already right needs no click.
    const before = await read();
    if (before && before.matches === checked) return;
    if (before && !checked && before.isRadio)
      throw new Error(
        `${title}: Cannot uncheck radio button. Radio buttons can only be unchecked by selecting another radio button in the same group.`,
      );
    await this.pointer(title, 'click', 'mouse', true, options, (point) =>
      this.owner.mouse.click(point.x, point.y, { modifiers: this.modifiers(options) }),
    );
    if (options.trial) return;
    const after = await read();
    if (after && after.matches !== checked)
      throw new Error(`${title}: Clicking the checkbox did not change its state`);
  }

  check(options: ActionOptions = {}): Promise<void> {
    return this.setCheckedState('locator.check', true, options);
  }

  uncheck(options: ActionOptions = {}): Promise<void> {
    return this.setCheckedState('locator.uncheck', false, options);
  }

  setChecked(checked: boolean, options: ActionOptions = {}): Promise<void> {
    return this.setCheckedState('locator.setChecked', checked, options);
  }

  /**
   * Drags this element onto `target`.
   *
   * WebKitGTK starts an HTML drag through the compositor, and WebDriver's pointer cannot start a
   * compositor drag. For a `draggable` element the driver therefore sends the drag events itself
   * (see `dragAndDrop` in `page-runtime.ts`): the application's handlers run, but the events are
   * not trusted and nothing is drawn. The substitution is recorded on the test as an annotation.
   * Other elements are dragged with the real pointer.
   */
  async dragTo(target: TauriLocator, options: { timeout?: number } = {}): Promise<void> {
    const other = sameFrame(this.owner, target, 'target');
    const draggable = await this.read(
      'locator.dragTo',
      '!!element.closest(\'[draggable="true"]\')',
      undefined,
      options.timeout,
    );
    if (!draggable) {
      await this.pointer('locator.dragTo', 'move and down', 'mouse', false, options, async (point) => {
        await this.owner.mouse.move(point.x, point.y);
        await this.owner.mouse.down();
      });
      await other.pointer('locator.dragTo', 'move and up', 'drag', false, options, async (point) => {
        await this.owner.mouse.move(point.x, point.y);
        await this.owner.mouse.up();
      });
      return;
    }
    // Both ends are waited for and scrolled into view as for a real drag.
    await this.pointer(
      'locator.dragTo',
      'move',
      'hover',
      false,
      { ...options, trial: true },
      async () => undefined,
    );
    await other.pointer(
      'locator.dragTo',
      'move',
      'hover',
      false,
      { ...options, trial: true, force: true },
      async () => undefined,
    );
    this.owner.owner.substituted(
      'locator.dragTo on a draggable element: HTML drag events were dispatched by the driver (untrusted), because WebDriver cannot start a compositor drag in WebKitGTK',
    );
    await this.simple('locator.dragTo', 'dragAndDrop', [other._selector], options.timeout);
  }
}

function sameFrame(page: TauriPage, locator: TauriLocator, role: string): TauriLocator {
  if (locator.page() !== page) throw new Error(`The "${role}" locator must belong to the same page.`);
  return locator;
}

function describeStatus(status: string): string {
  if (status === 'error:notfillable') return 'Element is not an <input>, <textarea> or <select> element';
  if (status.startsWith('error:')) return `Element ${status.slice('error:'.length)}`;
  return status;
}

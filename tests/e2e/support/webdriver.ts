/**
 * A W3C WebDriver client: the commands the page layer needs and nothing else.
 *
 * A session has one current window, so every command runs through one queue and names the window
 * it is for; the session switches only when the window changes. What differs between systems is
 * the {@link WebDriverEndpoint}: which server to talk to and which capabilities start the
 * application.
 */

/** Where a WebDriver server is and how it starts the application. The seam between systems. */
export interface WebDriverEndpoint {
  /** The address of the server, without a trailing slash. */
  readonly base: string;
  /** `alwaysMatch` capabilities that name the application binary and its arguments. */
  readonly capabilities: Record<string, unknown>;
  /** Where this server departs from the protocol in a way the driver has to make up for. */
  readonly quirks: WebDriverQuirks;
}

export interface WebDriverQuirks {
  /**
   * The release of the right or middle button reaches the page as a release of the left button,
   * followed by a click (WebKitWebDriver 2.54: `mousedown` button 2, `contextmenu`, then `mouseup`
   * button 0 and `click`), and the server believes the button held from then on, so the page gets
   * no `pointerdown` for the left button any more. Where this is set the driver never sends those
   * two buttons through WebDriver: the application presses and releases them in its web view
   * itself (`pointer.button` of the control channel, `src-tauri/src/e2e/pointer.rs`).
   */
  readonly secondaryReleaseIsPrimary: boolean;
  /**
   * A point of a pointer action counts the pixels of the web view, not those of the page
   * (WebKitWebDriver 2.54): on a page zoomed to 1.25 the point 100,100 is hit at 80,80.
   */
  readonly pointerIgnoresZoom: boolean;
}

export class WebDriverError extends Error {
  /** The error code of the protocol, such as `no such window`. */
  readonly code: string;

  constructor(code: string, message: string) {
    super(`${code}: ${message}`);
    this.name = 'WebDriverError';
    this.code = code;
  }
}

export interface Rect {
  x: number;
  y: number;
  width: number;
  height: number;
}

/** One `actions` source, as the protocol defines it. */
export type ActionSequence =
  | { type: 'key'; id: string; actions: Record<string, unknown>[] }
  | {
      type: 'pointer';
      id: string;
      parameters: { pointerType: 'mouse' };
      actions: Record<string, unknown>[];
    }
  | { type: 'wheel'; id: string; actions: Record<string, unknown>[] }
  | { type: 'none'; id: string; actions: Record<string, unknown>[] };

export class WebDriverSession {
  readonly base: string;
  readonly id: string;
  readonly capabilities: Record<string, unknown>;
  readonly quirks: WebDriverQuirks;
  private current: string | undefined;
  private queue: Promise<unknown> = Promise.resolve();
  private closed = false;

  private constructor(
    base: string,
    id: string,
    capabilities: Record<string, unknown>,
    quirks: WebDriverQuirks,
  ) {
    this.base = base;
    this.id = id;
    this.capabilities = capabilities;
    this.quirks = quirks;
  }

  /** Starts a session, which starts the application. */
  static async create(endpoint: WebDriverEndpoint, timeoutMs = 60_000): Promise<WebDriverSession> {
    const value = (await request(
      endpoint.base,
      'POST',
      '/session',
      { capabilities: { alwaysMatch: endpoint.capabilities } },
      timeoutMs,
    )) as { sessionId: string; capabilities: Record<string, unknown> };
    return new WebDriverSession(endpoint.base, value.sessionId, value.capabilities, endpoint.quirks);
  }

  /** One command at a time: the current window is state of the session. */
  private exclusive<Value>(task: () => Promise<Value>): Promise<Value> {
    const run = this.queue.then(task, task);
    this.queue = run.catch(() => undefined);
    return run;
  }

  private send(method: string, path: string, body?: unknown, timeoutMs?: number): Promise<unknown> {
    if (this.closed) throw new WebDriverError('invalid session id', 'The session has ended.');
    return request(this.base, method, `/session/${this.id}${path}`, body, timeoutMs);
  }

  /** Runs a command with `handle` as the current window. */
  private inWindow<Value>(handle: string, command: () => Promise<Value>): Promise<Value> {
    return this.exclusive(async () => {
      if (this.current !== handle) {
        // Forget the old one first: a failed switch leaves the session's window undefined.
        this.current = undefined;
        await this.send('POST', '/window', { handle });
        this.current = handle;
      }
      try {
        return await command();
      } catch (error) {
        if (error instanceof WebDriverError && error.code === 'no such window') this.current = undefined;
        throw error;
      }
    });
  }

  windowHandles(): Promise<string[]> {
    return this.exclusive(() => this.send('GET', '/window/handles')) as Promise<string[]>;
  }

  execute(handle: string, script: string, args: unknown[] = []): Promise<unknown> {
    return this.inWindow(handle, () => this.send('POST', '/execute/sync', { script, args }));
  }

  /** The script ends by calling its last argument with the result. */
  executeAsync(handle: string, script: string, args: unknown[] = []): Promise<unknown> {
    return this.inWindow(handle, () => this.send('POST', '/execute/async', { script, args }));
  }

  actions(handle: string, actions: ActionSequence[]): Promise<void> {
    return this.inWindow(handle, () => this.send('POST', '/actions', { actions })) as Promise<void>;
  }

  /** Lets go of every key and button the session holds. */
  releaseActions(handle: string): Promise<void> {
    return this.inWindow(handle, () => this.send('DELETE', '/actions')) as Promise<void>;
  }

  async screenshot(handle: string): Promise<Buffer> {
    const encoded = (await this.inWindow(handle, () => this.send('GET', '/screenshot'))) as string;
    return Buffer.from(encoded, 'base64');
  }

  windowRect(handle: string): Promise<Rect> {
    return this.inWindow(handle, () => this.send('GET', '/window/rect')) as Promise<Rect>;
  }

  setWindowRect(handle: string, rect: Partial<Rect>): Promise<Rect> {
    return this.inWindow(handle, () => this.send('POST', '/window/rect', rect)) as Promise<Rect>;
  }

  url(handle: string): Promise<string> {
    return this.inWindow(handle, () => this.send('GET', '/url')) as Promise<string>;
  }

  refresh(handle: string): Promise<void> {
    return this.inWindow(handle, () => this.send('POST', '/refresh', {})) as Promise<void>;
  }

  setTimeouts(timeouts: { script?: number | null; pageLoad?: number; implicit?: number }): Promise<void> {
    return this.exclusive(() => this.send('POST', '/timeouts', timeouts)) as Promise<void>;
  }

  /** Ends the session. The server stops the application it started. */
  async delete(timeoutMs = 10_000): Promise<void> {
    if (this.closed) return;
    await this.exclusive(async () => {
      try {
        await this.send('DELETE', '', undefined, timeoutMs);
      } finally {
        this.closed = true;
      }
    });
  }

  /** Marks the session as over without asking the server, which may be gone. */
  abandon(): void {
    this.closed = true;
  }
}

async function request(
  base: string,
  method: string,
  path: string,
  body: unknown,
  timeoutMs = 300_000,
): Promise<unknown> {
  let response: Response;
  try {
    response = await fetch(`${base}${path}`, {
      method,
      signal: AbortSignal.timeout(timeoutMs),
      ...(body === undefined
        ? {}
        : { headers: { 'content-type': 'application/json; charset=utf-8' }, body: JSON.stringify(body) }),
    });
  } catch (error) {
    const reason =
      error instanceof Error
        ? error.cause instanceof Error
          ? error.cause.message
          : error.message
        : String(error);
    throw new WebDriverError(
      'unknown error',
      `The WebDriver server did not answer ${method} ${path}: ${reason}`,
    );
  }
  const text = await response.text();
  let parsed: { value?: unknown };
  try {
    parsed = JSON.parse(text) as { value?: unknown };
  } catch {
    throw new WebDriverError(
      'unknown error',
      `The WebDriver server answered ${method} ${path} with: ${text.slice(0, 200)}`,
    );
  }
  const value = parsed.value;
  if (!response.ok) {
    const failure = (value ?? {}) as { error?: string; message?: string };
    throw new WebDriverError(failure.error ?? 'unknown error', failure.message ?? `HTTP ${response.status}`);
  }
  return value;
}

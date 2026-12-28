/**
 * Deadlines, the call log and the retry loops of the Tauri page layer, shaped after Playwright's:
 * an action or an assertion is attempted, and while the page is not ready for it the attempt is
 * repeated after a short, growing pause until the deadline. What each attempt found goes into a
 * log that the error of a timeout prints.
 */

export class TimeoutError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'TimeoutError';
  }
}

/** The page or the application is gone. Nothing is retried after this. */
export class TargetClosedError extends Error {
  constructor(message = 'Target page, context or browser has been closed') {
    super(message);
    this.name = 'TargetClosedError';
  }
}

/** An error the page itself raised: a thrown exception, a strict mode violation. Never retried. */
export class PageScriptError extends Error {
  constructor(name: string, message: string, pageStack: string) {
    super(message);
    this.name = name || 'Error';
    if (pageStack) this.stack = `${this.name}: ${message}\n${pageStack}`;
  }
}

/** The driver itself cannot do what was asked. Never retried, never ignored. */
export class UnsupportedError extends Error {
  constructor(message: string) {
    super(message);
    this.name = 'UnsupportedError';
  }
}

export const sleep = (milliseconds: number) => new Promise<void>((done) => setTimeout(done, milliseconds));

export const again = Symbol('again');

export class Progress {
  /** What is running, as Playwright names it: `locator.click`. */
  readonly title: string;
  /** Milliseconds this call was given. `0` is no limit of its own. */
  readonly timeout: number;
  readonly lines: string[] = [];
  private readonly deadline: number;

  /**
   * @param timeout the caller's own limit, `0` for none
   * @param ceiling when the test ends; a call without a limit of its own stops shortly before
   */
  constructor(title: string, timeout: number, ceiling: number) {
    this.title = title;
    const own = timeout > 0 ? Date.now() + timeout : Infinity;
    this.deadline = Math.min(own, ceiling);
    this.timeout =
      timeout > 0 && own <= ceiling ? timeout : Math.max(0, Math.round(this.deadline - Date.now()));
  }

  log(line: string): void {
    // A loop repeats itself: keep the log readable.
    if (this.lines.length < 400) this.lines.push(line);
  }

  remaining(): number {
    return this.deadline - Date.now();
  }

  expired(): boolean {
    return this.remaining() <= 0;
  }

  callLog(): string {
    if (!this.lines.length) return '';
    return `\nCall log:\n${this.lines.map((line) => `  - ${line}`).join('\n')}\n`;
  }

  timeoutError(): TimeoutError {
    return new TimeoutError(`${this.title}: Timeout ${this.timeout}ms exceeded.${this.callLog()}`);
  }

  /** The error of this call for something that is not a timeout, with the log attached. */
  failure(error: Error): Error {
    const wrapped = new (error instanceof TimeoutError ? TimeoutError : Error)(
      `${this.title}: ${error.name === 'Error' ? '' : `${error.name}: `}${error.message}${this.callLog()}`,
    );
    if (!(error instanceof TimeoutError)) wrapped.name = 'Error';
    return wrapped;
  }

  /** Sleeps, but not past the deadline. */
  async pause(milliseconds: number): Promise<void> {
    const allowed = Math.min(milliseconds, this.remaining());
    if (allowed > 0) await sleep(allowed);
  }
}

/** Whether an error ends a retry loop at once. */
export function isFinal(error: unknown): boolean {
  return (
    error instanceof PageScriptError ||
    error instanceof TargetClosedError ||
    error instanceof UnsupportedError ||
    error instanceof TimeoutError
  );
}

/**
 * Repeats `attempt` until it answers something other than {@link again}, pausing as Playwright does
 * between attempts. An attempt that throws something that is not {@link isFinal | final} (the
 * document changed under it) is repeated too.
 */
export async function retry<Value>(
  progress: Progress,
  pauses: readonly number[],
  attempt: (round: number) => Promise<Value | typeof again>,
): Promise<Value> {
  for (let round = 0; ; round += 1) {
    if (round > 0) await progress.pause(pauses[Math.min(round - 1, pauses.length - 1)] ?? 0);
    if (progress.expired()) throw progress.timeoutError();
    try {
      const value = await attempt(round);
      if (value !== again) return value;
    } catch (error) {
      if (isFinal(error)) throw error;
      progress.log(`  ${error instanceof Error ? error.message : String(error)}; retrying`);
    }
    if (progress.expired()) throw progress.timeoutError();
  }
}

/** Playwright's pauses between attempts, shortened for a short deadline. */
export function backoff(timeout: number): number[] {
  const scale = [20, 50, 100, 100, 500];
  if (timeout > 0) while (scale.length && (scale[scale.length - 1] ?? 0) > timeout / 5) scale.pop();
  return scale;
}

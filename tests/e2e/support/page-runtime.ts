/**
 * The half of the page layer that runs inside the web view.
 *
 * {@link installRuntime} is sent to the page as text, together with Playwright's injected script,
 * and leaves one object there. Every operation of a locator is then one call of that object: resolve
 * the selector, check what Playwright checks, and answer in plain data. The retries live on the Node
 * side (`tauri-page.ts`), so that a reload or a new document between two attempts is harmless.
 *
 * Two rules follow from how the script gets there:
 *
 * - The page's content security policy forbids `eval` and `new Function`, also for code that came
 *   in through WebDriver. Whatever has to run in the page is therefore part of the text of a
 *   WebDriver script, never a string handed to an evaluator.
 * - `installRuntime` is serialized with `toString()`. It must not refer to anything outside its own
 *   body: no imports, no helpers, no module constants.
 */

/** The name of the object in the page. Not enumerable, so the application's own code never meets it. */
export const runtimeName = '__gitWorkbenchE2e';

/* eslint-disable @typescript-eslint/no-explicit-any --
   the injected script is Playwright's and has no types here; the runtime is checked by the
   conformance tests instead. */

export function installRuntime(InjectedScript: any, name: string): void {
  const injected = new InjectedScript(window, {
    isUnderTest: false,
    sdkLanguage: 'javascript',
    frameSeq: 0,
    testIdAttributeName: 'data-testid',
    stableRafCount: 1,
    browserName: 'webkit',
    shouldPrependErrorPrefix: false,
    isUtilityWorld: false,
    customEngines: [],
  });
  const builtins = injected.utils.builtins;

  // Values ------------------------------------------------------------------------------------
  // The wire format of values is Playwright's: plain JSON cannot carry `undefined`, `NaN`, dates,
  // or an object that refers to itself.

  const encode = (value: any, seen: Map<object, number>): any => {
    if (value === undefined) return { v: 'undefined' };
    if (value === null) return { v: 'null' };
    if (typeof value === 'number') {
      if (Number.isNaN(value)) return { v: 'NaN' };
      if (value === Infinity) return { v: 'Infinity' };
      if (value === -Infinity) return { v: '-Infinity' };
      if (Object.is(value, -0)) return { v: '-0' };
      return value;
    }
    if (typeof value === 'boolean' || typeof value === 'string') return value;
    if (typeof value === 'bigint') return { bi: value.toString() };
    if (typeof value === 'symbol' || typeof value === 'function') return { v: 'undefined' };
    if (value instanceof Error) return { e: { n: value.name, m: value.message, s: value.stack ?? '' } };
    if (value instanceof Date) return { d: Number.isNaN(value.getTime()) ? '' : value.toISOString() };
    if (value instanceof RegExp) return { r: { p: value.source, f: value.flags } };
    if (typeof URL === 'function' && value instanceof URL) return { u: value.href };
    // What cannot travel: a node, a window, a promise. Playwright answers `undefined` for these too.
    if (value instanceof Node || value === window || typeof value.then === 'function')
      return { v: 'undefined' };
    const known = seen.get(value);
    if (known !== undefined) return { ref: known };
    const id = seen.size + 1;
    seen.set(value, id);
    if (Array.isArray(value)) return { a: value.map((item) => encode(item, seen)), id };
    const members: { k: string; v: any }[] = [];
    for (const key of Object.keys(value)) {
      let member;
      try {
        member = value[key];
      } catch {
        continue;
      }
      members.push({ k: key, v: encode(member, seen) });
    }
    return { o: members, id };
  };

  const decode = (value: any, seen: Map<number, any>): any => {
    if (value === null || typeof value !== 'object') return value;
    if ('v' in value) {
      if (value.v === 'undefined') return undefined;
      if (value.v === 'null') return null;
      if (value.v === 'NaN') return NaN;
      if (value.v === 'Infinity') return Infinity;
      if (value.v === '-Infinity') return -Infinity;
      return -0;
    }
    if ('bi' in value) return BigInt(value.bi);
    if ('d' in value) return new Date(value.d);
    if ('r' in value) return new RegExp(value.r.p, value.r.f);
    if ('u' in value) return new URL(value.u);
    if ('e' in value) {
      const error = new Error(value.e.m);
      error.name = value.e.n;
      error.stack = value.e.s;
      return error;
    }
    if ('ref' in value) return seen.get(value.ref);
    if ('h' in value) return handles.get(value.h);
    if ('a' in value) {
      const items: any[] = [];
      seen.set(value.id, items);
      for (const item of value.a) items.push(decode(item, seen));
      return items;
    }
    const result: Record<string, any> = {};
    seen.set(value.id, result);
    for (const { k, v } of value.o) result[k] = decode(v, seen);
    return result;
  };

  // Handles: values that stay in the page between two calls ------------------------------------

  const handles = new Map<number, any>();
  let lastHandle = 0;

  // What the page said --------------------------------------------------------------------------
  // Console messages and uncaught errors since the last call. They travel back with the answer of
  // the next call, whatever it was.

  const events: any[] = [];
  const remember = (event: any) => {
    if (events.length < 500) events.push(event);
  };
  const preview = (value: any): string => {
    if (typeof value === 'string') return value;
    if (value instanceof Error) return value.stack || `${value.name}: ${value.message}`;
    try {
      const text = JSON.stringify(value);
      return text === undefined ? String(value) : text;
    } catch {
      return String(value);
    }
  };
  const windowConsole = window.console as any;
  for (const level of ['log', 'debug', 'info', 'warn', 'error', 'trace']) {
    const original = windowConsole[level];
    if (typeof original !== 'function') continue;
    windowConsole[level] = function (...args: any[]) {
      remember({
        kind: 'console',
        type: level === 'warn' ? 'warning' : level,
        text: args.map(preview).join(' '),
      });
      return original.apply(this, args);
    };
  }
  window.addEventListener('error', (event) => {
    const error = (event as ErrorEvent).error;
    remember({
      kind: 'pageerror',
      name: error?.name ?? 'Error',
      message: error?.message ?? (event as ErrorEvent).message ?? 'Unknown error',
      stack: error?.stack ?? '',
    });
  });
  window.addEventListener('unhandledrejection', (event) => {
    const reason = (event as PromiseRejectionEvent).reason;
    remember({
      kind: 'pageerror',
      name: reason?.name ?? 'Error',
      message: reason instanceof Error ? reason.message : preview(reason),
      stack: reason?.stack ?? '',
    });
  });

  // Selectors -----------------------------------------------------------------------------------

  const queryAll = (selector: string): Element[] =>
    injected.querySelectorAll(injected.parseSelector(selector), document);

  /** The one element of a strict locator. Throws Playwright's strict mode violation for several. */
  const queryOne = (selector: string): Element | undefined =>
    injected.querySelector(injected.parseSelector(selector), document, true) ?? undefined;

  const describeResolved = (elements: Element[]): string =>
    elements.length > 1
      ? `  locator resolved to ${elements.length} elements. Proceeding with the first one: ${injected.previewNode(elements[0])}`
      : `  locator resolved to ${injected.previewNode(elements[0])}`;

  // Pointer actions -----------------------------------------------------------------------------

  let interceptor: { stop: () => any } | undefined;

  const clickablePoint = (element: Element): any => {
    const width = window.innerWidth;
    const height = window.innerHeight;
    const rects = [...element.getClientRects()];
    if (!rects.length) return 'error:notvisible';
    // The first box of the element that is inside the viewport, cut to the viewport, as Playwright
    // does with the element's content quads.
    for (const rect of rects) {
      const left = Math.min(Math.max(rect.left, 0), width);
      const right = Math.min(Math.max(rect.right, 0), width);
      const top = Math.min(Math.max(rect.top, 0), height);
      const bottom = Math.min(Math.max(rect.bottom, 0), height);
      if ((right - left) * (bottom - top) > 0.99)
        return {
          point: { x: (left + right) / 2, y: (top + bottom) / 2 },
          box: { x: left, y: top, width: right - left, height: bottom - top },
        };
    }
    return 'error:notinviewport';
  };

  const offsetPoint = (element: Element, position: { x: number; y: number }): any => {
    const rect = element.getBoundingClientRect();
    if (!rect.width && !rect.height && !element.getClientRects().length) return 'error:notvisible';
    const border = injected.getElementBorderWidth(element);
    return {
      point: { x: rect.left + border.left + position.x, y: rect.top + border.top + position.y },
      box: { x: rect.left, y: rect.top, width: rect.width, height: rect.height },
    };
  };

  /**
   * Everything a pointer action does before the pointer moves: the element is there, in the state
   * the action needs, scrolled into view, and what is at the point is the element itself. Leaves an
   * interceptor behind that {@link finish} reads after the pointer has acted.
   */
  const prepare = async (selector: string, options: any): Promise<any> => {
    const elements = options.strict ? [queryOne(selector)].filter(Boolean) : queryAll(selector);
    const element = elements[0] as Element | undefined;
    if (!element) return { status: 'missing' };
    const log = [describeResolved(elements as Element[])];
    if (!options.force) {
      const missing = await injected.checkElementStates(element, options.states);
      if (missing === 'error:notconnected') return { status: 'error:notconnected', log };
      if (missing) return { status: 'missing-state', state: missing.missingState, log };
    }
    if (!element.isConnected) return { status: 'error:notconnected', log };
    if (options.scroll) (element as HTMLElement).scrollIntoView(options.scroll);
    else if (typeof (element as any).scrollIntoViewIfNeeded === 'function')
      (element as any).scrollIntoViewIfNeeded(true);
    else element.scrollIntoView({ block: 'center', inline: 'center', behavior: 'instant' as ScrollBehavior });
    const located = options.position ? offsetPoint(element, options.position) : clickablePoint(element);
    if (typeof located === 'string') return { status: located, log };
    const point = { x: Math.round(located.point.x), y: Math.round(located.point.y) };
    if (!options.force) {
      finish();
      const handle = injected.setupHitTargetInterceptor(element, options.action, point, !!options.trial);
      if (handle === 'error:notconnected') return { status: handle, log };
      if (typeof handle === 'string') return { status: 'intercepted', by: handle, log };
      interceptor = handle;
      if (options.action === 'mouse' && !options.trial) released = watchRelease(element, point);
    }
    return { status: 'ready', point, box: located.box, log };
  };

  /**
   * The interceptor looks only at where the pointer was pressed. When the layout moves before it is
   * released, the browser sends the click to an element around both places, and nothing happens.
   */
  let released: (() => boolean) | undefined;
  const watchRelease = (element: Element, point: { x: number; y: number }): (() => boolean) => {
    let hit = false;
    let missed = false;
    const listener = (event: MouseEvent) => {
      if (!event.isTrusted || !element.isConnected) return;
      const box = element.getBoundingClientRect();
      const inside =
        point.x >= box.left && point.x <= box.right && point.y >= box.top && point.y <= box.bottom;
      if (inside || element.contains(event.composedPath()[0] as Node)) hit = true;
      else missed = true;
    };
    window.addEventListener('click', listener, { capture: true });
    return () => {
      window.removeEventListener('click', listener, { capture: true });
      return missed && !hit;
    };
  };

  /** What the page saw of the pointer action: `done`, or what took the events instead. */
  const finish = (): any => {
    const result = interceptor ? interceptor.stop() : 'done';
    const missed = released?.() ?? false;
    interceptor = undefined;
    released = undefined;
    if (result !== 'done')
      return { status: 'intercepted', by: result.hitTargetDescription ?? String(result) };
    return missed
      ? { status: 'intercepted', by: 'the element moved during the click, which' }
      : { status: 'done' };
  };

  // Other actions -------------------------------------------------------------------------------

  /** Calls `task` with the element of a strict locator, in the states it needs. */
  const withElement = async (
    selector: string,
    states: string[],
    task: (element: Element) => any,
  ): Promise<any> => {
    const element = queryOne(selector);
    if (!element) return { status: 'missing' };
    const log = [describeResolved([element])];
    if (states.length) {
      const missing = await injected.checkElementStates(element, states);
      if (missing === 'error:notconnected') return { status: 'error:notconnected', log };
      if (missing) return { status: 'missing-state', state: missing.missingState, log };
    }
    const result = await task(element);
    if (typeof result === 'string' && result.startsWith('error:')) return { status: result, log };
    return { status: 'done', value: result, log };
  };

  /**
   * React puts a `value` of its own on every field, to learn of the values the page itself sets. It
   * ignores the event of a field that it has seen set. Playwright's script sets the value of a date
   * or a slider from a world of its own, where that property does not exist; this one runs in the
   * page, so the property is out of the way until the event tells the page of the new value.
   */
  const unobserved = <T>(element: Element, task: () => T): T => {
    const own = Object.getOwnPropertyDescriptor(element, 'value');
    if (!own?.configurable) return task();
    const restore = () => {
      window.removeEventListener('input', restore, true);
      Object.defineProperty(element, 'value', own);
    };
    delete (element as any).value;
    window.addEventListener('input', restore, true);
    try {
      return task();
    } finally {
      restore();
    }
  };

  const fill = (selector: string, value: string, force: boolean) =>
    withElement(selector, force ? [] : ['visible', 'enabled', 'editable'], (element) => {
      const result = unobserved(element, () => injected.fill(element, value));
      if (result !== 'needsinput') return result;
      // The element has the focus and its content is selected. A value goes in through the
      // editor, as typed text does; an empty one is left to a real Delete key.
      if (!value) return 'needsdelete';
      document.execCommand('insertText', false, value);
      return 'done';
    });

  const selectOption = (selector: string, options: any[], force: boolean) =>
    withElement(selector, force ? [] : ['visible', 'enabled'], (element) =>
      injected.selectOptions(element, options),
    );

  const focus = (selector: string, resetSelection: boolean) =>
    withElement(selector, [], (element) => injected.focusNode(element, resetSelection));

  const blur = (selector: string) => withElement(selector, [], (element) => injected.blurNode(element));

  const selectText = (selector: string, force: boolean) =>
    withElement(selector, force ? [] : ['visible'], (element) => injected.selectText(element));

  const scrollIntoView = (selector: string) =>
    withElement(selector, ['stable'], (element) => {
      if (typeof (element as any).scrollIntoViewIfNeeded === 'function')
        (element as any).scrollIntoViewIfNeeded(true);
      else element.scrollIntoView({ block: 'center', inline: 'center' });
      return 'done';
    });

  /** One state of the element, without waiting: `checked`, `visible`, `enabled` and the like. */
  const state = (selector: string, name: string): any => {
    const element = queryOne(selector);
    if (!element) return { status: 'missing' };
    const result = injected.elementState(element, name);
    if (result.received === 'error:notconnected') return { status: 'error:notconnected' };
    return {
      status: 'done',
      value: { matches: result.matches, received: result.received, isRadio: result.isRadio },
    };
  };

  /**
   * HTML drag and drop, as events. WebKitGTK starts a real drag through the compositor, which
   * WebDriver's pointer cannot do, so this dispatches the event sequence of a drag from the middle
   * of the source to the middle of the target with one shared `DataTransfer`. The events are not
   * trusted, and no drag image or compositor feedback exists.
   */
  const dragAndDrop = (source: string, target: string): any => {
    const from = queryOne(source);
    const to = queryOne(target);
    if (!from || !to) return { status: 'missing' };
    const middle = (element: Element) => {
      const rect = element.getBoundingClientRect();
      return { clientX: rect.left + rect.width / 2, clientY: rect.top + rect.height / 2 };
    };
    const transfer = new DataTransfer();
    const send = (element: Element, type: string, point: { clientX: number; clientY: number }) =>
      element.dispatchEvent(
        new DragEvent(type, {
          bubbles: true,
          cancelable: true,
          composed: true,
          dataTransfer: transfer,
          ...point,
        }),
      );
    const log: string[] = [];
    const started = send(from, 'dragstart', middle(from));
    log.push(`  dragstart ${started ? 'accepted' : 'prevented'}`);
    if (!started) return { status: 'done', value: { dropped: false }, log };
    send(from, 'drag', middle(from));
    send(to, 'dragenter', middle(to));
    const refused = send(to, 'dragover', middle(to));
    log.push(
      `  dragover ${refused ? 'not handled: the target refuses the drop' : 'handled: the target accepts the drop'}`,
    );
    if (!refused) send(to, 'drop', middle(to));
    else send(to, 'dragleave', middle(to));
    send(from, 'dragend', middle(to));
    return { status: 'done', value: { dropped: !refused }, log };
  };

  // Assertions ----------------------------------------------------------------------------------

  /** One attempt of a web-first assertion, as Playwright's server makes it. */
  const expectOnce = async (selector: string | null, options: any): Promise<any> => {
    const expression: string = options.expression;
    const isArray = expression === 'to.have.count' || expression.endsWith('.array');
    const effective = selector ?? (expression === 'to.match.aria' ? 'body' : ':root');
    const elements = isArray ? queryAll(effective) : [queryOne(effective)].filter(Boolean);
    const log: string[] = [];
    let matches: boolean;
    let received: any;
    let missing = false;
    if (elements.length || isArray) {
      log.push(
        isArray
          ? `  locator resolved to ${elements.length} element${elements.length === 1 ? '' : 's'}`
          : `  locator resolved to ${injected.previewNode(elements[0])}`,
      );
      const result = await injected.expect(elements[0], options, elements);
      matches = result.matches;
      received = result.received;
    } else {
      matches = options.isNot;
      if (!options.isNot && (expression === 'to.be.hidden' || expression === 'to.be.detached'))
        matches = true;
      else if (
        options.isNot &&
        (expression === 'to.be.visible' ||
          expression === 'to.be.attached' ||
          expression === 'to.be.in.viewport')
      )
        matches = false;
      else missing = true;
      if (matches === options.isNot && document.body) {
        const ariaSnapshot = injected.ariaSnapshotForExpectFailure(document.body, { mode: 'default' });
        if (ariaSnapshot) received = { ariaSnapshot };
      }
    }
    return {
      matches,
      missing,
      log,
      received:
        received === undefined
          ? undefined
          : { value: encode(received.value, new Map()), ariaSnapshot: received.ariaSnapshot },
    };
  };

  // Calls ---------------------------------------------------------------------------------------

  const operations: Record<string, (...args: any[]) => any> = {
    count: (selector: string) => queryAll(selector).length,
    prepare,
    finish,
    fill,
    selectOption,
    focus,
    blur,
    selectText,
    scrollIntoView,
    state,
    dragAndDrop,
    expectOnce,
    ariaSnapshot: (selector: string) =>
      withElement(selector, [], (element) => injected.ariaSnapshot(element, { mode: 'default' })),
    insertText: (text: string) => document.execCommand('insertText', false, text),
    disposeHandle: (id: number) => handles.delete(id),
    /** Waits for the next frame the page draws, twice: what was changed is on screen after that. */
    frames: () =>
      new Promise<boolean>((done) =>
        builtins.requestAnimationFrame(() => builtins.requestAnimationFrame(() => done(true))),
      ),
  };

  const runtime = {
    /**
     * Runs one operation and reports through `done`: `{ ok }` with the encoded value, or
     * `{ error }` with the message of what was thrown. `budget` bounds the call, so that a page
     * that never answers (a frame that is never drawn) cannot hold the WebDriver session.
     */
    call(operation: string, args: any[], budget: number, done: (answer: any) => void): void {
      let finished = false;
      const answer = (result: any) => {
        if (finished) return;
        finished = true;
        builtins.clearTimeout(timer);
        done({ ...result, events: events.splice(0) });
      };
      const timer = builtins.setTimeout(() => answer({ timeout: true }), budget);
      const failed = (error: any) =>
        answer({
          error: {
            name: error?.name ?? 'Error',
            message: error instanceof Error ? error.message : preview(error),
            stack: error?.stack ?? '',
          },
        });
      try {
        const run = operations[operation];
        if (!run) throw new Error(`Unknown operation: ${operation}`);
        Promise.resolve(run(...args)).then((value) => answer({ ok: value }), failed);
      } catch (error) {
        failed(error);
      }
    },

    /**
     * Runs a function of the test in the page. `target` says what it is called with: nothing, the
     * element of a strict locator, every element of a locator, or a handle.
     */
    evaluate(
      callable: (...args: any[]) => any,
      target: { selector?: string; all?: boolean; handle?: number },
      encodedArgument: any,
      keep: boolean,
      budget: number,
      done: (answer: any) => void,
    ): void {
      operations.__evaluate = () => {
        const argument = decode(encodedArgument, new Map());
        let result;
        if (target.handle !== undefined) {
          if (!handles.has(target.handle))
            throw new Error('The handle was disposed, or its document is gone.');
          result = callable(handles.get(target.handle), argument);
        } else if (target.selector !== undefined && target.all) {
          result = callable(queryAll(target.selector), argument);
        } else if (target.selector !== undefined) {
          const element = queryOne(target.selector);
          if (!element) return { status: 'missing' };
          result = callable(element, argument);
        } else {
          result = callable(argument);
        }
        return Promise.resolve(result).then((value) => {
          if (!keep) return { status: 'done', value: encode(value, new Map()) };
          lastHandle += 1;
          handles.set(lastHandle, value);
          return { status: 'done', handle: lastHandle };
        });
      };
      runtime.call('__evaluate', [], budget, done);
    },
  };

  Object.defineProperty(window, name, { value: runtime, enumerable: false, configurable: true });
}

/* eslint-enable @typescript-eslint/no-explicit-any */

/** A value as it travels between Node and the page. */
export type Encoded = unknown;

/** The Node side of the value format. A handle travels as `{ h: id }`. */
export function encodeValue(value: unknown, handleId: (value: unknown) => number | undefined): Encoded {
  const seen = new Map<object, number>();
  const visit = (item: unknown): Encoded => {
    if (item === undefined) return { v: 'undefined' };
    if (item === null) return { v: 'null' };
    if (typeof item === 'number') {
      if (Number.isNaN(item)) return { v: 'NaN' };
      if (item === Infinity) return { v: 'Infinity' };
      if (item === -Infinity) return { v: '-Infinity' };
      if (Object.is(item, -0)) return { v: '-0' };
      return item;
    }
    if (typeof item === 'boolean' || typeof item === 'string') return item;
    if (typeof item === 'bigint') return { bi: item.toString() };
    if (typeof item === 'symbol') return { v: 'undefined' };
    if (typeof item === 'function')
      throw new Error('A function cannot be passed to the page as an argument.');
    const handle = handleId(item);
    if (handle !== undefined) return { h: handle };
    if (item instanceof Error) return { e: { n: item.name, m: item.message, s: item.stack ?? '' } };
    if (item instanceof Date) return { d: Number.isNaN(item.getTime()) ? '' : item.toISOString() };
    if (item instanceof RegExp) return { r: { p: item.source, f: item.flags } };
    if (item instanceof URL) return { u: item.href };
    const known = seen.get(item);
    if (known !== undefined) return { ref: known };
    const id = seen.size + 1;
    seen.set(item, id);
    if (Array.isArray(item)) return { a: item.map(visit), id };
    return { o: Object.entries(item).map(([k, v]) => ({ k, v: visit(v) })), id };
  };
  return visit(value);
}

export function decodeValue(value: Encoded): unknown {
  const seen = new Map<number, unknown>();
  const visit = (item: unknown): unknown => {
    if (item === null || typeof item !== 'object') return item;
    const tagged = item as Record<string, unknown>;
    if ('v' in tagged) {
      if (tagged.v === 'undefined') return undefined;
      if (tagged.v === 'null') return null;
      if (tagged.v === 'NaN') return NaN;
      if (tagged.v === 'Infinity') return Infinity;
      if (tagged.v === '-Infinity') return -Infinity;
      return -0;
    }
    if ('bi' in tagged) return BigInt(tagged.bi as string);
    if ('d' in tagged) return new Date(tagged.d as string);
    if ('r' in tagged) {
      const { p, f } = tagged.r as { p: string; f: string };
      return new RegExp(p, f);
    }
    if ('u' in tagged) return new URL(tagged.u as string);
    if ('e' in tagged) {
      const { n, m, s } = tagged.e as { n: string; m: string; s: string };
      const error = new Error(m);
      error.name = n;
      error.stack = s;
      return error;
    }
    if ('ref' in tagged) return seen.get(tagged.ref as number);
    if ('a' in tagged) {
      const items: unknown[] = [];
      seen.set(tagged.id as number, items);
      for (const member of tagged.a as unknown[]) items.push(visit(member));
      return items;
    }
    const result: Record<string, unknown> = {};
    seen.set(tagged.id as number, result);
    for (const { k, v } of tagged.o as { k: string; v: unknown }[]) result[k] = visit(v);
    return result;
  };
  return visit(value);
}

/**
 * The WebDriver script that installs the runtime in the current document, unless it is there.
 * `injectedSource` is Playwright's injected script.
 */
export function installScript(injectedSource: string): string {
  return `
    if (!window[${JSON.stringify(runtimeName)}]) {
      const module = {};
      ${injectedSource}
      (${installRuntime.toString()})(module.exports.InjectedScript(), ${JSON.stringify(runtimeName)});
    }
    return true;
  `;
}

/** The async WebDriver script of one operation. Its arguments: operation, arguments, budget. */
export const callScript = `
  const done = arguments[arguments.length - 1];
  const runtime = window[${JSON.stringify(runtimeName)}];
  if (!runtime) return done({ absent: true });
  runtime.call(arguments[0], arguments[1], arguments[2], done);
`;

/**
 * The async WebDriver script that runs `callable`, the text of a function or of an expression, in
 * the page. Its arguments: target, encoded argument, keep, budget.
 */
export function evaluateScript(callable: string, isFunction: boolean): string {
  const body = isFunction ? `(${callable})` : `(() => (${callable}))`;
  return `
    const done = arguments[arguments.length - 1];
    const runtime = window[${JSON.stringify(runtimeName)}];
    if (!runtime) return done({ absent: true });
    let callable;
    try {
      callable = ${body};
    } catch (error) {
      return done({ error: { name: error.name, message: error.message, stack: error.stack || '' }, events: [] });
    }
    runtime.evaluate(callable, arguments[0], arguments[1], arguments[2], arguments[3], done);
  `;
}

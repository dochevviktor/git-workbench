/**
 * Keyboard and mouse of a Tauri page: Playwright's `page.keyboard` and `page.mouse` on WebDriver
 * actions. The web view receives real input events (`isTrusted`), with the hit testing, focus
 * changes and default actions of a user's input.
 *
 * WebDriver keeps the state of its input sources between requests, so a button or a modifier that
 * is held stays held until it is released, as with Playwright.
 */

import { UnsupportedError } from './progress.ts';
import type { ActionSequence, WebDriverSession } from './webdriver.ts';

/** WebDriver's code points for the keys that are not characters. */
const namedKeys: Record<string, string> = {
  Backspace: '\uE003',
  Tab: '\uE004',
  Enter: '\uE007',
  NumpadEnter: '\uE007',
  Shift: '\uE008',
  ShiftLeft: '\uE008',
  ShiftRight: '\uE050',
  Control: '\uE009',
  ControlLeft: '\uE009',
  ControlRight: '\uE051',
  Alt: '\uE00A',
  AltLeft: '\uE00A',
  AltRight: '\uE052',
  Pause: '\uE00B',
  Escape: '\uE00C',
  Space: ' ',
  ' ': ' ',
  PageUp: '\uE00E',
  PageDown: '\uE00F',
  End: '\uE010',
  Home: '\uE011',
  ArrowLeft: '\uE012',
  ArrowUp: '\uE013',
  ArrowRight: '\uE014',
  ArrowDown: '\uE015',
  Insert: '\uE016',
  Delete: '\uE017',
  F1: '\uE031',
  F2: '\uE032',
  F3: '\uE033',
  F4: '\uE034',
  F5: '\uE035',
  F6: '\uE036',
  F7: '\uE037',
  F8: '\uE038',
  F9: '\uE039',
  F10: '\uE03A',
  F11: '\uE03B',
  F12: '\uE03C',
  Meta: '\uE03D',
  MetaLeft: '\uE03D',
  MetaRight: '\uE053',
};

const modifierNames = new Set(['Shift', 'Control', 'Alt', 'Meta']);

/** `ControlOrMeta` is Control everywhere but on macOS, as in Playwright. */
function resolveKeyName(name: string): string {
  if (name === 'ControlOrMeta') return process.platform === 'darwin' ? 'Meta' : 'Control';
  return name;
}

function keyValue(name: string, shifted: boolean): string {
  const resolved = resolveKeyName(name);
  const named = namedKeys[resolved];
  if (named !== undefined) return named;
  // `KeyA` and `Digit1` name the physical key of a character.
  const physical = /^(?:Key([A-Z])|Digit(\d))$/u.exec(resolved);
  if (physical) {
    const character = physical[1] ?? physical[2] ?? '';
    return shifted ? character : character.toLowerCase();
  }
  if ([...resolved].length === 1) {
    // With Shift held, a letter arrives as its capital, as a keyboard would send it.
    return shifted ? resolved.toUpperCase() : resolved;
  }
  throw new UnsupportedError(`Unknown key: "${name}"`);
}

/** Splits `Control+Shift+T` into its keys. `+` alone, or after a `+`, is the plus key. */
export function splitKeys(combination: string): string[] {
  const keys: string[] = [];
  let current = '';
  for (const character of combination) {
    if (character === '+' && current) {
      keys.push(current);
      current = '';
    } else current += character;
  }
  keys.push(current);
  return keys;
}

type Tick = Partial<Record<'key' | 'pointer', Record<string, unknown>>>;

/** Runs input one step after another. A source that has nothing to do in a step pauses. */
function sequences(ticks: Tick[]): ActionSequence[] {
  const pause = { type: 'pause', duration: 0 };
  const result: ActionSequence[] = [];
  if (ticks.some((tick) => tick.key))
    result.push({ type: 'key', id: 'keyboard', actions: ticks.map((tick) => tick.key ?? pause) });
  if (ticks.some((tick) => tick.pointer))
    result.push({
      type: 'pointer',
      id: 'mouse',
      parameters: { pointerType: 'mouse' },
      actions: ticks.map((tick) => tick.pointer ?? pause),
    });
  return result;
}

const buttons = { left: 0, middle: 1, right: 2 } as const;
export type MouseButton = keyof typeof buttons;

export interface Input {
  readonly session: WebDriverSession;
  readonly handle: string;
  /** Called before any input is sent, so that the page is the window that receives it. */
  activate(): Promise<void>;
  insertText(text: string): Promise<void>;
  /** Set where WebDriver ignores the zoom of the page: how many of its pixels one of the page is. */
  pixelScale?(): Promise<number>;
  /**
   * Set where the WebDriver server cannot work the right and middle buttons (see
   * `WebDriverQuirks.secondaryReleaseIsPrimary`): the application under test presses and releases
   * them in its web view itself, at a point of the viewport.
   */
  nativeButton?(
    action: 'press' | 'release',
    button: 'middle' | 'right',
    x: number,
    y: number,
    modifiers: readonly string[],
  ): Promise<void>;
}

/** Keys to hold for the time of a pointer action. */
export interface HeldModifiers {
  before: Tick[];
  after: Tick[];
  /** Every modifier that is down meanwhile, by name. */
  names: readonly string[];
}

export class TauriKeyboard {
  private readonly input: Input;
  private readonly held = new Set<string>();

  constructor(input: Input) {
    this.input = input;
  }

  private shifted(): boolean {
    return this.held.has('Shift');
  }

  private async send(ticks: Tick[]): Promise<void> {
    await this.input.activate();
    await this.input.session.actions(this.input.handle, sequences(ticks));
  }

  async down(key: string): Promise<void> {
    const name = resolveKeyName(key);
    const value = keyValue(name, this.shifted());
    if (modifierNames.has(name)) this.held.add(name);
    await this.send([{ key: { type: 'keyDown', value } }]);
  }

  async up(key: string): Promise<void> {
    const name = resolveKeyName(key);
    const value = keyValue(name, this.shifted() && name !== 'Shift');
    this.held.delete(name);
    await this.send([{ key: { type: 'keyUp', value } }]);
  }

  /** One key or a combination such as `ControlOrMeta+Shift+T`: pressed in order, released in reverse. */
  async press(key: string, options: { delay?: number } = {}): Promise<void> {
    const names = splitKeys(key).map(resolveKeyName);
    let shifted = this.shifted();
    const values = names.map((name) => {
      const value = keyValue(name, shifted);
      if (name === 'Shift') shifted = true;
      return value;
    });
    const ticks: Tick[] = values.map((value) => ({ key: { type: 'keyDown', value } }));
    if (options.delay) ticks.push({ key: { type: 'pause', duration: options.delay } });
    for (const value of [...values].reverse()) ticks.push({ key: { type: 'keyUp', value } });
    await this.send(ticks);
  }

  /** Types text key by key. A character that is no key of its own is inserted as text. */
  async type(text: string, options: { delay?: number } = {}): Promise<void> {
    const ticks: Tick[] = [];
    for (const character of text) {
      const value = character === '\n' ? (namedKeys.Enter ?? '\n') : character;
      ticks.push({ key: { type: 'keyDown', value } });
      if (options.delay) ticks.push({ key: { type: 'pause', duration: options.delay } });
      ticks.push({ key: { type: 'keyUp', value } });
    }
    if (ticks.length) await this.send(ticks);
  }

  /** Puts text into the focused element as one edit, without key events. */
  async insertText(text: string): Promise<void> {
    await this.input.activate();
    await this.input.insertText(text);
  }

  /** Holds modifiers for the time of a pointer action, and says which ones to let go afterwards. */
  modifierTicks(modifiers: readonly string[]): HeldModifiers {
    const fresh = modifiers.map(resolveKeyName).filter((name) => !this.held.has(name));
    return {
      names: [...new Set([...this.held, ...fresh])],
      before: fresh.map((name) => ({ key: { type: 'keyDown', value: keyValue(name, false) } })),
      after: [...fresh].reverse().map((name) => ({ key: { type: 'keyUp', value: keyValue(name, false) } })),
    };
  }
}

/**
 * The whole pixel of the web view, as the protocol takes it, for a coordinate of the page. On a
 * zoomed page it is the first one that is not before the coordinate: WebKitGTK 2.52 cuts what the
 * page is told to a whole number, so the nearest one could be reported a pixel short.
 */
const devicePixel = (coordinate: number, scale: number): number =>
  Math.ceil(scale * Math.round(coordinate) - 1e-6);

export class TauriMouse {
  private readonly input: Input;
  private readonly keyboard: TauriKeyboard;
  private x = 0;
  private y = 0;

  constructor(input: Input, keyboard: TauriKeyboard) {
    this.input = input;
    this.keyboard = keyboard;
  }

  private async send(ticks: Tick[]): Promise<void> {
    if (!ticks.length) return;
    await this.input.activate();
    await this.input.session.actions(this.input.handle, sequences(ticks));
  }

  /** The right or middle button, where the WebDriver server cannot work it. */
  private native(
    button: MouseButton,
  ): ((action: 'press' | 'release', names: readonly string[]) => Promise<void>) | undefined {
    const send = this.input.nativeButton;
    if (button === 'left' || !send) return undefined;
    return async (action, names) => {
      await this.input.activate();
      await send(action, button, this.x, this.y, names);
    };
  }

  private async moveTicks(x: number, y: number, steps: number): Promise<Tick[]> {
    const scale = (await this.input.pixelScale?.()) ?? 1;
    const ticks: Tick[] = [];
    const fromX = this.x;
    const fromY = this.y;
    for (let step = 1; step <= steps; step += 1)
      ticks.push({
        pointer: {
          type: 'pointerMove',
          origin: 'viewport',
          duration: 0,
          x: devicePixel(fromX + ((x - fromX) * step) / steps, scale),
          y: devicePixel(fromY + ((y - fromY) * step) / steps, scale),
        },
      });
    this.x = x;
    this.y = y;
    return ticks;
  }

  async move(x: number, y: number, options: { steps?: number } = {}): Promise<void> {
    await this.send(await this.moveTicks(x, y, Math.max(1, options.steps ?? 1)));
  }

  async down(options: { button?: MouseButton } = {}): Promise<void> {
    const native = this.native(options.button ?? 'left');
    if (native) return native('press', this.keyboard.modifierTicks([]).names);
    await this.send([{ pointer: { type: 'pointerDown', button: buttons[options.button ?? 'left'] } }]);
  }

  async up(options: { button?: MouseButton } = {}): Promise<void> {
    const native = this.native(options.button ?? 'left');
    if (native) return native('release', this.keyboard.modifierTicks([]).names);
    await this.send([{ pointer: { type: 'pointerUp', button: buttons[options.button ?? 'left'] } }]);
  }

  /** Moves to the point and clicks, holding `modifiers` meanwhile. One request, so nothing interleaves. */
  async click(
    x: number,
    y: number,
    options: { button?: MouseButton; clickCount?: number; delay?: number; modifiers?: HeldModifiers } = {},
  ): Promise<void> {
    const button = buttons[options.button ?? 'left'];
    const { before, after, names } = options.modifiers ?? this.keyboard.modifierTicks([]);
    const ticks: Tick[] = [...before, ...(await this.moveTicks(x, y, 1))];
    const native = this.native(options.button ?? 'left');
    if (native) {
      await this.send(ticks);
      try {
        for (let count = 0; count < (options.clickCount ?? 1); count += 1) {
          await native('press', names);
          if (options.delay) await new Promise((done) => setTimeout(done, options.delay));
          await native('release', names);
        }
      } finally {
        await this.send(after);
      }
      return;
    }
    for (let count = 0; count < (options.clickCount ?? 1); count += 1) {
      ticks.push({ pointer: { type: 'pointerDown', button } });
      if (options.delay) ticks.push({ pointer: { type: 'pause', duration: options.delay } });
      ticks.push({ pointer: { type: 'pointerUp', button } });
    }
    ticks.push(...after);
    await this.send(ticks);
  }

  async dblclick(x: number, y: number, options: { button?: MouseButton } = {}): Promise<void> {
    await this.click(x, y, { ...options, clickCount: 2 });
  }

  /** Turns the wheel at the pointer's position. */
  async wheel(deltaX: number, deltaY: number): Promise<void> {
    const scale = (await this.input.pixelScale?.()) ?? 1;
    await this.input.activate();
    await this.input.session.actions(this.input.handle, [
      {
        type: 'wheel',
        id: 'wheel',
        actions: [
          {
            type: 'scroll',
            origin: 'viewport',
            duration: 0,
            x: devicePixel(this.x, scale),
            y: devicePixel(this.y, scale),
            deltaX: Math.round(deltaX),
            deltaY: Math.round(deltaY),
          },
        ],
      },
    ]);
  }

  /** A move with modifiers held, for `hover({ modifiers })`. */
  async moveWith(x: number, y: number, modifiers: HeldModifiers): Promise<void> {
    await this.send([...modifiers.before, ...(await this.moveTicks(x, y, 1)), ...modifiers.after]);
  }
}

/**
 * What the test driver itself promises, checked on a document of its own.
 *
 * The page and its locators are those of `tests/e2e/support`, typed as Playwright's, and the tests rely
 * on a selector, an action or an assertion meaning what it means there. The cases were run with
 * Playwright's own page in Electron as well, last on 2026-12-29 before that application was removed.
 * One thing differed: Chromium rounds pointer coordinates down, so an offset in a box at a fractional
 * position came out a pixel smaller. Nothing here depends on the backend.
 */

import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import type { Locator, Page } from '@playwright/test';
import { expect, launch, test } from './support';
import type { Application } from './support';

/** The colours a terminal is told to use, which Playwright puts into its messages. */
const colours = new RegExp(`${String.fromCharCode(27)}\\[\\d+m`, 'gu');

interface ConformanceWindow {
  conformanceEvents: string[];
  conformanceReady?: boolean;
}

/** Covers the application with a small document of known content and records what happens to it. */
async function mount(page: Page): Promise<Locator> {
  await page.evaluate(() => {
    const events: string[] = [];
    (window as unknown as ConformanceWindow).conformanceEvents = events;
    const root = document.createElement('div');
    root.id = 'conformance';
    root.dataset.testid = 'conformance';
    root.innerHTML = `
      <h1>Conformance</h1>
      <button id="b-save" type="button">Save</button>
      <button id="b-saveas" type="button">Save as…</button>
      <button id="b-disabled" type="button" disabled>Disabled</button>
      <button id="b-icon" type="button" aria-label="Close panel" title="Close the panel"><span aria-hidden="true">×</span></button>
      <label for="i-name">Name</label><input id="i-name" placeholder="Your name" class="field wide">
      <label>Email <input id="i-email" type="email"></label>
      <textarea id="i-notes" aria-label="Notes"></textarea>
      <label>From <input id="i-from" type="date"></label>
      <label>Opacity <input id="i-opacity" type="range" min="0" max="100"></label>
      <label><input id="c-agree" type="checkbox"> I agree</label>
      <label><input id="r-alpha" type="radio" name="letter" value="a"> Alpha</label>
      <label><input id="r-beta" type="radio" name="letter" value="b"> Beta</label>
      <select id="s-color" aria-label="Color">
        <option value="r">Red</option><option value="g">Green</option><option value="b">Blue</option>
      </select>
      <ul id="list" role="listbox" aria-label="Items">
        <li role="option" data-testid="item" aria-selected="false">One</li>
        <li role="option" data-testid="item" aria-selected="false">Two <b>bold</b></li>
        <li role="option" data-testid="item" aria-selected="true">Three</li>
      </ul>
      <div role="dialog" aria-label="Settings" id="dialog"><button type="button">Save</button><p>Dialog   text
        spans lines</p></div>
      <div id="hidden" hidden>Hidden text</div>
      <div id="target">Pointer target</div>
      <div id="drag-a" draggable="true">Drag A</div>
      <div id="drop-b">Drop here</div>
      <div id="track"><div id="thumb"></div></div>
      <div id="scroller"><div id="spacer"></div><button id="b-far" type="button">Far away</button></div>
      <div id="late"></div>
    `;
    document.body.append(root);
    // The page's content security policy allows styles set through the object model.
    const style = (selector: string, rules: Partial<CSSStyleDeclaration>) =>
      Object.assign(root.querySelector<HTMLElement>(selector)!.style, rules);
    Object.assign(root.style, {
      position: 'fixed',
      inset: '0',
      zIndex: '2147483647',
      background: 'white',
      color: 'black',
      overflow: 'auto',
      padding: '8px',
      font: '14px sans-serif',
    });
    style('#target', {
      boxSizing: 'content-box',
      width: '200px',
      height: '40px',
      border: '5px solid gray',
      margin: '4px 0',
    });
    style('#drag-a', { width: '120px', height: '30px', background: '#cde' });
    style('#drop-b', { width: '120px', height: '30px', background: '#edc', marginTop: '4px' });
    style('#track', {
      position: 'relative',
      width: '300px',
      height: '20px',
      background: '#ddd',
      margin: '4px 0',
    });
    style('#thumb', {
      position: 'absolute',
      left: '0',
      top: '0',
      width: '20px',
      height: '20px',
      background: '#333',
    });
    style('#scroller', { height: '60px', overflow: 'auto', border: '1px solid gray' });
    style('#spacer', { height: '900px' });

    const describe = (event: Event) => {
      const target = event.target instanceof Element ? event.target.closest('[id]')?.id : '';
      const parts = [event.type, target ?? '', event.isTrusted ? 'trusted' : 'synthetic'];
      if (event instanceof MouseEvent && !event.type.startsWith('drag') && event.type !== 'drop') {
        parts.push(`button${event.button}`, `detail${event.detail}`);
        if (event.shiftKey) parts.push('shift');
        if (event.ctrlKey) parts.push('ctrl');
        if (event.altKey) parts.push('alt');
      }
      if (event instanceof KeyboardEvent) {
        parts.push(`key=${event.key}`);
        if (event.shiftKey) parts.push('shift');
        if (event.ctrlKey) parts.push('ctrl');
        if (event.altKey) parts.push('alt');
      }
      return parts.join(':');
    };
    for (const type of [
      'click',
      'dblclick',
      'contextmenu',
      'mousedown',
      'mouseup',
      'keydown',
      'input',
      'change',
    ])
      root.addEventListener(type, (event) => {
        events.push(describe(event));
        // Keys stay in this document: the application underneath has shortcuts of its own.
        if (event instanceof KeyboardEvent && event.key !== 'Tab') event.stopPropagation();
        if (event.type === 'contextmenu') event.preventDefault();
      });
    const target = root.querySelector<HTMLElement>('#target')!;
    target.addEventListener('mouseenter', (event) => events.push(describe(event)));
    for (const type of ['click', 'contextmenu'] as const)
      target.addEventListener(type, (event) => {
        const rect = target.getBoundingClientRect();
        events.push(
          `offset:${Math.round(event.clientX - rect.left)},${Math.round(event.clientY - rect.top)}`,
        );
      });

    const source = root.querySelector<HTMLElement>('#drag-a')!;
    const destination = root.querySelector<HTMLElement>('#drop-b')!;
    source.addEventListener('dragstart', (event) => {
      event.dataTransfer?.setData('text/plain', 'payload-a');
      events.push('dragstart');
    });
    destination.addEventListener('dragover', (event) => event.preventDefault());
    destination.addEventListener('drop', (event) => {
      event.preventDefault();
      events.push(`drop:${event.dataTransfer?.getData('text/plain')}`);
    });

    const track = root.querySelector<HTMLElement>('#track')!;
    const thumb = root.querySelector<HTMLElement>('#thumb')!;
    let dragging = false;
    let moves = 0;
    thumb.addEventListener('mousedown', (event) => {
      dragging = true;
      event.preventDefault();
    });
    window.addEventListener('mousemove', (event) => {
      if (!dragging) return;
      moves += 1;
      thumb.style.left = `${Math.round(event.clientX - track.getBoundingClientRect().left)}px`;
    });
    window.addEventListener('mouseup', () => {
      if (dragging) events.push(`slid:${thumb.style.left}:moves>=3=${moves >= 3}`);
      dragging = false;
    });
  });
  return page.getByTestId('conformance');
}

const events = (page: Page) =>
  page.evaluate(() => (window as unknown as ConformanceWindow).conformanceEvents);
const clearEvents = (page: Page) =>
  page.evaluate(() => {
    (window as unknown as ConformanceWindow).conformanceEvents.length = 0;
  });

async function withDocument(
  run: (page: Page, root: Locator, application: Application) => Promise<void>,
): Promise<void> {
  const profile = await mkdtemp(join(tmpdir(), 'workbench-conformance-'));
  const application = await launch({ profile });
  try {
    const page = await application.firstWindow();
    await expect(page.locator('#root')).toBeAttached();
    await run(page, await mount(page), application);
  } finally {
    await application.close();
    await rm(profile, { recursive: true, force: true });
  }
}

test('selectors mean what they mean in Playwright', async () => {
  await withDocument(async (page, root) => {
    // Role and accessible name: substring and case-insensitive by default, whole with `exact`.
    await expect(root.getByRole('button', { name: 'Save' })).toHaveCount(3);
    await expect(root.getByRole('button', { name: 'save', exact: true })).toHaveCount(0);
    await expect(root.getByRole('button', { name: 'Save', exact: true })).toHaveCount(2);
    await expect(root.getByRole('button', { name: /^save as/iu })).toHaveAttribute('id', 'b-saveas');
    await expect(
      root.getByRole('dialog', { name: 'Settings' }).getByRole('button', { name: 'Save' }),
    ).toHaveCount(1);
    await expect(root.getByRole('button', { name: 'Close panel' })).toHaveAttribute('id', 'b-icon');
    await expect(root.getByRole('button', { disabled: true })).toHaveText('Disabled');
    await expect(
      root.getByRole('listbox', { name: 'Items' }).getByRole('option', { selected: true }),
    ).toHaveText('Three');
    await expect(root.getByRole('heading', { level: 1 })).toHaveText('Conformance');
    await expect(root.getByRole('listbox', { name: 'Items' }).getByRole('option')).toHaveCount(3);
    await expect(root.getByRole('checkbox', { name: 'I agree' })).toHaveAttribute('id', 'c-agree');
    await expect(root.getByRole('radio', { name: 'Beta' })).toHaveAttribute('value', 'b');
    await expect(root.getByRole('combobox', { name: 'Color' })).toHaveValue('r');
    await expect(root.getByRole('textbox', { name: 'Notes' })).toHaveAttribute('id', 'i-notes');

    // Labels, titles, placeholders, test ids, text.
    await expect(root.getByLabel('Name')).toHaveAttribute('id', 'i-name');
    await expect(root.getByLabel('Email')).toHaveAttribute('id', 'i-email');
    await expect(root.getByLabel('notes', { exact: true })).toHaveCount(0);
    await expect(root.getByTitle('Close the panel')).toHaveAttribute('id', 'b-icon');
    await expect(root.getByPlaceholder('Your name')).toHaveAttribute('id', 'i-name');
    await expect(root.getByTestId('item')).toHaveCount(3);
    await expect(root.getByText('One')).toHaveCount(1);
    await expect(root.getByText('Two')).toHaveText('Two bold');
    await expect(root.getByText('bold', { exact: true })).toHaveCount(1);
    await expect(root.getByText('Dialog text spans lines', { exact: true })).toHaveCount(1);
    await expect(root.getByText(/^Thr/u)).toHaveAttribute('aria-selected', 'true');

    // Narrowing.
    const items = root.getByTestId('item');
    await expect(items.first()).toHaveText('One');
    await expect(items.last()).toHaveText('Three');
    await expect(items.nth(1)).toHaveText('Two bold');
    await expect(items.filter({ hasText: 'Three' })).toHaveCount(1);
    await expect(items.filter({ hasText: /o/u })).toHaveCount(1);
    await expect(items.filter({ has: page.locator('b') })).toHaveText('Two bold');
    await expect(root.locator('li', { hasText: 'One' })).toHaveCount(1);
    await expect(root.locator('#list > li:nth-child(2) b')).toHaveText('bold');
    await expect(root.locator('button').and(root.getByTitle('Close the panel'))).toHaveCount(1);
    await expect(items).toHaveText(['One', 'Two bold', 'Three']);
    expect(await items.count()).toBe(3);
    expect(await items.allTextContents()).toEqual(['One', 'Two bold', 'Three']);
    expect((await items.all()).length).toBe(3);

    // A locator that matches several elements does not act: it says which ones it found.
    const ambiguous = root.getByRole('button', { name: 'Save' }).click({ timeout: 2000 });
    await expect(ambiguous).rejects.toThrow(
      /strict mode violation: getByTestId\('conformance'\)\.getByRole\('button', \{ name: 'Save' \}\) resolved to 3 elements/u,
    );
    await expect(
      expect(root.getByRole('button', { name: 'Save' })).toBeVisible({ timeout: 2000 }),
    ).rejects.toThrow(/strict mode violation/u);
  });
});

test('assertions wait, and say what they found', async () => {
  await withDocument(async (page, root) => {
    const save = root.locator('#b-save');
    await expect(save).toBeVisible();
    await expect(save).toBeEnabled();
    await expect(save).toBeAttached();
    await expect(root.locator('#b-disabled')).toBeDisabled();
    await expect(root.locator('#hidden')).toBeHidden();
    await expect(root.locator('#hidden')).not.toBeVisible();
    await expect(root.locator('#missing')).toBeHidden();
    await expect(root.locator('#missing')).toHaveCount(0);
    await expect(root.getByText('Hidden text')).toHaveCount(1);
    await expect(root.locator('#dialog p')).toHaveText('Dialog text spans lines');
    await expect(root.locator('#dialog p')).toHaveText(/text\s+spans/u);
    await expect(root.locator('#dialog')).toContainText('text spans');
    await expect(root.locator('#dialog')).not.toContainText('absent');
    await expect(root.locator('#i-name')).toHaveAttribute('placeholder', /name$/u);
    await expect(root.locator('#i-name')).toHaveAttribute('placeholder');
    await expect(root.locator('#i-name')).toHaveClass('field wide');
    await expect(root.locator('#i-name')).toHaveClass(/wide/u);
    await expect(root.locator('#i-name')).toBeEditable();
    await expect(root.locator('#i-name')).toHaveValue('');
    await expect(root.locator('#b-icon')).toHaveAccessibleName('Close panel');
    await expect(root.locator('#target')).toHaveCSS('border-top-width', '5px');
    await expect(root.locator('#c-agree')).not.toBeChecked();
    await expect(root.locator('#b-far')).not.toBeInViewport();
    await root.locator('#b-far').scrollIntoViewIfNeeded();
    await expect(root.locator('#b-far')).toBeInViewport();
    await expect(page).toHaveTitle(/Git Workbench/u);

    // An assertion waits for the page to get there.
    await page.evaluate(() => {
      setTimeout(() => {
        document.querySelector('#late')!.textContent = 'arrived';
        document.querySelector('#hidden')!.removeAttribute('hidden');
      }, 400);
    });
    await expect(root.locator('#late')).toHaveText('arrived');
    await expect(root.locator('#hidden')).toBeVisible();

    // Polling and retrying blocks are Playwright's own and work on any value.
    let polls = 0;
    await expect.poll(() => (polls += 1)).toBeGreaterThan(2);
    await expect(async () => {
      expect(await root.locator('#late').textContent()).toBe('arrived');
    }).toPass();

    // A failure names the locator, what was expected and what was there instead.
    const failure = await expect(save)
      .toHaveText('Nope', { timeout: 400 })
      .then(
        () => undefined,
        (error: Error) => error.message.replace(colours, ''),
      );
    expect(failure).toContain('toHaveText');
    expect(failure).toContain("getByTestId('conformance').locator('#b-save')");
    expect(failure).toMatch(/Expected[^\n]*Nope/u);
    expect(failure).toMatch(/Received[^\n]*Save/u);
    expect(failure).toMatch(/Timeout[^\n]*400ms/u);
    const missing = await expect(root.locator('#missing'))
      .toHaveText('x', { timeout: 400 })
      .then(
        () => undefined,
        (error: Error) => error.message.replace(colours, ''),
      );
    expect(missing).toContain('element(s) not found');
  });
});

test('pointer actions are real input and wait for the element', async () => {
  await withDocument(async (page, root, application) => {
    const width = await page.evaluate(() => window.innerWidth);
    const target = root.locator('#target');
    await target.click();
    expect(await events(page)).toEqual(
      expect.arrayContaining([
        'mousedown:target:trusted:button0:detail1',
        'mouseup:target:trusted:button0:detail1',
        'click:target:trusted:button0:detail1',
        // The middle of the element: 210x50 with its border.
        'offset:105,25',
      ]),
    );

    await clearEvents(page);
    await target.click({ position: { x: 3, y: 4 } });
    // A position counts from the padding box: inside the 5 pixel border.
    expect(await events(page)).toContain('offset:8,9');

    await clearEvents(page);
    await target.click({ button: 'right' });
    const afterRightClick = await events(page);
    expect(afterRightClick).toEqual(
      expect.arrayContaining([
        'mousedown:target:trusted:button2:detail1',
        expect.stringMatching(/^contextmenu:target:trusted:button2:/u),
        'mouseup:target:trusted:button2:detail1',
      ]),
    );
    expect(afterRightClick.filter((event) => event.startsWith('click:'))).toEqual([]);

    await clearEvents(page);
    await target.click({ modifiers: ['Shift'] });
    expect(await events(page)).toContain('click:target:trusted:button0:detail1:shift');
    await clearEvents(page);
    await target.click({ modifiers: ['ControlOrMeta'] });
    expect(await events(page)).toContain(
      process.platform === 'darwin'
        ? 'click:target:trusted:button0:detail1'
        : 'click:target:trusted:button0:detail1:ctrl',
    );
    // A held modifier is released again.
    await clearEvents(page);
    await target.click();
    expect(await events(page)).toContain('click:target:trusted:button0:detail1');

    await clearEvents(page);
    await target.dblclick();
    const afterDoubleClick = await events(page);
    expect(afterDoubleClick).toContain('dblclick:target:trusted:button0:detail2');
    expect(afterDoubleClick.filter((event) => event.startsWith('click:'))).toEqual([
      'click:target:trusted:button0:detail1',
      'click:target:trusted:button0:detail2',
    ]);

    await clearEvents(page);
    await page.mouse.move(1, 1);
    await target.hover();
    expect(await events(page)).toContain('mouseenter:target:trusted:button0:detail0');

    // A button outside the visible part of a scrolling box is scrolled to, then clicked.
    await clearEvents(page);
    await root.locator('#b-far').click();
    expect(await events(page)).toContain('click:b-far:trusted:button0:detail1');

    // The click waits for the element to exist, to be enabled, and not to be covered.
    await clearEvents(page);
    await page.evaluate(() => {
      const cover = document.createElement('div');
      cover.id = 'cover';
      Object.assign(cover.style, { position: 'fixed', inset: '0', zIndex: '2147483647' });
      document.querySelector('#conformance')!.append(cover);
      setTimeout(() => {
        const late = document.createElement('button');
        late.id = 'b-late';
        late.textContent = 'Late';
        late.disabled = true;
        document.querySelector('#late')!.append(late);
        setTimeout(() => (late.disabled = false), 300);
        setTimeout(() => cover.remove(), 600);
      }, 300);
    });
    await root.getByRole('button', { name: 'Late' }).click();
    expect(await events(page)).toEqual(expect.arrayContaining(['click:b-late:trusted:button0:detail1']));
    expect((await events(page)).filter((event) => event.startsWith('click:'))).toEqual([
      'click:b-late:trusted:button0:detail1',
    ]);

    // A covered element is never clicked through: the action ends at its timeout and says why.
    await page.evaluate(() => {
      const cover = document.createElement('div');
      cover.id = 'cover';
      Object.assign(cover.style, { position: 'fixed', inset: '0', zIndex: '2147483647' });
      document.querySelector('#conformance')!.append(cover);
    });
    await clearEvents(page);
    await expect(target.click({ timeout: 1500 })).rejects.toThrow(/intercepts pointer events/u);
    expect((await events(page)).filter((event) => event.startsWith('click:'))).toEqual([]);
    await page.evaluate(() => document.querySelector('#cover')!.remove());

    // Dragging with the mouse held: down, several moves, up.
    await clearEvents(page);
    const thumb = (await root.locator('#thumb').boundingBox())!;
    const track = (await root.locator('#track').boundingBox())!;
    await page.mouse.move(thumb.x + 10, thumb.y + 10);
    await page.mouse.down();
    await page.mouse.move(track.x + 150, thumb.y + 10, { steps: 5 });
    await page.mouse.up();
    expect(await events(page)).toContain('slid:150px:moves>=3=true');

    // A zoomed page is hit at the same place of the element, by every button.
    for (const zoom of [1.25, 1.5]) {
      await application.desktop.setZoom(zoom);
      await expect.poll(() => page.evaluate(() => window.innerWidth)).toBeLessThan(width / zoom + 2);
      for (const button of ['left', 'right'] as const) {
        await clearEvents(page);
        await target.click({ button, position: { x: 100, y: 20 } });
        const hit = await events(page);
        expect(hit, `${button} button at ${zoom}`).toContainEqual(
          expect.stringMatching(
            button === 'left' ? /^click:target:trusted:button0/u : /^mouseup:target:trusted:button2/u,
          ),
        );
        // A device pixel is less than a pixel of the page here, so the point is rounded.
        const [x, y] = hit
          .find((event) => event.startsWith('offset:'))!
          .slice('offset:'.length)
          .split(',')
          .map(Number);
        expect(Math.abs(x! - 105), `${button} button at ${zoom}: ${x}`).toBeLessThanOrEqual(1);
        expect(Math.abs(y! - 25), `${button} button at ${zoom}: ${y}`).toBeLessThanOrEqual(1);
      }
    }
    await application.desktop.setZoom(1);
    await expect.poll(() => page.evaluate(() => window.innerWidth)).toBe(width);

    // The layout moves while the button is held: no click reaches the element, so it is repeated.
    await clearEvents(page);
    await target.evaluate((element) =>
      element.addEventListener('mousedown', () => ((element as HTMLElement).style.marginTop = '90px'), {
        once: true,
      }),
    );
    await target.click();
    expect((await events(page)).filter((event) => /^(?:mousedown|click):target:/u.test(event))).toEqual([
      'mousedown:target:trusted:button0:detail1',
      'mousedown:target:trusted:button0:detail1',
      'click:target:trusted:button0:detail1',
    ]);

    // HTML drag and drop of a draggable element.
    await clearEvents(page);
    await root.locator('#drag-a').dragTo(root.locator('#drop-b'));
    expect(await events(page)).toEqual(expect.arrayContaining(['dragstart', 'drop:payload-a']));
  });
});

test('forms and the keyboard', async () => {
  await withDocument(async (page, root) => {
    const name = root.getByLabel('Name');
    await name.fill('Ada Lovelace');
    await expect(name).toHaveValue('Ada Lovelace');
    await expect(name).toBeFocused();
    expect(await name.inputValue()).toBe('Ada Lovelace');
    expect(await events(page)).toEqual(
      expect.arrayContaining([expect.stringMatching(/^input:i-name:trusted/u)]),
    );
    await name.fill('Grace');
    await expect(name).toHaveValue('Grace');
    await name.fill('');
    await expect(name).toHaveValue('');
    await name.fill('again');
    await name.clear();
    await expect(name).toHaveValue('');

    const notes = root.getByRole('textbox', { name: 'Notes' });
    await notes.fill('first line\nsecond line');
    await expect(notes).toHaveValue('first line\nsecond line');

    // A date and a slider are set as a whole. React puts a property over the value of a field, and
    // tells its component of an event only when the field changed without that property.
    await page.evaluate(() => {
      for (const field of document.querySelectorAll<HTMLInputElement>('#i-from, #i-opacity')) {
        const value = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value')!;
        let seen = field.value;
        Object.defineProperty(field, 'value', {
          configurable: true,
          enumerable: true,
          get: () => value.get!.call(field) as string,
          set: (next: string) => {
            seen = next;
            value.set!.call(field, next);
          },
        });
        field.addEventListener('input', () => {
          if (field.value === seen) return;
          seen = field.value;
          field.dataset.reported = field.value;
        });
      }
    });
    const from = root.getByLabel('From');
    await from.fill('2025-03-03');
    await expect(from).toHaveValue('2025-03-03');
    await expect(from).toHaveAttribute('data-reported', '2025-03-03');
    await from.fill('');
    await expect(from).toHaveAttribute('data-reported', '');
    const opacity = root.getByRole('slider', { name: 'Opacity' });
    await opacity.fill('100');
    await expect(opacity).toHaveAttribute('data-reported', '100');
    // The page's own changes still pass through the property.
    await page.evaluate(() => {
      const field = document.querySelector<HTMLInputElement>('#i-opacity')!;
      field.value = '20';
      field.dispatchEvent(new Event('input'));
    });
    await expect(opacity).toHaveValue('20');
    await expect(opacity).toHaveAttribute('data-reported', '100');

    await clearEvents(page);
    await name.press('Enter');
    await name.press('Shift+T');
    await name.press('ControlOrMeta+Shift+T');
    await name.press('ControlOrMeta+,');
    await name.press('Escape');
    await name.press('ArrowDown');
    await name.press('F5');
    await name.press('Delete');
    const control = process.platform === 'darwin' ? '' : ':ctrl';
    expect(
      (await events(page)).filter(
        (event) => event.startsWith('keydown:') && !/key=(Shift|Control|Meta)/u.test(event),
      ),
    ).toEqual([
      'keydown:i-name:trusted:key=Enter',
      'keydown:i-name:trusted:key=T:shift',
      `keydown:i-name:trusted:key=T:shift${control}`,
      `keydown:i-name:trusted:key=,${control}`,
      'keydown:i-name:trusted:key=Escape',
      'keydown:i-name:trusted:key=ArrowDown',
      'keydown:i-name:trusted:key=F5',
      'keydown:i-name:trusted:key=Delete',
    ]);

    // Shift+T above typed its letter.
    await expect(name).toHaveValue('T');
    await name.fill('');
    await name.focus();
    await page.keyboard.type('Hello, World!');
    await expect(name).toHaveValue('Hello, World!');
    await page.keyboard.press('Home');
    await page.keyboard.press('Delete');
    await expect(name).toHaveValue('ello, World!');
    await page.keyboard.press('ControlOrMeta+a');
    await page.keyboard.press('Backspace');
    await expect(name).toHaveValue('');
    await page.keyboard.press('Tab');
    await expect(root.getByLabel('Email')).toBeFocused();

    const agree = root.getByRole('checkbox', { name: 'I agree' });
    await agree.check();
    await expect(agree).toBeChecked();
    expect(await agree.isChecked()).toBe(true);
    await agree.check();
    await expect(agree).toBeChecked();
    await agree.uncheck();
    await expect(agree).not.toBeChecked();
    await root.getByRole('radio', { name: 'Beta' }).check();
    await expect(root.getByRole('radio', { name: 'Beta' })).toBeChecked();
    await expect(root.getByRole('radio', { name: 'Alpha' })).not.toBeChecked();

    const color = root.getByRole('combobox', { name: 'Color' });
    expect(await color.selectOption('g')).toEqual(['g']);
    await expect(color).toHaveValue('g');
    await color.selectOption({ label: 'Blue' });
    await expect(color).toHaveValue('b');
    await color.selectOption('Red');
    await expect(color).toHaveValue('r');
    expect(await events(page)).toEqual(expect.arrayContaining(['change:s-color:synthetic']));

    expect(await root.locator('#b-disabled').isDisabled()).toBe(true);
    expect(await root.locator('#b-save').isEnabled()).toBe(true);
    expect(await root.locator('#hidden').isVisible()).toBe(false);
    expect(await root.locator('#missing').isVisible()).toBe(false);
    expect(await root.locator('#b-icon').getAttribute('title')).toBe('Close the panel');
    expect(await root.locator('#b-icon').getAttribute('absent')).toBeNull();
    expect(await root.locator('#dialog p').innerText()).toBe('Dialog text spans lines');
    expect((await root.locator('#dialog p').textContent())?.replace(/\s+/gu, ' ')).toBe(
      'Dialog text spans lines',
    );
    const box = (await root.locator('#target').boundingBox())!;
    expect([box.width, box.height]).toEqual([210, 50]);
    expect(await root.locator('#hidden').boundingBox()).toBeNull();
  });
});

test('code and values travel to the page and back', async () => {
  await withDocument(async (page, root) => {
    expect(await page.evaluate(() => 1 + 1)).toBe(2);
    expect(await page.evaluate(([left, right]) => left! + right!, [20, 22])).toBe(42);
    expect(await page.evaluate('document.querySelectorAll("#conformance li").length')).toBe(3);
    expect(await page.evaluate(() => undefined)).toBeUndefined();
    expect(await page.evaluate(() => null)).toBeNull();
    expect(
      await page.evaluate(async () => {
        await new Promise((done) => setTimeout(done, 50));
        return 'later';
      }),
    ).toBe('later');
    const sent = {
      text: 'ü\n"quoted"',
      list: [1, null, { deep: true }],
      when: new Date('2026-01-02T03:04:05.000Z'),
      nothing: undefined,
    };
    const echoed = await page.evaluate((value) => value, sent);
    expect(echoed).toEqual(sent);
    expect(echoed.when).toBeInstanceOf(Date);
    expect(await page.evaluate(() => [Number.NaN, Infinity, -Infinity, -0])).toEqual([
      Number.NaN,
      Infinity,
      -Infinity,
      -0,
    ]);
    expect(Object.is((await page.evaluate(() => [-0]))[0], -0)).toBe(true);
    expect(await page.evaluate(() => ({ when: new Date(0), pattern: /a+/giu, big: 10n }))).toEqual({
      when: new Date(0),
      pattern: /a+/giu,
      big: 10n,
    });
    await expect(
      page.evaluate(() => {
        throw new Error('conformance boom');
      }),
    ).rejects.toThrow(/conformance boom/u);

    expect(await root.locator('#b-icon').evaluate((element, suffix) => element.id + suffix, '!')).toBe(
      'b-icon!',
    );
    expect(
      await root
        .getByTestId('item')
        .evaluateAll((elements) => elements.map((element) => element.textContent)),
    ).toEqual(['One', 'Two bold', 'Three']);

    const counter = await page.evaluateHandle(() => ({ count: 1 }));
    expect(await counter.evaluate((value) => (value.count += 1))).toBe(2);
    expect(await counter.evaluate((value, step) => (value.count += step), 10)).toBe(12);
    await counter.dispose();

    await page.evaluate(() => {
      setTimeout(() => ((window as unknown as ConformanceWindow).conformanceReady = true), 300);
    });
    await page.waitForFunction(() => (window as unknown as ConformanceWindow).conformanceReady === true);
  });
});

test('the page: console, errors, pictures, size, reload', async () => {
  await withDocument(async (page, root) => {
    const messages: string[] = [];
    const errors: Error[] = [];
    page.on('console', (message) => messages.push(`${message.type()}:${message.text()}`));
    page.on('pageerror', (error) => errors.push(error));
    await page.evaluate(() => {
      console.log('conformance says', 42);
      console.warn('conformance warns');
      setTimeout(() => {
        throw new Error('conformance uncaught');
      }, 0);
    });
    await expect
      .poll(() => messages)
      .toEqual(expect.arrayContaining(['log:conformance says 42', 'warning:conformance warns']));
    await expect.poll(() => errors.map((error) => error.message)).toEqual(['conformance uncaught']);

    const picture = join(test.info().outputPath('conformance.png'));
    await page.screenshot({ path: picture });
    const image = await readFile(picture);
    expect(image.subarray(1, 4).toString('latin1')).toBe('PNG');
    expect(image.length).toBeGreaterThan(1000);

    await page.setViewportSize({ width: 1000, height: 700 });
    expect(await page.evaluate(() => [window.innerWidth, window.innerHeight])).toEqual([1000, 700]);
    expect(page.viewportSize()).toEqual({ width: 1000, height: 700 });
    // Narrower than the application lets a user make its window.
    await page.setViewportSize({ width: 720, height: 560 });
    expect(await page.evaluate(() => [window.innerWidth, window.innerHeight])).toEqual([720, 560]);
    await page.setViewportSize({ width: 1440, height: 900 });
    expect(await page.evaluate(() => [window.innerWidth, window.innerHeight])).toEqual([1440, 900]);

    await page.emulateMedia({ colorScheme: 'dark' });
    expect(await page.evaluate(() => matchMedia('(prefers-color-scheme: dark)').matches)).toBe(true);
    await page.emulateMedia({ colorScheme: 'light' });
    expect(await page.evaluate(() => matchMedia('(prefers-color-scheme: dark)').matches)).toBe(false);

    await page.emulateMedia({ reducedMotion: 'reduce' });
    expect(await page.evaluate(() => matchMedia('(prefers-reduced-motion: reduce)').matches)).toBe(true);
    await page.emulateMedia({ reducedMotion: 'no-preference' });
    expect(await page.evaluate(() => matchMedia('(prefers-reduced-motion: reduce)').matches)).toBe(false);
    const selectionColour = () =>
      page.evaluate(() =>
        getComputedStyle(document.documentElement).getPropertyValue('--row-selected').trim(),
      );
    const ordinary = await selectionColour();
    await page.emulateMedia({ forcedColors: 'active' });
    expect(await selectionColour()).toBe('Highlight');
    await page.emulateMedia({ forcedColors: 'none' });
    expect(await selectionColour()).toBe(ordinary);

    // Requests are reported from the moment something listens.
    const requests: string[] = [];
    page.on('request', (request) => requests.push(request.url()));
    await page.reload();
    await expect(page.locator('#root')).toBeAttached();
    await expect(root).toHaveCount(0);
    expect(requests).toContain(await page.evaluate(() => location.href));
    expect(requests.some((url) => url.endsWith('.js'))).toBe(true);
    expect(await page.evaluate(() => document.readyState)).toBe('complete');
  });
});

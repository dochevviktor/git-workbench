// The right-click menus over text. There is no Electron test of this name: the shell and the web
// view of the Tauri build are what they depend on. Found while p08-investigation was ported.
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import type { Locator } from '@playwright/test';
import { expect, test } from '../support';
import { openTrustedFixture } from '../trusted-fixture';
import { auditFixture, selectText } from './fixture';

test('a text field and selected text have the menu of the application, and nothing has the one of the web view', async () => {
  const f = await auditFixture();
  const { page } = f;
  try {
    // What nothing has refused in the end is what the web view opens its own menu for.
    const events = () => page.evaluate(() => (window as unknown as { refused: boolean[] }).refused);
    const watch = () =>
      page.evaluate(() => {
        const refused: boolean[] = [];
        Object.assign(window, { refused });
        window.addEventListener('contextmenu', (event) =>
          setTimeout(() => refused.push(event.defaultPrevented)),
        );
      });
    await f.open();
    await watch();
    await page.keyboard.press('ControlOrMeta+1');
    const subject = page.getByTestId('commit-subject');
    const menu = page.getByRole('menu', { name: 'Text editing', exact: true });
    const choose = async (name: string) => {
      await subject.click({ button: 'right' });
      await expect(menu).toBeVisible();
      await menu.getByRole('menuitem', { name, exact: true }).click();
      await expect(menu).toHaveCount(0);
    };
    await subject.fill('Fix the menu');
    await subject.click({ button: 'right' });
    for (const name of ['Cut', 'Copy'])
      await expect(menu.getByRole('menuitem', { name, exact: true })).toBeDisabled();
    await page.keyboard.press('Escape');
    await expect(menu).toHaveCount(0);

    await choose('Select All');
    await choose('Copy');
    await expect.poll(() => f.app.desktop.readClipboard()).toBe('Fix the menu');
    await expect(subject).toHaveValue('Fix the menu');
    await choose('Cut');
    await expect(subject).toHaveValue('');
    await f.app.desktop.writeClipboard('Pasted subject');
    await choose('Paste');
    await expect(subject).toHaveValue('Pasted subject');
    await choose('Undo');
    await expect(subject).toHaveValue('');
    await choose('Redo');
    await expect(subject).toHaveValue('Pasted subject');

    // Selected text that no component has a menu for.
    await page.keyboard.press('ControlOrMeta+2');
    const middle = await selectText(page, page.locator('.history-full-hash'), f.head.slice(0, 12));
    await page.mouse.click(middle.x, middle.y, { button: 'right' });
    await page
      .getByRole('menu', { name: 'Selection', exact: true })
      .getByRole('menuitem', { name: 'Copy', exact: true })
      .click();
    await expect.poll(() => f.app.desktop.readClipboard()).toBe(f.head.slice(0, 12));

    // And where the application has no menu there is none.
    await page.evaluate(() => window.getSelection()!.removeAllRanges());
    const before = (await events()).length;
    await page.getByRole('toolbar', { name: 'Repository commands' }).click({ button: 'right' });
    await expect.poll(async () => (await events()).length).toBe(before + 1);
    await expect(page.getByRole('menu')).toHaveCount(0);
    expect(await events()).not.toContain(false);
  } finally {
    await f.close();
  }
});

test('Copy in the menu of a file or a diff copies the text that was selected', async () => {
  const f = await auditFixture();
  const { page } = f;
  const selection = () => page.evaluate(() => String(window.getSelection()));
  const copy = async (text: Locator, expected: string) => {
    await f.app.desktop.writeClipboard('before');
    const middle = await selectText(page, text, expected);
    expect(await selection()).toBe(expected);
    await page.mouse.click(middle.x, middle.y, { button: 'right' });
    const command = page.getByRole('menuitem', { name: 'Copy', exact: true });
    await expect(command).toBeVisible();
    // WebKit drops the selection when the menu takes the focus. The text stays marked all the same.
    expect(await selection()).toBe(expected);
    await command.click();
    await expect.poll(() => f.app.desktop.readClipboard()).toBe(expected);
    expect(await selection()).toBe(expected);
    await page.mouse.click(middle.x, middle.y, { button: 'right' });
    await expect(command).toBeVisible();
    await page.keyboard.press('Escape');
    await expect(command).toHaveCount(0);
    expect(await selection()).toBe(expected);
  };
  try {
    await writeFile(join(f.repo, 'code.txt'), 'Alpha\nBeta revised\nGamma\n');
    await f.run('add', '.');
    await f.run('commit', '-qm', 'Text to select');
    const opened = await page.evaluate(openTrustedFixture, f.repo);
    if (!opened.ok) throw new Error(opened.error.message);
    await page.reload();
    await page.getByRole('tab', { name: 'File Tree', exact: true }).click();
    await page.getByRole('treeitem', { name: 'code.txt', exact: true }).click();
    await expect(page.getByTestId('revision-blob')).toContainText('Gamma');
    await copy(page.getByTestId('revision-blob'), 'Beta revised');
    await page.getByRole('tab', { name: 'Changes', exact: true }).click();
    await page.getByTestId('commit-change').filter({ hasText: 'code.txt' }).click();
    await copy(
      page.getByTestId('diff-line').filter({ hasText: 'Beta revised' }).locator('code'),
      'Beta revised',
    );
  } finally {
    await f.close();
  }
});

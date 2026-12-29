import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import type { Locator, Page } from '@playwright/test';
import { GitRunner } from '../../helpers/git';
import { expect, launch } from '../support';
import type { Application, LaunchOptions } from '../support';
import { openTrustedFixture } from '../trusted-fixture';

/** The application on a profile directory, waited for until its window talks to the backend. */
export async function start(
  profile: string,
  env: Record<string, string> = {},
  options: Pick<LaunchOptions, 'args' | 'credentialStore'> = {},
): Promise<{ app: Application; page: Page }> {
  const app = await launch({ profile, env, ...options });
  const page = await app.firstWindow();
  await expect(page.locator('.app')).toHaveAttribute('data-desktop-status', 'connected');
  return { app, page };
}

/**
 * The link or folder the application handed to the system last. A click is answered before the
 * application acts on it: `await expect.poll(lastOpened(app)).toBe('https://…')`.
 */
export const lastOpened = (app: Application) => async () => (await app.desktop.opened()).at(-1)?.target;

/** The counterpart of `tests/e2e/p14-fixture.ts`: a two-commit repository and the application on it. */
export async function auditFixture() {
  const root = await mkdtemp(join(tmpdir(), 'git-workbench-p14-'));
  const repo = join(root, 'Café audit');
  const profile = join(root, 'profile');
  const git = new GitRunner();
  const run = async (...args: string[]) => (await git.run(args, { cwd: repo })).stdout.trim();
  let app: Application | undefined;
  const close = async () => {
    await app?.close();
    await rm(root, { recursive: true, force: true });
  };
  try {
    await mkdir(repo);
    await run('init', '-q', '-b', 'main');
    await run('config', 'user.name', 'Audit Author');
    await run('config', 'user.email', 'audit@example.test');
    await run('config', 'commit.gpgsign', 'false');
    await writeFile(join(repo, 'value.ts'), 'export const value = 1;\n');
    await run('add', '.');
    await run('commit', '-qm', 'Initial audit fixture');
    await writeFile(join(repo, 'value.ts'), 'export const value = 2;\n');
    await run('commit', '-qam', 'Second audit revision');
    const head = await run('rev-parse', 'HEAD');
    const started = performance.now();
    const launched = await start(profile);
    app = launched.app;
    const page = launched.page;
    const startupMs = performance.now() - started;
    const open = async () => {
      const result = await page.evaluate(openTrustedFixture, repo);
      if (!result.ok) throw new Error(result.error.message);
      await page.reload();
      await expect(page.locator('.history-full-hash')).toHaveText(head);
      return result.value;
    };
    return { root, repo, profile, git, run, app, page, head, startupMs, open, close };
  } catch (error) {
    await close();
    throw error;
  }
}

/**
 * Selects a text inside an element as a user does, by dragging over it, and answers the middle of
 * it. A selection made in code leaves the focus where it was, and WebKit drops such a selection
 * when a button is pressed on it.
 */
export async function selectText(page: Page, within: Locator, text: string) {
  const box = await within.evaluate((element, wanted) => {
    const walker = document.createTreeWalker(element, NodeFilter.SHOW_TEXT);
    const whole = element.textContent ?? '';
    const from = whole.indexOf(wanted);
    if (from < 0) throw new Error(`The element does not contain "${wanted}".`);
    const range = document.createRange();
    let passed = 0;
    for (let node = walker.nextNode(); node; node = walker.nextNode()) {
      const { length } = node.textContent!;
      if (from >= passed && from < passed + length) range.setStart(node, from - passed);
      if (from + wanted.length <= passed + length) {
        range.setEnd(node, from + wanted.length - passed);
        break;
      }
      passed += length;
    }
    const { x, y, width, height } = range.getBoundingClientRect();
    return { x, y, width, height };
  }, text);
  const middle = { x: box.x + box.width / 2, y: box.y + box.height / 2 };
  await page.mouse.move(box.x + 1, middle.y);
  await page.mouse.down();
  await page.mouse.move(box.x + box.width - 1, middle.y, { steps: 8 });
  await page.mouse.up();
  return middle;
}

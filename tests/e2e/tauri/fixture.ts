import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import type { Page } from '@playwright/test';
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

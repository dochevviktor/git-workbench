// The part of tests/e2e/windows-native.test.ts that says something on Linux: the window controls, a
// commit in a repository with Windows line endings under a path with spaces and an accent, the
// restart on the same profile, and a credential store that works. What only Windows can show is
// lost until there is a driver for WebView2: its window states, its credential store and Git for
// Windows. The driver here is WebKitWebDriver, so there is nothing to skip on other systems.
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { GitRunner } from '../../helpers/git';
import { expect, test } from '../support';
import type { Application } from '../support';
import { openTrustedFixture } from '../trusted-fixture';
import { start } from './fixture';

test('window controls, CRLF commit, profile restart and credential encryption', async () => {
  const root = await mkdtemp(join(tmpdir(), 'workbench-windows-'));
  const cwd = join(root, 'Café repository with spaces');
  const profile = join(root, 'profile');
  const git = new GitRunner();
  const run = async (...args: string[]) => (await git.run(args, { cwd })).stdout.trim();
  let application: Application | undefined;
  try {
    await mkdir(cwd);
    await run('init', '-q', '-b', 'main');
    await run('config', 'user.name', 'Windows Fixture');
    await run('config', 'user.email', 'windows@example.test');
    await run('config', 'core.autocrlf', 'true');
    await writeFile(join(cwd, 'hello.txt'), 'initial\r\n');
    await run('add', '.');
    await run('commit', '--no-gpg-sign', '-qm', 'Initial Windows revision');
    const first = await start(profile);
    application = first.app;
    const { desktop, control } = first.app;
    let { page } = first;
    const opened = await page.evaluate(openTrustedFixture, cwd);
    if (!opened.ok) throw new Error(opened.error.message);
    await page.reload();
    await expect(page.locator('.history-full-hash')).toHaveText(await run('rev-parse', 'HEAD'));

    // Native state transitions are observed, not mocked window methods.
    const mainWindow = async () => (await desktop.windows())[0]!;
    const maximized = async () => (await mainWindow()).maximized;
    await page.getByRole('button', { name: 'Maximize', exact: true }).click();
    await expect.poll(maximized).toBe(true);
    await page.getByRole('button', { name: 'Restore', exact: true }).click();
    await expect.poll(maximized).toBe(false);
    // Wayland lets a window choose its size and not its place.
    const size = { width: 1000, height: 700 };
    await control.send('window.set-bounds', size);
    await expect
      .poll(() => page.evaluate(() => ({ width: window.innerWidth, height: window.innerHeight })))
      .toEqual(size);
    // It does not tell a window that it is minimized either: read what the window was told.
    const commanded = async () => (await control.send('window.commanded')) as { action: string }[];
    const before = (await commanded()).length;
    await page.getByRole('button', { name: 'Minimize', exact: true }).click();
    await expect
      .poll(async () => (await commanded()).slice(before).map(({ action }) => action))
      .toEqual(['minimize']);
    await control.send('window.command', { action: 'unminimize' });
    await control.send('window.command', { action: 'focus' });
    await expect.poll(async () => (await mainWindow()).focused).toBe(true);

    await writeFile(join(cwd, 'hello.txt'), 'initial\r\ncommitted on Windows\r\n');
    await page.getByRole('button', { name: /^Local Changes/u }).click();
    await expect(page.getByTestId('working-changes-unstaged').getByTestId('working-change')).toHaveCount(1);
    await page.getByTestId('working-unstaged-action').click();
    await expect(page.getByTestId('working-changes-staged').getByTestId('working-change')).toHaveCount(1);
    await page.getByTestId('commit-subject').fill('Native Windows commit');
    await page.getByTestId('commit-submit').click();
    await expect.poll(() => run('log', '-1', '--format=%s')).toBe('Native Windows commit');
    expect(await run('status', '--porcelain')).toBe('');
    expect(await readFile(join(cwd, 'hello.txt'), 'utf8')).toBe('initial\r\ncommitted on Windows\r\n');
    expect((await git.run(['show', 'HEAD:hello.txt'], { cwd })).stdout).toBe(
      'initial\ncommitted on Windows\n',
    );

    // The double of the credential store starts empty. The application makes its key once, keeps it
    // there and can then encrypt; what it encrypts and reads back is asserted in p11-hosting.
    const storage = async () => {
      const accounts = await page.evaluate(() => window.desktop!.hosting.listAccounts());
      return accounts.ok && accounts.value.secureStorageAvailable;
    };
    expect(await storage()).toBe(true);
    expect(await storage()).toBe(true);
    expect(await control.send('secrets.state')).toMatchObject({ store: 'memory', hasKey: true, stores: 1 });
    await page.screenshot({ path: test.info().outputPath('windows-native.png') });
    await application.close();
    ({ app: application, page } = await start(profile));
    await expect(
      page.getByRole('tab', { name: /Café repository with spaces, Clean working tree/u }),
    ).toBeVisible();
    await expect(page.locator('.history-full-hash')).toHaveText(await run('rev-parse', 'HEAD'));
  } finally {
    await application?.close();
    await rm(root, { recursive: true, force: true });
  }
});

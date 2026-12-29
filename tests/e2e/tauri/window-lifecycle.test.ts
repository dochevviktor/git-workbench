// The Tauri port of tests/e2e/window-lifecycle.test.ts: the same steps and assertions. Dropped: the
// part that ran only on macOS (a window recreated by Dock and Finder events), where there is no driver
// for the application's web view.
import { mkdir, mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { GitRunner } from '../../helpers/git';
import { expect, launchSecondInstance, test } from '../support';
import type { Application } from '../support';
import { start } from './fixture';

/** The bounds of the only window, as the application saves them: its position and content size. */
async function bounds(application: Application) {
  const windows = await application.desktop.windows();
  expect(windows).toHaveLength(1);
  return { ...windows[0]!.position, ...windows[0]!.innerSize };
}

test('opens CLI and second-instance repositories without reload and restores window bounds', async () => {
  const root = await mkdtemp(join(tmpdir(), 'git-workbench-launch-e2e-'));
  const profile = join(root, 'profile');
  const first = join(root, 'first');
  const other = join(root, '-second');
  const git = new GitRunner();
  await mkdir(first);
  await mkdir(other);
  await git.run(['init', '--quiet', '--initial-branch=main'], { cwd: first });
  await git.run(['init', '--quiet', '--initial-branch=main'], { cwd: other });
  let application: Application | undefined;
  try {
    const launched = await start(profile, {}, { args: ['--', first] });
    application = launched.app;
    let page = launched.page;
    const launch = await application.control.send('app.info');
    await expect(
      page.getByRole('tab', { name: /first, Working-tree status unavailable/u }),
      JSON.stringify(launch),
    ).toBeVisible();
    await page.evaluate(() => {
      Object.assign(window, { launchTestMarker: 'retained' });
    });
    const second = launchSecondInstance({ profile, args: ['--', './-second'], cwd: root });
    // Bounded by the timeout of the test: a second instance that never ends fails it here.
    expect(await second.exited, second.output()).toBe(0);
    await expect(
      page.getByRole('tab', { name: /-second, Working-tree status unavailable/u }),
      second.output(),
    ).toHaveAttribute('aria-selected', 'true');
    expect(
      await page.evaluate(() => (window as unknown as { launchTestMarker: string }).launchTestMarker),
    ).toBe('retained');
    // Exercise the OS event route independently of macOS delivering an actual Finder/Dock event.
    await application.control.send('app.open-paths', { paths: [first] });
    await expect(page.getByRole('tab', { name: /first, Working-tree status unavailable/u })).toHaveAttribute(
      'aria-selected',
      'true',
    );
    expect(
      await page.evaluate(() => (window as unknown as { launchTestMarker: string }).launchTestMarker),
    ).toBe('retained');
    await page.getByRole('tab', { name: /-second, Working-tree status unavailable/u }).click();
    await application.control.send('window.set-bounds', { x: 0, y: 0, width: 1000, height: 700 });
    await expect.poll(() => bounds(application!)).toMatchObject({ width: 1000, height: 700 });
    const normalBounds = await bounds(application);
    await application.close();
    application = undefined;
    expect(JSON.parse(await readFile(join(profile, 'window-state.json'), 'utf8'))).toMatchObject({
      version: 1,
      bounds: normalBounds,
      maximized: false,
    });
    const again = await start(profile);
    application = again.app;
    page = again.page;
    await expect(
      page.getByRole('tab', { name: /-second, Working-tree status unavailable/u }),
    ).toHaveAttribute('aria-selected', 'true');
    expect(await bounds(application)).toEqual(normalBounds);
  } finally {
    await application?.close();
    await rm(root, { recursive: true, force: true });
  }
});

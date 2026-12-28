// The Tauri port of the stash case of tests/e2e/p06-workflows.test.ts, with the fixture it uses.
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { GitRunner } from '../../helpers/git';
import { expect, test } from '../support';
import { openTrustedFixture } from '../trusted-fixture';
import { start } from './fixture';

async function uiFixture(kind: 'binary' | 'text' | 'lines' | 'multi') {
  const root = await mkdtemp(join(tmpdir(), 'git-workbench-p06-ui-'));
  const cwd = join(root, 'work');
  await mkdir(cwd);
  const git = new GitRunner();
  const run = async (...args: string[]) => (await git.run(args, { cwd })).stdout.trim();
  const file = (content: string | Buffer) => writeFile(join(cwd, 'value.txt'), content);
  await run('init', '--quiet', '--initial-branch=main');
  await run('config', 'user.name', 'P06 UI');
  await run('config', 'user.email', 'p06-ui@example.test');
  await run('config', 'commit.gpgsign', 'false');
  const lines = Array.from({ length: 30 }, (_, index) => `line ${index}`).join('\n') + '\n';
  await file(
    kind === 'binary' ? Buffer.from([0, 1]) : kind === 'lines' || kind === 'multi' ? lines : 'base\n',
  );
  await run('add', '--all');
  await run('commit', '--quiet', '-m', 'Base');
  if (kind !== 'lines') {
    await run('checkout', '--quiet', '-b', 'feature');
    await file(
      kind === 'binary'
        ? Buffer.from([0, 2])
        : kind === 'multi'
          ? lines.replace('line 2\n', 'feature 2\n').replace('line 22\n', 'feature 22\n')
          : 'feature\n',
    );
    await run('commit', '--quiet', '-am', 'Feature');
    await run('checkout', '--quiet', 'main');
    await file(
      kind === 'binary'
        ? Buffer.from([0, 3])
        : kind === 'multi'
          ? lines.replace('line 2\n', 'main 2\n').replace('line 22\n', 'main 22\n')
          : 'main\n',
    );
    await run('commit', '--quiet', '-am', 'Main');
  } else await file(lines.replace('line 2\n', 'selected\n').replace('line 22\n', 'remaining\n'));
  let { app, page } = await start(join(root, 'profile'));
  expect((await page.evaluate(openTrustedFixture, cwd)).ok).toBe(true);
  await page.reload();
  await expect(page.getByTestId('history-commit').first()).toBeVisible();
  return {
    root,
    cwd,
    run,
    file,
    lines,
    page,
    restart: async () => {
      await app.close();
      ({ app, page } = await start(join(root, 'profile')));
      return page;
    },
    close: async () => {
      await app.close();
      await rm(root, { recursive: true, force: true });
    },
  };
}

test('P06 stashes a hunk from Local Changes with a read-only Cancel', async () => {
  const f = await uiFixture('lines');
  const page = f.page;
  try {
    await page.getByRole('button', { name: /Local Changes/u }).click();
    await page.getByTestId('working-change').filter({ hasText: 'value.txt' }).click();
    await page.getByTestId('diff-content').getByText('selected', { exact: true }).hover();
    await page.getByTestId('diff-hunk-stash').first().click();
    const dialog = page.getByTestId('stash-dialog');
    await expect(dialog).toContainText('Selected hunk in value.txt');
    await page.screenshot({ path: test.info().outputPath('partial-stash.png') });
    await dialog.getByRole('button', { name: 'Cancel', exact: true }).click();
    expect(await f.run('stash', 'list')).toBe('');
    expect(await readFile(join(f.cwd, 'value.txt'), 'utf8')).toContain('selected');
    await page.getByTestId('diff-content').getByText('selected', { exact: true }).hover();
    await page.getByTestId('diff-hunk-stash').first().click();
    await dialog.getByPlaceholder('Stash message (optional)').fill('Selected hunk');
    await dialog.getByRole('button', { name: 'Save Stash', exact: true }).click();
    await expect.poll(() => f.run('stash', 'list')).toContain('Selected hunk');
    await expect
      .poll(() => readFile(join(f.cwd, 'value.txt'), 'utf8'))
      .toBe(f.lines.replace('line 22\n', 'remaining\n'));
    expect(await f.run('show', 'refs/stash:value.txt')).toBe(
      f.lines.replace('line 2\n', 'selected\n').trim(),
    );
  } finally {
    await f.close();
  }
});

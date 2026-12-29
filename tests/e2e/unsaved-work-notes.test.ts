// What the window says about work that an action would leave out or delete: nested repositories in
// Local Changes, and the changed paths in the dialog that removes a worktree.
import { access, mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { GitRunner } from '../helpers/git';
import { expect, test } from './support';
import type { Application } from './support';
import { openTrustedFixture } from './trusted-fixture';
import { start } from './fixture';

async function fixture() {
  const root = await mkdtemp(join(tmpdir(), 'git-workbench-notes-'));
  const repository = join(root, 'repository');
  const git = new GitRunner();
  const run = async (args: string[], cwd = repository) => (await git.run(args, { cwd })).stdout;
  const init = async (path: string) => {
    await mkdir(path, { recursive: true });
    await run(['init', '--quiet', '--initial-branch=main'], path);
    await run(['config', 'user.name', 'Notes Author'], path);
    await run(['config', 'user.email', 'notes@example.test'], path);
    await writeFile(join(path, 'base.txt'), 'base\n');
    await run(['add', '--all'], path);
    await run(['commit', '--quiet', '-m', 'base'], path);
  };
  await init(repository);
  return { root, repository, run, init };
}

test('Stage All leaves a nested repository out, says why, and stages every other file', async () => {
  const f = await fixture();
  let application: Application | undefined;
  try {
    await f.init(join(f.repository, 'vendored'));
    await writeFile(join(f.repository, 'base.txt'), 'changed\n');
    await writeFile(join(f.repository, 'new.txt'), 'new\n');
    const started = await start(join(f.root, 'profile'));
    application = started.app;
    const page = started.page;
    expect((await page.evaluate(openTrustedFixture, f.repository)).ok).toBe(true);
    await page.reload();
    await page.getByRole('button', { name: /^Local Changes/u }).click();
    const unstaged = page.getByTestId('working-changes-unstaged');
    const staged = page.getByTestId('working-changes-staged');
    const nested = unstaged.getByTestId('working-change').filter({ hasText: 'vendored' });
    await expect(nested).toContainText('nested repository');
    await expect(page.getByTestId('nested-repositories')).toHaveText(
      'A nested repository is listed. Stage leaves it out.',
    );
    await nested.click();
    await expect(page.getByTestId('nested-repository-note')).toContainText('add it as a submodule');
    await page.screenshot({ path: test.info().outputPath('nested-repository.png') });

    await unstaged.getByRole('button', { name: 'Stage All', exact: true }).click();
    await expect(staged.getByTestId('working-change')).toHaveCount(2);
    await expect(unstaged.getByTestId('working-change')).toHaveCount(1);
    expect(await f.run(['diff', '--cached', '--name-only'])).toBe('base.txt\nnew.txt\n');
  } finally {
    await application?.close();
    await rm(f.root, { recursive: true, force: true });
  }
});

test('a checkout saves the files beside a nested repository, and the dialog names what is left out', async () => {
  const f = await fixture();
  let application: Application | undefined;
  try {
    await f.run(['branch', 'topic']);
    await f.init(join(f.repository, 'vendored'));
    await writeFile(join(f.repository, 'base.txt'), 'changed\n');
    const started = await start(join(f.root, 'profile'));
    application = started.app;
    const page = started.page;
    expect((await page.evaluate(openTrustedFixture, f.repository)).ok).toBe(true);
    await page.reload();
    await page.getByRole('treeitem', { name: 'topic', exact: true }).click({ button: 'right' });
    await page.getByRole('menuitem', { name: "Checkout 'topic'", exact: true }).click();
    const dialog = page.getByTestId('reference-dialog');
    await dialog.getByRole('radio', { name: 'Discard', exact: true }).check();
    await expect(dialog.getByTestId('discard-preview').getByRole('listitem')).toHaveText(['base.txt']);
    await dialog.getByRole('radio', { name: 'Stash and reapply', exact: true }).check();
    await expect(dialog.getByTestId('left-out-note')).toHaveText(
      'Not saved, and left as it is: vendored/. A stash does not hold nested repositories or submodules.',
    );
    await page.screenshot({ path: test.info().outputPath('left-out.png') });
    await dialog.getByTestId('reference-dialog-submit').click();
    await expect(dialog).toHaveCount(0);
    await expect.poll(() => f.run(['branch', '--show-current'])).toBe('topic\n');
    await expect.poll(() => f.run(['status', '--porcelain'])).toBe(' M base.txt\n?? vendored/\n');
    await access(join(f.repository, 'vendored', 'base.txt'));
  } finally {
    await application?.close();
    await rm(f.root, { recursive: true, force: true });
  }
});

test('the dialog that removes a worktree lists what would be discarded, hidden edits too', async () => {
  const f = await fixture();
  let application: Application | undefined;
  try {
    const linked = join(f.root, 'linked');
    await f.run(['worktree', 'add', '--quiet', '-b', 'feature', linked]);
    await f.run(['update-index', '--assume-unchanged', 'base.txt'], linked);
    await writeFile(join(linked, 'base.txt'), 'hidden edit\n');
    for (let index = 0; index < 60; index += 1)
      await writeFile(join(linked, `local-${String(index).padStart(2, '0')}.txt`), 'not committed\n');
    const started = await start(join(f.root, 'profile'));
    application = started.app;
    const page = started.page;
    expect((await page.evaluate(openTrustedFixture, f.repository)).ok).toBe(true);
    await page.reload();
    const row = page.locator('.tree-row.worktree').filter({ hasText: 'linked' });
    await expect(row).toContainText('Dirty');
    await application.control.send('window.set-bounds', { width: 880, height: 600 });
    await row.click({ button: 'right' });
    await page.getByRole('menuitem', { name: 'Delete Worktree…', exact: true }).click();
    const remove = page.getByRole('dialog', { name: 'Remove Worktree', exact: true });
    const changes = remove.getByTestId('worktree-changes');
    await expect(changes.getByRole('listitem')).toHaveCount(50);
    await expect(changes).toContainText('base.txt (edited, but Git is set to ignore changes to it)');
    await expect(changes).toContainText('This list is incomplete: it shows 50 of 61 changed paths.');
    await expect(remove.getByTestId('reference-dialog-submit')).toBeDisabled();
    await page.screenshot({ path: test.info().outputPath('worktree-removal.png') });
    const bounds = (await remove.boundingBox())!;
    expect(bounds.y).toBeGreaterThanOrEqual(0);
    expect(bounds.y + bounds.height).toBeLessThanOrEqual(600);
    await remove.getByRole('checkbox').check();
    await remove.getByTestId('reference-dialog-submit').click();
    await expect(remove).toHaveCount(0);
    await expect(access(linked)).rejects.toThrow();
  } finally {
    await application?.close();
    await rm(f.root, { recursive: true, force: true });
  }
});

// The Tauri port of tests/e2e/worktree.test.ts: the same steps and assertions.
import { openTrustedFixture } from '../trusted-fixture';
import { mkdir, mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { expect, launch, test } from '../support';
import type { Application } from '../support';
import { GitRunner } from '../../helpers/git';

test('F22 creates, opens, labels, and removes a linked worktree', async () => {
  const root = await mkdtemp(join(tmpdir(), 'git-workbench-f22-e2e-'));
  const repository = join(root, 'repository');
  const linked = join(root, 'linked-worktree');
  const git = new GitRunner();
  let application: Application | undefined;
  try {
    await mkdir(repository);
    await git.run(['init', '--quiet', '--initial-branch=main'], { cwd: repository });
    await git.run(['config', 'user.name', 'F22 Author'], { cwd: repository });
    await git.run(['config', 'user.email', 'f22@example.test'], { cwd: repository });
    await git.run(['commit', '--quiet', '--allow-empty', '-m', 'base'], { cwd: repository });
    await git.run(['branch', 'feature'], { cwd: repository });

    application = await launch({ profile: join(root, 'profile') });
    const page = await application.firstWindow();
    await expect(page.locator('.app')).toHaveAttribute('data-desktop-status', 'connected');
    const opened = await page.evaluate(openTrustedFixture, repository);
    expect(opened.ok).toBe(true);
    await page.reload();
    await expect(page.getByTestId('history-commit').first()).toBeVisible();
    await expect(page.getByRole('treeitem', { name: 'feature', exact: true })).toBeVisible();

    await page.getByRole('treeitem', { name: 'feature', exact: true }).click({ button: 'right' });
    await page.getByRole('menuitem', { name: "Create Worktree from 'feature'…", exact: true }).click();
    const create = page.getByRole('dialog', { name: 'Checkout Branch as Worktree', exact: true });
    await create.getByLabel('Location:').fill(linked);
    await create.getByTestId('reference-dialog-submit').click();
    await expect(create).toHaveCount(0);
    await expect
      .poll(async () => (await git.run(['worktree', 'list', '--porcelain'], { cwd: repository })).stdout)
      .toContain(linked.replaceAll('\\', '/'));
    await expect(page.getByRole('tab', { name: /^linked-worktree,/u })).toBeVisible();
    await expect(page.getByRole('tab', { name: /^linked-worktree,/u })).toHaveAttribute(
      'aria-label',
      /Linked worktree/u,
    );

    await page.getByRole('tab', { name: /^repository,/u }).click();
    const linkedRow = page.locator('.tree-row.worktree').filter({ hasText: 'feature' });
    await expect(linkedRow).toBeVisible();
    await linkedRow.click({ button: 'right' });
    await page.getByRole('menuitem', { name: 'Delete Worktree…', exact: true }).click();
    const remove = page.getByRole('dialog', { name: 'Remove Worktree', exact: true });
    await remove.getByTestId('reference-dialog-submit').click();
    await expect(remove).toHaveCount(0);
    await expect
      .poll(async () => (await git.run(['worktree', 'list', '--porcelain'], { cwd: repository })).stdout)
      .not.toContain(linked.replaceAll('\\', '/'));
    await expect(page.getByRole('tab', { name: /^linked-worktree,/u })).toHaveCount(0);
    await expect(page.getByRole('treeitem', { name: 'Worktrees', exact: true })).toHaveCount(0);
  } finally {
    await application?.close();
    await rm(root, { recursive: true, force: true });
  }
});

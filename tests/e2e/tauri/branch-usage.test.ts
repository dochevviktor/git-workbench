// The Tauri port of tests/e2e/branch-usage.test.ts: the same steps and assertions.
import { readFile, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { expect, test } from '../support';
import { auditFixture } from './fixture';
import { installIpcGate } from './ipc-gate';

test('sidebar warns about missing upstreams and deletes a Ctrl/Shift branch selection', async () => {
  const f = await auditFixture();
  try {
    for (const branch of ['merged-a', 'merged-b', 'merged-c']) {
      await f.run('branch', branch);
      await f.run('config', `branch.${branch}.remote`, 'origin');
      await f.run('config', `branch.${branch}.merge`, `refs/heads/${branch}`);
    }
    await f.run('config', 'remote.origin.url', join(f.root, 'unused.git'));
    await f.run('config', 'remote.origin.fetch', '+refs/heads/*:refs/remotes/origin/*');
    await f.page.evaluate(() => window.desktop!.repository.setAutomaticFetch({ enabled: false }));
    await f.open();
    const tree = f.page.getByRole('tree', { name: 'References', exact: true });
    const row = (name: string) =>
      tree
        .getByRole('treeitem')
        .filter({ has: f.page.locator('.tree-label', { hasText: new RegExp(`^${name}$`) }) });
    await expect(row('merged-a')).toBeVisible();
    await f.page.screenshot({ path: test.info().outputPath('branches-before-selection.png') });
    await expect(row('merged-a')).toHaveAttribute('title', /origin\/merged-a no longer exists/);
    await expect(row('merged-a').locator('.reference-gone')).toBeVisible();
    await expect(row('merged-a')).not.toContainText('gone');
    await row('merged-a').click();
    await row('main').click({ modifiers: ['ControlOrMeta'] });
    await row('main').click({ button: 'right' });
    await expect(f.page.getByRole('menuitem', { name: 'Delete 2 Branches…', exact: true })).toBeDisabled();
    await f.page.keyboard.press('Escape');
    await row('merged-a').click();
    await row('merged-b').click({ modifiers: ['ControlOrMeta'] });
    await expect(tree.locator('[aria-selected="true"]')).toHaveCount(2);
    await row('merged-b').click({ modifiers: ['ControlOrMeta'] });
    await tree.press('Delete');
    await expect(f.page.getByTestId('reference-dialog')).toContainText("Remove the branch 'merged-a'");
    await f.page.getByTestId('reference-dialog').getByRole('button', { name: 'Cancel', exact: true }).click();
    await row('merged-b').click({ modifiers: ['ControlOrMeta'] });
    await row('merged-b').click({ button: 'right' });
    await f.page.getByRole('menuitem', { name: 'Delete 2 Branches…', exact: true }).click();
    const dialog = f.page.getByTestId('reference-dialog');
    await expect(dialog.getByRole('checkbox', { name: /merged-a/ })).toBeChecked();
    await expect(dialog.getByRole('checkbox', { name: /merged-b/ })).toBeChecked();
    await expect(dialog.getByRole('checkbox', { name: /merged-c/ })).not.toBeChecked();
    await dialog.getByRole('button', { name: 'Cancel', exact: true }).click();
    await row('merged-c').click({ modifiers: ['Shift'] });
    await expect(tree.locator('[aria-selected="true"]')).toHaveCount(2);
    await row('merged-a').click({ modifiers: ['ControlOrMeta'] });
    await expect(tree.locator('[aria-selected="true"]')).toHaveCount(3);
    await f.page.screenshot({ path: test.info().outputPath('branches-multi-selection.png') });
    await tree.press('Delete');
    await dialog.getByRole('button', { name: 'Delete 3 Branches', exact: true }).click();
    await expect(dialog).toHaveCount(0);
    await expect
      .poll(() => f.run('for-each-ref', '--format=%(refname)', 'refs/heads'))
      .toBe('refs/heads/main');
    await expect(tree.locator('[aria-selected="true"]')).toHaveCount(0);
  } finally {
    await f.close();
  }
});

test('checkout keeps staged stash conflicts on the destination and can return after reload', async () => {
  const f = await auditFixture();
  try {
    await f.run('checkout', '-qb', 'updated');
    await writeFile(join(f.repo, 'value.ts'), 'export const value = 3;\n');
    await f.run('commit', '-qam', 'Updated branch');
    await f.run('checkout', '-q', 'main');
    await writeFile(join(f.repo, 'value.ts'), 'export const value = 4;\n');
    await f.run('add', 'value.ts');
    await writeFile(join(f.repo, 'draft.txt'), 'untracked draft\n');
    await f.open();
    const row = f.page
      .getByRole('tree', { name: 'References', exact: true })
      .getByRole('treeitem')
      .filter({ has: f.page.locator('.tree-label', { hasText: /^updated$/ }) });
    await row.dblclick();
    const dialog = f.page.getByTestId('reference-dialog');
    await dialog.getByRole('radio', { name: 'Stash and reapply', exact: true }).check();
    await dialog.getByRole('button', { name: 'Checkout', exact: true }).click();
    await expect(dialog).toHaveCount(0);
    await expect.poll(() => f.run('branch', '--show-current')).toBe('updated');
    await expect.poll(() => f.run('ls-files', '--unmerged')).not.toBe('');
    await expect(f.page.getByTestId('reference-status')).toContainText('stash is retained');
    await f.page.reload();
    const recovery = f.page.getByTestId('recovery-panel');
    await expect(recovery.getByRole('button', { name: 'Resolve', exact: true })).toBeVisible();
    await f.page.screenshot({ path: test.info().outputPath('checkout-conflicts.png') });
    await recovery.getByRole('button', { name: 'Abort stash…', exact: true }).click();
    await expect(
      dialog.getByRole('checkbox', { name: "Return to 'main' and restore my changes", exact: true }),
    ).toBeChecked();
    await f.page.screenshot({ path: test.info().outputPath('checkout-abort.png') });
    await dialog.getByRole('button', { name: 'Confirm Abort', exact: true }).click();
    await expect(dialog).toHaveCount(0);
    expect(await f.run('branch', '--show-current')).toBe('main');
    expect(await f.run('show', ':value.ts')).toBe('export const value = 4;');
    expect(await readFile(join(f.repo, 'draft.txt'), 'utf8')).toBe('untracked draft\n');
    expect(await f.run('stash', 'list')).not.toBe('');
  } finally {
    await f.close();
  }
});

test('checkout completion does not wait for a slow reference refresh', async () => {
  const f = await auditFixture();
  let gate: Awaited<ReturnType<typeof installIpcGate>> | undefined;
  try {
    await f.run('branch', 'destination');
    await writeFile(join(f.repo, 'value.ts'), 'export const value = 4;\n');
    await f.open();
    await f.page
      .getByRole('tree', { name: 'References', exact: true })
      .getByRole('treeitem')
      .filter({ has: f.page.locator('.tree-label', { hasText: /^destination$/ }) })
      .dblclick();
    const dialog = f.page.getByTestId('reference-dialog');
    await expect(dialog.getByRole('button', { name: 'Checkout', exact: true })).toBeEnabled();
    gate = await installIpcGate(f.app, [{ channel: 'repository:get-reference-context', phase: 'after' }]);
    await gate.pause();
    await dialog.getByRole('button', { name: 'Checkout', exact: true }).click();
    await gate.wait();
    await expect(dialog).toHaveCount(0);
    expect(await f.run('branch', '--show-current')).toBe('destination');
    await expect(f.page.getByTestId('reference-status')).toContainText("Checked out 'destination'");
    const destination = f.page
      .getByRole('tree', { name: 'References', exact: true })
      .getByRole('treeitem')
      .filter({ has: f.page.locator('.tree-label', { hasText: /^destination$/ }) });
    await destination.click();
    await destination.press('F2');
    await gate.release();
    await expect(dialog).toContainText('Rename Local Branch');
    await expect(dialog.getByTestId('reference-name')).toHaveValue('destination');
  } finally {
    await gate?.dispose();
    await f.close();
  }
});

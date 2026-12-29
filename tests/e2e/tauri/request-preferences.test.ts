// The Tauri port of tests/e2e/request-preferences.test.ts: the same steps and assertions,
// except that "Discard" is no longer remembered (useLocalChangesPolicy, 2026-12-29).
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { expect, launch, test } from '../support';
import type { Application } from '../support';
import type { Page } from '@playwright/test';
import { GitRunner } from '../../helpers/git';
import { openTrustedFixture } from '../trusted-fixture';

async function preferenceFixture() {
  const root = await mkdtemp(join(tmpdir(), 'git-workbench-request-preferences-'));
  const first = join(root, 'first');
  const second = join(root, 'second');
  const bare = join(root, 'origin.git');
  const git = new GitRunner();
  const run = async (cwd: string, ...args: string[]) => (await git.run(args, { cwd })).stdout.trim();
  let app: Application | undefined;
  const close = async () => {
    await app?.close();
    await rm(root, { recursive: true, force: true });
  };
  try {
    await mkdir(first);
    await run(first, 'init', '-q', '-b', 'main');
    await run(first, 'config', 'user.name', 'Request Preferences');
    await run(first, 'config', 'user.email', 'request-preferences@example.test');
    await run(first, 'config', 'commit.gpgsign', 'false');
    await writeFile(join(first, 'value.txt'), 'base\n');
    await run(first, 'add', '.');
    await run(first, 'commit', '-qm', 'Base');
    const base = await run(first, 'rev-parse', 'HEAD');
    await writeFile(join(first, 'value.txt'), 'second\n');
    await run(first, 'commit', '-qam', 'Second revision');
    const head = await run(first, 'rev-parse', 'HEAD');
    await run(first, 'init', '-q', '--bare', '-b', 'main', bare);
    await run(first, 'remote', 'add', 'origin', bare);
    await run(first, 'push', '-qu', 'origin', 'main');
    await run(first, 'clone', '-q', bare, second);
    await run(second, 'config', 'user.name', 'Request Preferences');
    await run(second, 'config', 'user.email', 'request-preferences@example.test');
    await run(second, 'config', 'commit.gpgsign', 'false');
    for (const repo of [first, second]) {
      await run(repo, 'branch', 'other');
      await writeFile(join(repo, 'value.txt'), 'saved local changes\n');
      await run(repo, 'add', 'value.txt');
      await writeFile(join(repo, 'draft.txt'), 'untracked draft\n');
    }
    const relaunch = async () => {
      app = await launch({ profile: join(root, 'profile') });
      const page = await app.firstWindow();
      await expect(page.locator('.app')).toHaveAttribute('data-desktop-status', 'connected');
      await page.evaluate(() => window.desktop!.repository.setAutomaticFetch({ enabled: false }));
      return { app, page };
    };
    const open = async (page: Page, repo: string) => {
      expect((await page.evaluate(openTrustedFixture, repo)).ok).toBe(true);
      await page.reload();
      await expect(page.getByTestId('history-commit').first()).toBeVisible();
    };
    const launched = await relaunch();
    await open(launched.page, first);
    return {
      ...launched,
      first,
      second,
      bare,
      base,
      head,
      run,
      open,
      restart: async () => {
        await app?.close();
        app = undefined;
        return relaunch();
      },
      close,
    };
  } catch (error) {
    await close();
    throw error;
  }
}

async function newBranch(page: Page) {
  await page.getByRole('button', { name: 'Branch', exact: true }).click();
  const dialog = page.getByRole('dialog', { name: 'Create Branch', exact: true });
  await expect(dialog).toBeVisible();
  return dialog;
}

async function historyAction(page: Page, commitId: string, action: string) {
  await page.locator(`[data-commit-id="${commitId}"]`).click({ button: 'right' });
  await page.getByRole('menuitem', { name: action, exact: true }).click();
  const dialog = page.getByTestId('reference-dialog');
  await expect(dialog).toBeVisible();
  return dialog;
}

test('request choices survive cancel, repository changes, workspace windows and a full restart', async () => {
  const f = await preferenceFixture();
  let page = f.page;
  try {
    let dialog = await newBranch(page);
    const checkout = () => dialog.getByRole('checkbox', { name: 'Check out after creating', exact: true });
    await expect(checkout()).not.toBeChecked();
    await checkout().check();
    await dialog.getByRole('radio', { name: 'Stash and reapply', exact: true }).check();
    await dialog.getByTestId('reference-name').fill('canceled-name');
    await dialog.getByRole('button', { name: 'Cancel', exact: true }).click();

    dialog = await newBranch(page);
    await expect(checkout()).toBeChecked();
    await expect(dialog.getByRole('radio', { name: 'Stash and reapply', exact: true })).toBeChecked();
    await expect(dialog.getByTestId('reference-name')).toHaveValue('');
    await page.screenshot({ path: test.info().outputPath('remembered-create-branch.png') });
    await dialog.getByRole('radio', { name: 'Discard', exact: true }).check();
    await page.keyboard.press('Escape');
    // Discarding work holds for the dialog it was chosen in. The next one opens on the last safe choice.
    dialog = await newBranch(page);
    await expect(dialog.getByRole('radio', { name: 'Discard', exact: true })).not.toBeChecked();
    await expect(dialog.getByRole('radio', { name: 'Stash and reapply', exact: true })).toBeChecked();
    await dialog.getByRole('radio', { name: 'Stash and reapply', exact: true }).check();
    await checkout().uncheck();
    await page.keyboard.press('Escape');
    dialog = await newBranch(page);
    await expect(checkout()).not.toBeChecked();
    await checkout().check();
    await expect(dialog.getByRole('radio', { name: 'Stash and reapply', exact: true })).toBeChecked();
    await page.keyboard.press('Escape');

    await f.open(page, f.second);
    dialog = await newBranch(page);
    await expect(checkout()).toBeChecked();
    await expect(dialog.getByRole('radio', { name: 'Stash and reapply', exact: true })).toBeChecked();
    await dialog.getByTestId('reference-name').fill('remembered-flow');
    await dialog.getByRole('button', { name: 'Create and Checkout', exact: true }).click();
    await expect(dialog).toHaveCount(0);
    await expect.poll(() => f.run(f.second, 'branch', '--show-current')).toBe('remembered-flow');
    expect(await f.run(f.second, 'rev-parse', 'HEAD')).toBe(f.head);
    expect(await f.run(f.second, 'show', ':value.txt')).toBe('saved local changes');
    expect(await readFile(join(f.second, 'draft.txt'), 'utf8')).toBe('untracked draft\n');
    expect(
      await f.run(f.second, 'for-each-ref', '--format=%(refname)', 'refs/git-workbench/recovery'),
    ).toMatch(/^refs\/git-workbench\/recovery\//u);
    expect(await f.run(f.first, 'branch', '--show-current')).toBe('main');
    expect(await f.run(f.first, 'branch', '--list', 'canceled-name')).toBe('');

    // Another checkout surface consumes the same local-change preference.
    // Git finishes before the background reference refresh re-enables branch actions.
    await expect(page.getByRole('button', { name: 'Branch', exact: true })).toBeEnabled();
    await page
      .getByRole('tree', { name: 'References', exact: true })
      .getByRole('treeitem')
      .filter({ has: page.locator('.tree-label', { hasText: /^other$/u }) })
      .dblclick();
    await expect(
      page.getByTestId('reference-dialog').getByRole('radio', { name: 'Stash and reapply', exact: true }),
    ).toBeChecked();
    await page.keyboard.press('Escape');

    const workspace = await page.evaluate(async () => {
      const current = await window.desktop!.workspace.list();
      if (!current.ok) throw new Error(current.error.message);
      const created = await window.desktop!.workspace.edit({
        kind: 'create',
        revision: current.value.revision,
        name: 'Other workspace',
      });
      if (!created.ok) throw new Error(created.error.message);
      const entry = created.value.entries.find((item) => item.name === 'Other workspace');
      if (!entry) throw new Error('Missing created workspace');
      return entry.id;
    });
    const nextWindow = f.app.waitForWindow();
    expect(
      await page.evaluate((id) => window.desktop!.workspace.open({ id, newWindow: true }), workspace),
    ).toMatchObject({ ok: true });
    const other = await nextWindow;
    await expect(other.locator('.app')).toHaveAttribute('data-desktop-status', 'connected');
    await f.open(other, f.first);
    const otherDialog = await newBranch(other);
    await expect(
      otherDialog.getByRole('checkbox', { name: 'Check out after creating', exact: true }),
    ).toBeChecked();
    await expect(otherDialog.getByRole('radio', { name: 'Stash and reapply', exact: true })).toBeChecked();
    await page.bringToFront();
    dialog = await newBranch(page);
    await other.bringToFront();
    await otherDialog.getByRole('radio', { name: "Don't change", exact: true }).check();
    await expect(dialog.getByRole('radio', { name: "Don't change", exact: true })).toBeChecked();
    await page.bringToFront();
    await dialog.getByRole('radio', { name: 'Stash and reapply', exact: true }).check();
    await expect(otherDialog.getByRole('radio', { name: 'Stash and reapply', exact: true })).toBeChecked();
    await other.close();
    await page.keyboard.press('Escape');

    ({ page } = await f.restart());
    await f.open(page, f.second);
    dialog = await newBranch(page);
    await expect(checkout()).toBeChecked();
    await expect(dialog.getByRole('radio', { name: 'Stash and reapply', exact: true })).toBeChecked();
    await expect(dialog.getByTestId('reference-name')).toHaveValue('');
  } finally {
    await f.close();
  }
});

test('network and history choices are remembered globally while Reset always reopens Mixed', async () => {
  const f = await preferenceFixture();
  const { page } = f;
  const dialog = page.getByTestId('reference-dialog');
  const cancel = () => dialog.getByRole('button', { name: 'Cancel', exact: true }).click();
  try {
    await page.getByTestId('toolbar-fetch').click();
    await dialog.getByRole('checkbox', { name: 'Fetch all remotes', exact: true }).check();
    await dialog.locator('summary', { hasText: 'Options' }).click();
    await dialog.getByRole('checkbox', { name: 'Remove remote branches that no longer exist' }).uncheck();
    await dialog.getByRole('checkbox', { name: 'Fetch tags', exact: true }).uncheck();
    await cancel();
    await page.getByTestId('toolbar-pull').click();
    await dialog.getByRole('checkbox', { name: 'Rebase instead of merge', exact: true }).check();
    await dialog.getByRole('checkbox', { name: 'Stash and reapply local changes', exact: true }).check();
    await dialog.locator('summary', { hasText: 'Options' }).click();
    await dialog.getByRole('checkbox', { name: 'Fast-forward only', exact: true }).check();
    await cancel();
    await historyAction(page, f.head, 'Cherry-pick Commit…');
    await dialog.getByRole('checkbox', { name: 'Commit the changes', exact: true }).uncheck();
    await dialog.getByRole('checkbox', { name: 'Append origin to the commit message', exact: true }).check();
    await dialog.getByRole('checkbox', { name: 'Stash and reapply local changes', exact: true }).check();
    await cancel();

    await f.open(page, f.second);
    await page.getByTestId('toolbar-fetch').click();
    await expect(dialog.getByRole('checkbox', { name: 'Fetch all remotes', exact: true })).toBeChecked();
    await dialog.locator('summary', { hasText: 'Options' }).click();
    await expect(
      dialog.getByRole('checkbox', { name: 'Remove remote branches that no longer exist' }),
    ).not.toBeChecked();
    await expect(dialog.getByRole('checkbox', { name: 'Fetch tags', exact: true })).not.toBeChecked();
    await cancel();
    await page.getByTestId('toolbar-pull').click();
    await expect(dialog.getByRole('checkbox', { name: 'Rebase instead of merge' })).toBeChecked();
    await expect(dialog.getByRole('checkbox', { name: 'Rebase instead of merge' })).toBeDisabled();
    await expect(dialog.getByRole('checkbox', { name: 'Stash and reapply local changes' })).toBeChecked();
    await dialog.locator('summary', { hasText: 'Options' }).click();
    await expect(dialog.getByRole('checkbox', { name: 'Fast-forward only' })).toBeChecked();
    await dialog.getByRole('checkbox', { name: 'Fast-forward only' }).uncheck();
    await dialog.getByRole('checkbox', { name: 'Rebase instead of merge' }).uncheck();
    await cancel();
    await page.getByTestId('toolbar-pull').click();
    await expect(dialog.getByRole('checkbox', { name: 'Rebase instead of merge' })).not.toBeChecked();
    await expect(dialog.getByRole('checkbox', { name: 'Rebase instead of merge' })).toBeEnabled();
    await cancel();

    await historyAction(page, f.head, 'Cherry-pick Commit…');
    await expect(dialog.getByRole('checkbox', { name: 'Commit the changes', exact: true })).not.toBeChecked();
    await expect(
      dialog.getByRole('checkbox', { name: 'Append origin to the commit message', exact: true }),
    ).toBeChecked();
    await expect(dialog.getByRole('checkbox', { name: 'Stash and reapply local changes' })).toBeChecked();
    await cancel();

    const openReset = () => historyAction(page, f.base, "Reset 'main' to Here…");
    const mode = dialog.getByLabel('Reset mode:');
    const confirmation = dialog.getByRole('checkbox', {
      name: 'Confirm saving a Recovery copy before discarding tracked changes',
      exact: true,
    });
    await openReset();
    await expect(mode).toHaveValue('mixed');
    await expect(dialog.getByTestId('reference-dialog-submit')).toBeEnabled();
    await page.screenshot({ path: test.info().outputPath('reset-default-mixed.png') });
    await mode.selectOption('hard');
    await confirmation.check();
    await cancel();
    await openReset();
    await expect(mode).toHaveValue('mixed');
    await expect(confirmation).toHaveCount(0);
    await mode.selectOption('hard');
    await expect(confirmation).not.toBeChecked();
    await expect(dialog.getByTestId('reference-dialog-submit')).toBeDisabled();
    await mode.selectOption('soft');
    await cancel();
    await openReset();
    await expect(mode).toHaveValue('mixed');
    await cancel();
    for (const repo of [f.first, f.second]) {
      expect(await f.run(repo, 'rev-parse', 'HEAD')).toBe(f.head);
      expect(await f.run(repo, 'show', ':value.txt')).toBe('saved local changes');
      expect(await readFile(join(repo, 'draft.txt'), 'utf8')).toBe('untracked draft\n');
    }
  } finally {
    await f.close();
  }
});

test('malformed request preferences fall back without selecting an unsupported action', async () => {
  const f = await preferenceFixture();
  try {
    await f.page.evaluate(() => {
      localStorage.setItem('git-workbench.request.branch.checkout', '{broken');
      localStorage.setItem(
        'git-workbench.request.checkout.localChanges',
        JSON.stringify({ version: 1, value: 'unsupported' }),
      );
    });
    const dialog = await newBranch(f.page);
    const checkout = dialog.getByRole('checkbox', { name: 'Check out after creating', exact: true });
    await expect(checkout).not.toBeChecked();
    await checkout.check();
    await expect(dialog.getByRole('radio', { name: "Don't change", exact: true })).toBeChecked();
    await expect(dialog.getByRole('radio', { name: 'Discard', exact: true })).not.toBeChecked();
    expect(await f.run(f.first, 'rev-parse', 'HEAD')).toBe(f.head);
  } finally {
    await f.close();
  }
});

test('switching another window to single-branch push cannot submit hidden branch targets', async () => {
  const f = await preferenceFixture();
  const { page } = f;
  try {
    await page.getByTestId('toolbar-push').click();
    const dialog = page.getByTestId('reference-dialog');
    await dialog.getByRole('button', { name: 'Choose multiple branches…', exact: true }).click();
    await expect(dialog.getByRole('checkbox', { name: 'Push main', exact: true })).toBeChecked();
    await dialog.getByRole('checkbox', { name: 'Push other', exact: true }).check();
    await expect(dialog.getByRole('heading', { name: 'Push 2 Branches', exact: true })).toBeVisible();

    const workspace = await page.evaluate(async () => {
      const current = await window.desktop!.workspace.list();
      if (!current.ok) throw new Error(current.error.message);
      const created = await window.desktop!.workspace.edit({
        kind: 'create',
        revision: current.value.revision,
        name: 'Push preference workspace',
      });
      if (!created.ok) throw new Error(created.error.message);
      const entry = created.value.entries.find((item) => item.name === 'Push preference workspace');
      if (!entry) throw new Error('Missing created workspace');
      return entry.id;
    });
    const nextWindow = f.app.waitForWindow();
    expect(
      await page.evaluate((id) => window.desktop!.workspace.open({ id, newWindow: true }), workspace),
    ).toMatchObject({ ok: true });
    const other = await nextWindow;
    await expect(other.locator('.app')).toHaveAttribute('data-desktop-status', 'connected');
    await f.open(other, f.second);
    await other.getByTestId('toolbar-push').click();
    const otherDialog = other.getByTestId('reference-dialog');
    await otherDialog.getByRole('button', { name: 'Push one branch', exact: true }).click();
    await expect(dialog.getByRole('heading', { name: 'Push', exact: true })).toBeVisible();
    await expect(dialog.getByRole('combobox', { name: 'Branch to push', exact: true })).toHaveValue(
      'refs/heads/main',
    );
    await expect(dialog.getByRole('checkbox', { name: 'Push other', exact: true })).toHaveCount(0);
    await other.close();
    await page.bringToFront();
    await dialog.getByLabel('Destination branch for main', { exact: true }).fill('visible-choice');
    await dialog.getByTestId('reference-dialog-submit').click();
    await expect(dialog).toHaveCount(0);
    await expect
      .poll(() => f.run(f.bare, 'for-each-ref', '--format=%(refname:short)', 'refs/heads'))
      .toBe('main\nvisible-choice');
    expect(await f.run(f.bare, 'rev-parse', 'refs/heads/visible-choice')).toBe(f.head);
    expect(await f.run(f.first, 'show', ':value.txt')).toBe('saved local changes');
  } finally {
    await f.close();
  }
});

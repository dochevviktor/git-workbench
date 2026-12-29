// The windows of the shell as a whole: the title bar that follows the window, a launch on a running
// profile, inspector windows with their rights and their limit, a second workspace window, and what
// closing and quitting take with them. The Electron suite has no file of this name; single steps of
// it are in window-lifecycle, file-history and p12-productivity.
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import type { Page } from '@playwright/test';
import { GitRunner } from '../../helpers/git';
import { expect, launchSecondInstance, test } from '../support';
import { openTrustedFixture } from '../trusted-fixture';
import { start } from './fixture';

async function repositories(...names: string[]) {
  const root = await mkdtemp(join(tmpdir(), 'workbench-windows-e2e-'));
  const git = new GitRunner();
  for (const name of names) {
    const cwd = join(root, name);
    await mkdir(cwd);
    await git.run(['init', '-q', '-b', 'main'], { cwd });
    await git.run(['config', 'user.name', 'Windows'], { cwd });
    await git.run(['config', 'user.email', 'windows@example.test'], { cwd });
    await writeFile(join(cwd, 'value.txt'), `${name}\n`);
    await git.run(['add', '.'], { cwd });
    await git.run(['commit', '-qm', `Commit of ${name}`], { cwd });
  }
  const head = async (name: string) =>
    (await git.run(['rev-parse', 'HEAD'], { cwd: join(root, name) })).stdout.trim();
  return { root, profile: join(root, 'profile'), head };
}

const connected = (page: Page) =>
  expect(page.locator('.app')).toHaveAttribute('data-desktop-status', 'connected');

test('the maximize control follows the window, and a second launch hands over its repository alone', async () => {
  const f = await repositories('launched', 'forwarded');
  try {
    const { app, page } = await start(f.profile, {}, { args: ['--', join(f.root, 'launched')] });
    await expect(page.getByRole('tab', { name: /^launched, /u })).toBeVisible();
    const maximized = () =>
      page.evaluate(async () => {
        const state = await window.desktop!.window.getState();
        return state.ok ? state.value.maximized : state.error.message;
      });
    expect(await maximized()).toBe(false);
    await page.getByRole('button', { name: 'Maximize', exact: true }).click();
    await expect(page.getByRole('button', { name: 'Restore', exact: true })).toBeVisible();
    expect(await maximized()).toBe(true);
    await page.getByRole('button', { name: 'Restore', exact: true }).click();
    await expect(page.getByRole('button', { name: 'Maximize', exact: true })).toBeVisible();
    expect(await maximized()).toBe(false);

    await page.evaluate(() => {
      const activated: string[] = [];
      Object.assign(window, { activated });
      window.desktop!.repository.onActivated((repository) => activated.push(repository.path));
    });
    // The path counts from the directory of that launch; the rest of its arguments names nothing.
    const second = launchSecondInstance({
      profile: f.profile,
      args: ['forwarded', 'https://example.invalid/x', '--unknown'],
      cwd: f.root,
    });
    expect(await second.exited, second.output()).toBe(0);
    await expect(page.getByRole('tab', { name: /^forwarded, /u })).toHaveAttribute('aria-selected', 'true');
    expect(await page.evaluate(() => (window as unknown as { activated: string[] }).activated)).toEqual([
      join(f.root, 'forwarded'),
    ]);
    await expect(page.getByRole('tablist', { name: 'Repository tabs' }).getByRole('tab')).toHaveCount(2);
    expect(await app.desktop.windows()).toHaveLength(1);
    expect(await app.desktop.opened()).toEqual([]);
    await app.close();
  } finally {
    await rm(f.root, { recursive: true, force: true });
  }
});

test('inspectors belong to the window that opened them, and other workspaces live on without it', async () => {
  const f = await repositories('project');
  try {
    const commitId = await f.head('project');
    const { app, page } = await start(f.profile);
    const opened = await page.evaluate(openTrustedFixture, join(f.root, 'project'));
    if (!opened.ok) throw new Error(opened.error.message);
    await page.reload();
    await expect(page.locator('.history-full-hash')).toHaveText(commitId);
    const { id } = opened.value;

    // A blame window has its own context, and none of the rights of a workspace window.
    const waiting = app.waitForWindow();
    expect(
      await page.evaluate((request) => window.desktop!.repository.openBlame(request), {
        id,
        commitId,
        path: 'value.txt',
        theme: 'dark' as const,
      }),
    ).toMatchObject({ ok: true });
    const blame = await waiting;
    await expect(blame.locator('html')).toHaveAttribute('data-theme', 'dark');
    const answers = await blame.evaluate(async () => {
      const { repository, workspace } = window.desktop!;
      return {
        own: await repository.getBlameContext(),
        other: await repository.getFileHistoryContext(),
        workspace: await workspace.open({ id: 'default', newWindow: true }),
      };
    });
    expect(answers).toMatchObject({
      own: { ok: true, value: { repositoryId: id, commitId, path: 'value.txt' } },
      other: { ok: false, error: { code: 'FORBIDDEN' } },
      workspace: { ok: false, error: { code: 'FORBIDDEN' } },
    });

    // Eight for one window, of whatever kind.
    const more = await page.evaluate(
      async (request) => {
        const { repository } = window.desktop!;
        const results = [];
        for (let index = 0; index < 8; index++)
          results.push(await repository.openFileHistory({ ...request, path: `file-${index}.txt` }));
        results.push(
          await repository.openCommitDetails({
            id: request.id,
            commitId: request.commitId,
            tab: 'commit',
            theme: request.theme,
          }),
        );
        return results;
      },
      { id, commitId, theme: 'light' as const },
    );
    expect(more.map((result) => (result.ok ? 'opened' : result.error.message))).toEqual([
      ...Array.from({ length: 7 }, () => 'opened'),
      'Close an inspection window before opening another one.',
      'Close a commit details window before opening another one.',
    ]);
    await expect.poll(() => app.windows().length).toBe(9);
    expect(await app.desktop.windows()).toHaveLength(9);

    // Another workspace gets a window of its own; one that does not exist gets none.
    const created = await page.evaluate(async () => {
      const { workspace } = window.desktop!;
      const known = await workspace.list();
      if (!known.ok) throw new Error(known.error.message);
      const edited = await workspace.edit({ kind: 'create', revision: known.value.revision, name: 'Second' });
      if (!edited.ok) throw new Error(edited.error.message);
      return edited.value.entries.find((entry) => entry.name === 'Second')!.id;
    });
    const opening = app.waitForWindow();
    const main = async () => (await app.desktop.windows()).filter(({ kind }) => kind === 'main');
    expect(
      await page.evaluate(
        (workspace) => window.desktop!.workspace.open({ id: workspace, newWindow: true }),
        created,
      ),
    ).toMatchObject({ ok: true });
    await expect
      .poll(async () => (await main()).map(({ workspaceId }) => workspaceId))
      .toEqual(['default', created]);
    expect(
      await page.evaluate(() =>
        window.desktop!.workspace.open({ id: '9b2e4d6f-1a3c-4e5f-8a7b-0c1d2e3f4a5b', newWindow: true }),
      ),
    ).toMatchObject({ ok: false, error: { message: 'That workspace no longer exists.' } });
    // The workspace a window already shows stays in it.
    expect(
      await page.evaluate(() => window.desktop!.workspace.open({ id: 'default', newWindow: false })),
    ).toMatchObject({ ok: true });
    expect(await main()).toHaveLength(2);
    const label = (await main())[1]!.label;
    const other = await opening;
    expect(await app.labelOf(other)).toBe(label);
    await connected(other);

    // Its own Close control takes the first window and its eight inspectors, and nothing else.
    await page.getByRole('button', { name: 'Close', exact: true }).click();
    await expect
      .poll(async () => (await app.desktop.windows()).map((window) => window.label))
      .toEqual([label]);
    expect(blame.isClosed()).toBe(true);
    await connected(other);

    await other.evaluate(() => void window.desktop!.window.command({ action: 'quit' }));
    expect(await app.tauri.waitForExit()).toBe(0);
    expect(app.tauri.output().filter((line) => /panicked|CRITICAL/u.test(line))).toEqual([]);
  } finally {
    await rm(f.root, { recursive: true, force: true });
  }
});

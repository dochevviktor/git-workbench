import { openTrustedFixture } from './trusted-fixture';
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { expect, test } from './support';
import type { Application } from './support';
import { GitRunner } from '../helpers/git';
import { start } from './fixture';

const author = ['-c', 'user.name=F21 Author', '-c', 'user.email=f21@example.test'];

async function commit(git: GitRunner, cwd: string, subject: string): Promise<string> {
  await git.run(['add', '-A', '--'], { cwd });
  await git.run([...author, 'commit', '--quiet', '-m', subject], { cwd });
  return (await git.run(['rev-parse', 'HEAD'], { cwd })).stdout.trim();
}

test('F21 opens rename-aware file history and blame inspectors without changing Git state', async () => {
  const root = await mkdtemp(join(tmpdir(), 'git-workbench-f21-e2e-'));
  const repositoryPath = join(root, 'repository');
  const profile = join(root, 'profile');
  await mkdir(repositoryPath);
  const git = new GitRunner();
  let application: Application | undefined;
  try {
    await git.run(['init', '-q'], { cwd: repositoryPath });
    await git.run(['config', 'user.name', 'F21 Author'], { cwd: repositoryPath });
    await git.run(['config', 'user.email', 'f21@example.test'], { cwd: repositoryPath });
    await writeFile(join(repositoryPath, 'old.txt'), 'Alpha\nBeta\n', 'utf8');
    await commit(git, repositoryPath, 'Create original filename');
    await writeFile(join(repositoryPath, 'old.txt'), 'Alpha\nBeta revised\n', 'utf8');
    await commit(git, repositoryPath, 'Edit before rename');
    await git.run(['mv', '--', 'old.txt', 'renamed café.txt'], { cwd: repositoryPath });
    await commit(git, repositoryPath, 'Rename synthetic notes');
    await writeFile(join(repositoryPath, 'renamed café.txt'), 'Alpha\nBeta revised\nGamma\n', 'utf8');
    const head = await commit(git, repositoryPath, 'Edit after rename');

    const launched = await start(profile);
    application = launched.app;
    const page = launched.page;
    const opened = await page.evaluate(openTrustedFixture, repositoryPath);
    expect(opened).toMatchObject({ ok: true });
    if (!opened.ok) throw new Error(opened.error.message);

    const fileHistoryWindow = application.waitForWindow();
    const openedHistory = await page.evaluate(
      async ({ id, commitId }) =>
        window.desktop!.repository.openFileHistory({
          id,
          commitId,
          path: 'renamed café.txt',
          theme: 'light',
        }),
      { id: opened.value.id, commitId: head },
    );
    expect(openedHistory).toMatchObject({ ok: true });
    const historyPage = await fileHistoryWindow;
    await expect(historyPage.getByTestId('file-history-inspector')).toBeVisible();
    await expect(historyPage.getByTestId('file-history-revision')).toHaveCount(4);
    await expect(historyPage.getByTestId('diff-content')).toContainText('Gamma');
    await historyPage.screenshot({ path: test.info().outputPath('f21-file-history.png') });

    const blameWindow = application.waitForWindow();
    await historyPage.getByRole('button', { name: 'Blame / Timeline', exact: true }).click();
    const blamePage = await blameWindow;
    await expect(blamePage.getByTestId('blame-inspector')).toBeVisible();
    await expect(blamePage.getByTestId('blame-line')).toHaveCount(3);
    await blamePage.getByRole('combobox', { name: 'Blame revision' }).selectOption('2');
    await expect(blamePage.getByRole('button', { name: 'Back', exact: true })).toBeEnabled();
    await expect(blamePage.getByTestId('blame-line')).toHaveCount(2);
    await expect(blamePage.getByTestId('blame-line').last()).toContainText('Beta revised');
    await blamePage.screenshot({ path: test.info().outputPath('f21-blame.png') });

    const commitWindow = application.waitForWindow();
    await expect(blamePage.getByTestId('blame-deleted-line')).toContainText('Beta');
    await blamePage
      .getByRole('button', { name: /[0-9a-f]{7} · Edit before rename/u })
      .first()
      .click();
    const commitPage = await commitWindow;
    await expect(commitPage.getByTestId('commit-inspector')).toBeVisible();
    await commitPage.getByRole('tab', { name: 'Commit', exact: true }).click();
    await expect(commitPage.getByRole('heading', { name: 'Edit before rename', exact: true })).toBeVisible();

    await commitPage.close();
    await blamePage.close();
    await historyPage.close();
    expect((await git.run(['rev-parse', 'HEAD'], { cwd: repositoryPath })).stdout.trim()).toBe(head);
    expect((await git.run(['status', '--porcelain'], { cwd: repositoryPath })).stdout).toBe('');
    expect(await readFile(join(repositoryPath, 'renamed café.txt'), 'utf8')).toBe(
      'Alpha\nBeta revised\nGamma\n',
    );
  } finally {
    await application?.close().catch(() => undefined);
    await rm(root, { recursive: true, force: true });
  }
});

test('a long blame shows every line although it draws only the visible ones', async () => {
  const root = await mkdtemp(join(tmpdir(), 'git-workbench-long-blame-e2e-'));
  const repositoryPath = join(root, 'repository');
  await mkdir(repositoryPath);
  const git = new GitRunner();
  let application: Application | undefined;
  try {
    await git.run(['init', '-q'], { cwd: repositoryPath });
    const lines = Array.from({ length: 12_000 }, (_, index) => `line ${index + 1}`);
    await writeFile(join(repositoryPath, 'long.txt'), `${lines.join('\n')}\n`, 'utf8');
    await commit(git, repositoryPath, 'Many lines');
    lines[5_999] = 'the edited line';
    await writeFile(join(repositoryPath, 'long.txt'), `${lines.join('\n')}\n`, 'utf8');
    const head = await commit(git, repositoryPath, 'Edit one of them');

    const launched = await start(join(root, 'profile'));
    application = launched.app;
    const opened = await launched.page.evaluate(openTrustedFixture, repositoryPath);
    if (!opened.ok) throw new Error(opened.error.message);
    const blameWindow = application.waitForWindow();
    await launched.page.evaluate(
      async ({ id, commitId }) =>
        window.desktop!.repository.openBlame({ id, commitId, path: 'long.txt', theme: 'light' }),
      { id: opened.value.id, commitId: head },
    );
    const page = await blameWindow;
    const drawn = page.getByTestId('blame-line');
    await expect(drawn.first()).toContainText('line 1');
    // The removed line is one more, and there is a border below each of the four groups.
    const height = 12_001 * 20 + 4;
    await expect
      .poll(() => page.evaluate(() => document.querySelector('.blame-document')!.clientHeight))
      .toBe(height);
    const scrollTo = (top: number) =>
      page.evaluate((value) => {
        document.querySelector('.blame-content')!.scrollTop = value;
      }, top);

    await scrollTo(6_000 * 20 - 100);
    const edited = drawn.filter({ hasText: 'the edited line' });
    await expect(edited).toBeInViewport();
    await expect(page.getByTestId('blame-deleted-line')).toContainText('line 6000');
    await expect(page.getByRole('button', { name: /Edit one of them/u }).first()).toBeVisible();
    await page.screenshot({ path: test.info().outputPath('long-blame.png') });

    await scrollTo(height);
    await expect(drawn.last()).toContainText('line 12000');
    await expect(drawn.last()).toBeInViewport();
    expect(await drawn.count()).toBeLessThan(400);
  } finally {
    await application?.close().catch(() => undefined);
    await rm(root, { recursive: true, force: true });
  }
});

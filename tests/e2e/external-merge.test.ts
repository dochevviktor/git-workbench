// A merge tool that stays open while the repository changes. tests/e2e/external-tools.test.ts covers
// the tool that saves and ends at once.
import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { GitRunner } from '../helpers/git';
import { expect, test } from './support';
import type { Application } from './support';
import { openTrustedFixture } from './trusted-fixture';
import { start } from './fixture';

/** Saves its merge, says so in a file, and stays open until the test creates the other file. */
const TOOL = `const fs = require('node:fs');
const [merged, saved, close] = process.argv.slice(1);
fs.writeFileSync(merged, 'reviewed\\n');
fs.writeFileSync(saved, '');
setInterval(() => { if (fs.existsSync(close)) process.exit(0); }, 50);`;

test('a merge saved in a tool survives a closed dialog and a conflict that changed meanwhile', async () => {
  const root = await mkdtemp(join(tmpdir(), 'workbench-merge-e2e-'));
  const cwd = join(root, 'repository');
  const [saved, close] = [join(root, 'saved'), join(root, 'close')];
  let app: Application | undefined;
  try {
    await mkdir(cwd);
    const git = new GitRunner();
    const run = async (...args: string[]) => (await git.run(args, { cwd })).stdout.trim();
    const write = async (content: string) => {
      for (const name of ['value.txt', 'other.txt']) await writeFile(join(cwd, name), content);
    };
    await run('init', '-q', '-b', 'main');
    await run('config', 'user.name', 'Merge UI');
    await run('config', 'user.email', 'merge@example.test');
    await run('config', 'commit.gpgsign', 'false');
    await write('base\n');
    await run('add', '.');
    await run('commit', '-qm', 'Base');
    await run('checkout', '-qb', 'side');
    await write('side\n');
    await run('commit', '-qam', 'Side');
    await run('checkout', '-q', 'main');
    await write('main\n');
    await run('commit', '-qam', 'Main');
    await expect(run('merge', 'side')).rejects.toThrow();

    const started = await start(join(root, 'profile'));
    app = started.app;
    const { page } = started;
    const errors: string[] = [];
    page.on('pageerror', (error) => errors.push(error.message));
    const definition = {
      name: 'Slow Merger',
      kind: 'merge' as const,
      executable: process.execPath,
      args: ['-e', TOOL, '$MERGED', saved, close],
    };
    const stored = await page.evaluate(
      (value) => window.desktop!.externalTools.save({ definition: value }),
      definition,
    );
    expect(stored.ok).toBe(true);
    expect((await page.evaluate(openTrustedFixture, cwd)).ok).toBe(true);
    await page.reload();
    // The note about the stopped merge moves the sidebar down once, when it appears.
    await expect(page.getByTestId('recovery-panel')).toBeVisible();
    await page.getByRole('button', { name: /^Local Changes/u }).click();
    await page
      .getByTestId('working-changes-unstaged')
      .getByTestId('working-change')
      .filter({ hasText: 'value.txt' })
      .click();
    await page.getByTestId('open-conflict-resolver').click();
    const resolver = page.getByTestId('conflict-resolver');
    const result = resolver.getByTestId('conflict-result');
    const tool = page.getByRole('dialog', { name: 'Slow Merger', exact: true });
    const offer = resolver.getByRole('button', { name: 'Review merge from Slow Merger', exact: true });
    const exists = (path: string) =>
      readFile(path).then(
        () => true,
        () => false,
      );
    const open = async () => {
      await resolver.getByRole('button', { name: 'Merge in Slow Merger…', exact: true }).click();
      await tool.getByRole('button', { name: 'Launch Tool' }).click();
      await expect.poll(() => exists(saved)).toBe(true);
    };

    // The dialog is closed while the tool is open, and the other file is resolved. The merge is
    // offered once the tool has closed, and fits the conflict as it is now.
    await open();
    await tool.getByRole('button', { name: 'Close (continues in Activity)', exact: true }).click();
    await expect(tool).toHaveCount(0);
    await expect(offer).toHaveCount(0);
    await run('add', 'other.txt');
    await writeFile(close, '');
    await offer.click();
    await expect(result).toHaveValue('reviewed\n');
    await expect(resolver.getByRole('alert')).toHaveCount(0);

    // The file itself is edited while the tool is open. The merge is not lost, and nobody stages it
    // without having been told.
    await rm(saved);
    await rm(close);
    await resolver.getByRole('button', { name: 'Refresh file', exact: true }).click();
    await expect(result).toHaveValue(/<<<<<<</u);
    await open();
    await writeFile(join(cwd, 'value.txt'), 'edited elsewhere\n');
    await writeFile(close, '');
    await expect(tool.getByRole('status')).toContainText('The conflict changed while the tool was open.');
    await expect(tool.getByRole('status')).toContainText('git-workbench-tool-files-');
    await tool.getByRole('button', { name: 'Review Merge Output', exact: true }).click();
    await expect(result).toHaveValue('reviewed\n');
    await expect(resolver.getByRole('alert')).toContainText('changed after the tool was started');
    await page.screenshot({ path: test.info().outputPath('merge-of-changed-conflict.png') });
    expect(await readFile(join(cwd, 'value.txt'), 'utf8')).toBe('edited elsewhere\n');
    await resolver.getByRole('button', { name: 'Resolve and Stage', exact: true }).click();
    await expect.poll(() => run('ls-files', '-u')).toBe('');
    expect(await readFile(join(cwd, 'value.txt'), 'utf8')).toBe('reviewed\n');
    expect(errors).toEqual([]);
  } finally {
    await app?.close();
    await rm(root, { recursive: true, force: true });
  }
});

test('a merge tool saves text that is not UTF-8 in the working file, to be checked and staged', async () => {
  const root = await mkdtemp(join(tmpdir(), 'workbench-merge-e2e-'));
  const cwd = join(root, 'repository');
  const file = join(cwd, 'value.txt');
  let app: Application | undefined;
  try {
    await mkdir(cwd);
    const git = new GitRunner();
    const run = async (...args: string[]) => (await git.run(args, { cwd })).stdout.trim();
    const commit = async (content: string, message: string) => {
      await writeFile(file, content, 'latin1');
      await run('add', '.');
      await run('commit', '-qm', message);
    };
    await run('init', '-q', '-b', 'main');
    await run('config', 'user.name', 'Merge UI');
    await run('config', 'user.email', 'merge@example.test');
    await run('config', 'commit.gpgsign', 'false');
    await commit('café\n', 'Base');
    await run('checkout', '-qb', 'side');
    await commit('thé\n', 'Side');
    await run('checkout', '-q', 'main');
    await commit('été\n', 'Main');
    await expect(run('merge', 'side')).rejects.toThrow();

    const started = await start(join(root, 'profile'));
    app = started.app;
    const { page } = started;
    const definition = {
      name: 'Byte Merger',
      kind: 'merge' as const,
      executable: process.execPath,
      args: [
        '-e',
        'const fs = require("node:fs"); const [a, b, to] = process.argv.slice(1); fs.writeFileSync(to, Buffer.concat([a, b].map((path) => fs.readFileSync(path))));',
        '$LOCAL',
        '$REMOTE',
        '$MERGED',
      ],
    };
    const stored = await page.evaluate(
      (value) => window.desktop!.externalTools.save({ definition: value }),
      definition,
    );
    expect(stored.ok).toBe(true);
    expect((await page.evaluate(openTrustedFixture, cwd)).ok).toBe(true);
    await page.reload();
    await expect(page.getByTestId('recovery-panel')).toBeVisible();
    await page.getByRole('button', { name: /^Local Changes/u }).click();
    await page.getByTestId('working-changes-unstaged').getByTestId('working-change').click();
    await page.getByTestId('open-conflict-resolver').click();
    const resolver = page.getByTestId('conflict-resolver');
    await expect(resolver).toContainText('Text that is not UTF-8 · 4 bytes');

    await resolver.getByRole('button', { name: 'Merge in Byte Merger…', exact: true }).click();
    const tool = page.getByRole('dialog', { name: 'Byte Merger', exact: true });
    await expect(tool).toContainText('the tool saves its merge in the working file');
    await tool.getByRole('button', { name: 'Launch Tool' }).click();
    await expect(tool.getByRole('status')).toContainText('The merge was saved in the working file.');
    await page.screenshot({ path: test.info().outputPath('merge-in-place.png') });
    await tool.getByRole('button', { name: 'Close', exact: true }).click();
    expect(await run('ls-files', '-u')).not.toBe('');

    await resolver.getByRole('button', { name: 'Use working file', exact: true }).click();
    await resolver.getByRole('button', { name: 'Resolve and Stage', exact: true }).click();
    await expect.poll(() => run('ls-files', '-u')).toBe('');
    expect(await readFile(file, 'latin1')).toBe('été\nthé\n');
  } finally {
    await app?.close();
    await rm(root, { recursive: true, force: true });
  }
});

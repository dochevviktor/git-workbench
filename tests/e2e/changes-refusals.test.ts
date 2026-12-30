// What Local Changes cannot do with a file is said at once; what it can do has room for many files.
import { mkdir, readFile, rm, symlink, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { expect, test } from './support';
import { auditFixture } from './fixture';
import { openTrustedFixture } from './trusted-fixture';

const openChanges = async (f: Awaited<ReturnType<typeof auditFixture>>) => {
  await f.open();
  await f.page.keyboard.press('ControlOrMeta+1');
  return f.page.getByTestId('working-changes-unstaged').getByTestId('working-change');
};

test('a file whose type changed is only staged or discarded as a whole', async () => {
  test.skip(process.platform === 'win32', 'needs symbolic links');
  const f = await auditFixture();
  try {
    await rm(join(f.repo, 'value.ts'));
    await symlink('elsewhere', join(f.repo, 'value.ts'));
    await (await openChanges(f)).click();
    const diff = f.page.getByTestId('diff-content');
    await expect(diff).toContainText('elsewhere');
    // The header of the second of the two patches is no content.
    await expect(diff).not.toContainText('/dev/null');
    for (const action of ['stage', 'discard']) {
      const button = f.page.getByTestId(`diff-hunk-${action}`).first();
      await expect(button).toBeDisabled();
      await expect(button).toHaveAttribute('title', 'The type of the file changed. Use the whole file.');
    }
  } finally {
    await f.close();
  }
});

test('more than a hundred files are discarded together, after all of them were named', async () => {
  const f = await auditFixture();
  try {
    const names = Array.from({ length: 120 }, (_, index) => `file-${String(index).padStart(3, '0')}.txt`);
    for (const name of names) await writeFile(join(f.repo, name), 'base\n');
    await f.run('add', '--all');
    await f.run('commit', '--quiet', '--amend', '--no-edit');
    for (const name of names) await writeFile(join(f.repo, name), 'edited\n');
    expect((await f.page.evaluate(openTrustedFixture, f.repo)).ok).toBe(true);
    await f.page.reload();
    await f.page.getByRole('button', { name: /^Local Changes/u }).click();
    const rows = f.page.getByTestId('working-changes-unstaged').getByTestId('working-change');
    await rows.first().click();
    await f.page.keyboard.press('ControlOrMeta+a');
    await rows.first().click({ button: 'right' });
    await f.page.getByRole('menuitem', { name: 'Discard Changes…', exact: true }).click();
    const discard = f.page.getByRole('dialog', { name: 'Discard changes', exact: true });
    await expect(discard).toContainText('the unstaged changes in 120 selected files');
    await expect(discard).toContainText('20 more files, whose changes are not shown here');
    await discard.getByRole('button', { name: 'Discard', exact: true }).click();
    await expect(discard).toHaveCount(0);
    expect(await f.run('status', '--porcelain')).toBe('');
    expect(await readFile(join(f.repo, 'file-119.txt'), 'utf8')).toBe('base\n');
  } finally {
    await f.close();
  }
});

test('a conflict that cannot be resolved here says why and offers nothing', async () => {
  const f = await auditFixture();
  try {
    await f.run('checkout', '--quiet', '-b', 'feature', 'HEAD~1');
    await writeFile(join(f.repo, 'value.ts'), 'export const value = 3;\n');
    await f.run('commit', '--quiet', '-am', 'Feature revision');
    await f.run('checkout', '--quiet', 'main');
    await f.git.run(['merge', 'feature'], { cwd: f.repo }).catch(() => undefined);
    await rm(join(f.repo, 'value.ts'));
    await mkdir(join(f.repo, 'value.ts'));
    await writeFile(join(f.repo, 'value.ts', 'kept.txt'), 'work\n');
    const rows = await openChanges(f);
    await rows.filter({ hasText: 'value.ts' }).first().click();
    const reason = 'A directory occupies this path. Move its contents before resolving this entry.';
    const preview = f.page.getByTestId('conflict-preview');
    await expect(preview.getByTestId('conflict-refusal')).toHaveText(reason);
    await expect(preview.getByTestId('open-conflict-resolver')).toBeDisabled();
    // As soon as the obstacle is gone the conflict can be resolved again.
    await rm(join(f.repo, 'value.ts'), { recursive: true });
    await expect(preview.getByTestId('conflict-refusal')).toHaveCount(0);
    await preview.getByLabel('Select current version').uncheck();
    await preview.getByTestId('open-conflict-resolver').click();
    await expect.poll(() => f.run('ls-files', '--unmerged')).toBe('');
    expect(await readFile(join(f.repo, 'value.ts'), 'utf8')).toBe('export const value = 3;\n');
  } finally {
    await f.close();
  }
});

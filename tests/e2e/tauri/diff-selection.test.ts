// Lines selected in a diff that has only just appeared. There is no Electron test of this name: the
// fault was found because p04-changes failed now and then.
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { expect, test } from '../support';
import { auditFixture } from './fixture';

test('a selection made as soon as a new diff is shown is kept', async () => {
  const f = await auditFixture();
  try {
    await writeFile(join(f.repo, 'value.ts'), 'export const value = 3;\nexport const other = 4;\n');
    await f.open();
    await f.page.keyboard.press('ControlOrMeta+1');
    await f.page.getByTestId('working-changes-unstaged').getByTestId('working-change').click();
    const added = f.page.locator('.diff-cell.add');
    await expect(added).toHaveCount(2);
    // The observer hears of the new diff before the application has finished with it: the earliest
    // moment at which a button can be released over it.
    await f.page.evaluate(() => {
      const before = document.querySelector('.diff-cell.add code');
      const observer = new MutationObserver(() => {
        const [first, second] = document.querySelectorAll('.diff-cell.add code');
        if (!first || !second || first === before) return;
        observer.disconnect();
        const range = document.createRange();
        range.setStart(first, 0);
        range.setEnd(second, 0);
        window.getSelection()!.removeAllRanges();
        window.getSelection()!.addRange(range);
        first.dispatchEvent(new MouseEvent('mouseup', { bubbles: true }));
        document.body.dataset.selected = 'true';
      });
      observer.observe(document.body, { childList: true, subtree: true, characterData: true });
    });
    await f.page.getByRole('button', { name: 'Increase diff context', exact: true }).click();
    await expect(f.page.locator('body')).toHaveAttribute('data-selected', 'true');
    await expect(f.page.locator('[data-testid="diff-line-select"]:checked')).toHaveCount(1);
    await expect(f.page.getByTestId('diff-hunk-stage').first()).toHaveText('Stage selected lines');
  } finally {
    await f.close();
  }
});

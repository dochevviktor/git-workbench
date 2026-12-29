/**
 * An axe audit of a page. `@axe-core/playwright` drives Playwright's own pages, so the script goes
 * into the document the way every other script of the driver does: through WebDriver, which the
 * content security policy of the page does not concern.
 */

import type { Page } from '@playwright/test';
import axe from 'axe-core';
import type { AxeResults, RunOptions } from 'axe-core';

/** Runs the rules with these tags on the whole document. */
export async function analyzeAccessibility(page: Page, tags: string[]): Promise<AxeResults> {
  const present = await page.evaluate(() => 'axe' in window);
  if (!present) await page.evaluate(`() => { ${axe.source} }`);
  const results = await page.evaluate((values) => {
    const audited = window as unknown as { axe: { run(options: RunOptions): Promise<AxeResults> } };
    return audited.axe.run({ runOnly: { type: 'tag', values } });
  }, tags);
  // An audit that found nothing to look at must not read as a clean page.
  if (!results.passes.length) throw new Error('axe checked nothing on this page.');
  return results;
}

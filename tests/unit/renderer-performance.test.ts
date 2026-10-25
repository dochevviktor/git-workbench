import { mkdir, writeFile } from 'node:fs/promises';
import { cpus, platform, totalmem } from 'node:os';
import { performance } from 'node:perf_hooks';
import { expect, it } from 'vitest';
import { buildCollapsedHistory } from '../../src/common/history-collapse';
import { parseUnifiedDiff } from '../../src/frontend/react/lib/diff';
import { highlightDiff } from '../../src/frontend/react/lib/diff-syntax';

/** RENDERER_BENCHMARK=1 npx vitest run tests/unit/renderer-performance.test.ts */
it.runIf(process.env.RENDERER_BENCHMARK === '1')(
  'records long-branch collapse and oversized source-diff projection costs',
  async () => {
    const branchLength = 10_000;
    const sharedLength = 79_999;
    const commits = [{ id: 'merge', parents: ['main-0', 'topic-0'] }];
    for (const branch of ['main', 'topic']) {
      for (let index = 0; index < branchLength; index += 1) {
        commits.push({
          id: `${branch}-${index}`,
          parents: [index + 1 < branchLength ? `${branch}-${index + 1}` : 'shared-0'],
        });
      }
    }
    for (let index = 0; index < sharedLength; index += 1) {
      commits.push({
        id: `shared-${index}`,
        parents: index + 1 < sharedLength ? [`shared-${index + 1}`] : [],
      });
    }
    const collapseStart = performance.now();
    const collapsed = buildCollapsedHistory(commits, new Set(['merge']));
    const collapseMs = performance.now() - collapseStart;
    const lineCount = 60_000;
    const patch = `@@ -0,0 +1,${lineCount} @@\n${Array.from(
      { length: lineCount },
      (_, index) => `+export const value${index} = "source text ${index}"; // added source line\n`,
    ).join('')}`;
    const document = parseUnifiedDiff(patch);
    const syntaxStart = performance.now();
    const syntax = highlightDiff(document, 'large.ts');
    const syntaxMs = performance.now() - syntaxStart;
    const metrics = {
      platform: platform(),
      cpu: cpus()[0]?.model,
      totalMemoryGiB: totalmem() / 1024 ** 3,
      commits: commits.length,
      branchLength,
      sharedLength,
      collapseMs,
      hidden: collapsed.hiddenCommitIds.size,
      diffLines: lineCount,
      diffBytes: Buffer.byteLength(patch),
      syntaxMs,
    };
    console.info(JSON.stringify(metrics));
    await mkdir('release/p14', { recursive: true });
    await writeFile('release/p14/renderer-scale.json', `${JSON.stringify(metrics, null, 2)}\n`);
    expect(commits).toHaveLength(100_000);
    expect(collapsed.hiddenCommitIds.size).toBe(branchLength);
    expect(collapsed.graphCommits[0]?.parents).toEqual(['main-0', 'shared-0']);
    expect(syntax.size).toBe(0);
    // These measure pure projections in Node, not browser paint or end-to-end latency.
    expect(collapseMs).toBeLessThan(2_000);
    expect(syntaxMs).toBeLessThan(100);
  },
  120_000,
);

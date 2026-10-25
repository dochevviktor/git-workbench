import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { cpus, platform, tmpdir, totalmem } from 'node:os';
import { join } from 'node:path';
import { performance } from 'node:perf_hooks';
import { expect, it } from 'vitest';
import { GitRunner } from '../../src/backend/git/runner';
import type { GitRunOptions } from '../../src/backend/git/runner';
import { readRepositoryDiff } from '../../src/backend/repositories/diff-service';

/** Explicit benchmark: DIFF_BENCHMARK=1 npx vitest run tests/unit/diff-performance.test.ts */
it.runIf(process.env.DIFF_BENCHMARK === '1')(
  'records working diff reads with 10k tracked, 10k untracked and 10k ignored files',
  async () => {
    const cwd = await mkdtemp(join(tmpdir(), 'git-workbench-diff-scale-'));
    const git = new GitRunner();
    try {
      await git.run(['init', '--quiet', '--initial-branch=main'], { cwd });
      const source = [
        'commit refs/heads/main\ncommitter Scale Author <scale@test.invalid> 1700000000 +0000\ndata 5\nFirst\n',
        'M 100644 inline .gitignore\ndata 8\n*.cache\n\n',
      ];
      for (let index = 0; index < 10_000; index++)
        source.push(
          `M 100644 inline packages/pkg-${Math.floor(index / 10)}/file-${index}.txt\ndata 5\nbase\n\n`,
        );
      source.push('\n');
      await git.run(['fast-import', '--quiet'], { cwd, stdin: source.join(''), timeoutMs: 120_000 });
      source.length = 0;
      await git.run(['reset', '--hard', 'HEAD'], { cwd, timeoutMs: 120_000 });
      for (let offset = 0; offset < 10_000; offset += 32)
        await Promise.all(
          Array.from({ length: Math.min(32, 10_000 - offset) }, async (_, delta) => {
            const index = offset + delta;
            const folder = join(cwd, `packages/pkg-${Math.floor(index / 10)}`);
            await Promise.all([
              writeFile(join(folder, `untracked-${index}.txt`), 'new\n'),
              writeFile(join(folder, `ignored-${index}.cache`), 'cached\n'),
            ]);
          }),
        );
      const path = 'packages/pkg-0/file-0.txt';
      await writeFile(join(cwd, path), 'changed\n');
      const samples: { totalMs: number; statusMs: number; statusBytes: number }[] = [];
      let statusMs = 0;
      let statusBytes = 0;
      const runner = {
        run: async (args: readonly string[], options: GitRunOptions) => {
          const started = performance.now();
          const result = await git.run(args, options);
          if (args.includes('status')) {
            statusMs = performance.now() - started;
            statusBytes = Buffer.byteLength(result.stdout);
          }
          return result;
        },
      };
      let snapshot: string | null = null;
      for (let index = 0; index < 7; index++) {
        const started = performance.now();
        const diff = await readRepositoryDiff(runner, {
          repositoryId: `repo-${'a'.repeat(64)}`,
          cwd,
          target: { kind: 'working', area: 'unstaged', path, previousPath: null },
          whitespace: 'normal',
        });
        samples.push({ totalMs: performance.now() - started, statusMs, statusBytes });
        expect(diff.content).toContain('+changed');
        if (snapshot) expect(diff.snapshot).toBe(snapshot);
        snapshot = diff.snapshot;
      }
      const report = {
        platform: platform(),
        cpu: cpus()[0]?.model,
        memoryGiB: totalmem() / 1024 ** 3,
        git: await git.version(),
        trackedFiles: 10_001,
        untrackedFiles: 10_000,
        ignoredFiles: 10_000,
        directories: 1_002,
        samples,
      };
      console.info(JSON.stringify(report));
      await mkdir('release/p14', { recursive: true });
      await writeFile('release/p14/diff-scale.json', JSON.stringify(report, null, 2) + '\n');
      // The selected tracked diff must not transport 20,000 unrelated visibility records.
      expect(samples.every((sample) => sample.statusBytes < 1_024)).toBe(true);
      expect((await git.run(['diff', '--cached', '--name-only'], { cwd })).stdout).toBe('');
    } finally {
      await rm(cwd, { recursive: true, force: true });
    }
  },
  120_000,
);

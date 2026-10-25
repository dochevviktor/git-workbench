import { mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { GitCancelledError, GitOutputLimitError, GitRunner } from '../../src/backend/git/runner';
import { readRepositoryDiff } from '../../src/backend/repositories/diff-service';
import type { GitRunOptions } from '../../src/backend/git/runner';
import { readWorkingChanges } from '../../src/backend/repositories/working-tree-service';
import { createWorkingSnapshot } from '../../src/backend/repositories/working-snapshot';

const temporaryDirectories: string[] = [];
const repositoryId = `repo-${'f'.repeat(64)}`;
const author = ['-c', 'user.name=Diff Author', '-c', 'user.email=diff@example.test'];

async function fixtureDirectory(): Promise<string> {
  const directory = await mkdtemp(join(tmpdir(), 'git-workbench-diff-'));
  temporaryDirectories.push(directory);
  return directory;
}

afterEach(async () => {
  while (temporaryDirectories.length > 0) {
    const directory = temporaryDirectories.pop();
    if (directory) await rm(directory, { recursive: true, force: true });
  }
});

describe('repository diff service', () => {
  it('reads only the needed visibility while preserving rename snapshots and untracked/ignored diffs', async () => {
    const cwd = await fixtureDirectory();
    const git = new GitRunner();
    await git.run(['init', '--quiet'], { cwd });
    await writeFile(join(cwd, 'old name.txt'), 'base\n');
    await writeFile(join(cwd, '.gitignore'), '*.cache\n');
    await git.run(['add', '.'], { cwd });
    await git.run([...author, 'commit', '--quiet', '-m', 'base'], { cwd });
    await git.run(['mv', 'old name.txt', 'new name.txt'], { cwd });
    await writeFile(join(cwd, 'new name.txt'), 'changed\n');
    await writeFile(join(cwd, 'untracked.txt'), 'new\n');
    await writeFile(join(cwd, 'ignored.cache'), 'cached\n');
    const full = await readWorkingChanges(git, {
      repositoryId,
      cwd,
      includeUntracked: true,
      includeIgnored: true,
    });
    let statusOutput = '';
    const runner = {
      run: async (args: readonly string[], options: GitRunOptions) => {
        const result = await git.run(args, options);
        if (args.includes('status')) statusOutput = result.stdout;
        return result;
      },
    };
    for (const area of ['staged', 'unstaged', 'untracked', 'ignored'] as const) {
      const change = full[area][0]!;
      const target = { kind: 'working' as const, area, path: change.path, previousPath: change.previousPath };
      const diff = await readRepositoryDiff(runner, { repositoryId, cwd, target, whitespace: 'normal' });
      expect(diff.snapshot).toBe(await createWorkingSnapshot(cwd, target, change));
      expect(diff.state).toBe('text');
      expect(diff.content).toContain(
        area === 'staged'
          ? 'rename from old name.txt'
          : area === 'unstaged'
            ? '+changed'
            : area === 'untracked'
              ? '+new'
              : '+cached',
      );
      if (area === 'staged' || area === 'unstaged') {
        expect(change.previousPath).toBe('old name.txt');
        expect(statusOutput).not.toContain('? untracked.txt');
        expect(statusOutput).not.toContain('! ignored.cache');
      }
      if (area === 'untracked') {
        expect(statusOutput).toContain('? untracked.txt');
        expect(statusOutput).not.toContain('! ignored.cache');
      }
      if (area === 'ignored') expect(statusOutput).toContain('! ignored.cache');
    }
    expect((await git.run(['diff', '--cached', '--name-status'], { cwd })).stdout).toBe(
      'R100\told name.txt\tnew name.txt\n',
    );
  });

  it('cancels the status scan before reading a working-file diff', async () => {
    const controller = new AbortController();
    const runner = {
      run: vi.fn((_args: readonly string[], options: GitRunOptions) => {
        expect(options.signal).toBe(controller.signal);
        return new Promise<never>((_resolve, reject) => {
          options.signal!.addEventListener('abort', () => reject(new GitCancelledError()), { once: true });
          controller.abort();
        });
      }),
    };
    await expect(
      readRepositoryDiff(runner, {
        repositoryId,
        cwd: '/unused-disposable-target',
        target: { kind: 'working', area: 'unstaged', path: 'file.txt', previousPath: null },
        whitespace: 'normal',
        signal: controller.signal,
      }),
    ).rejects.toBeInstanceOf(GitCancelledError);
    expect(runner.run).toHaveBeenCalledOnce();
  });

  it.each(['untracked', 'mixed', 'renamed', 'staged'] as const)(
    'preserves unstaged submodule diffs and snapshots with %s child changes',
    async (state) => {
      const root = await fixtureDirectory();
      const source = join(root, 'source');
      const cwd = join(root, 'parent');
      await mkdir(source);
      await mkdir(cwd);
      const git = new GitRunner();
      await git.run(['init', '--quiet'], { cwd: source });
      await writeFile(join(source, 'tracked.txt'), 'base\n');
      await git.run(['add', '.'], { cwd: source });
      await git.run([...author, 'commit', '--quiet', '-m', 'child'], { cwd: source });
      await git.run(['init', '--quiet'], { cwd });
      await git.run(
        ['-c', 'protocol.file.allow=always', 'submodule', 'add', '--quiet', '--', source, 'module'],
        { cwd },
      );
      await git.run([...author, 'commit', '--quiet', '-m', 'parent'], { cwd });
      if (state === 'staged') {
        const child = join(cwd, 'module');
        await writeFile(join(child, 'tracked.txt'), 'advanced\n');
        await git.run(['add', 'tracked.txt'], { cwd: child });
        await git.run([...author, 'commit', '--quiet', '-m', 'advance child'], { cwd: child });
        await git.run(['add', 'module'], { cwd });
      }
      await writeFile(join(cwd, 'module', 'untracked.txt'), 'new\n');
      if (state === 'mixed') await writeFile(join(cwd, 'module', 'tracked.txt'), 'changed\n');
      if (state === 'renamed') await git.run(['mv', 'module', 'renamed-module'], { cwd });
      const path = state === 'renamed' ? 'renamed-module' : 'module';
      const full = await readWorkingChanges(git, {
        repositoryId,
        cwd,
        includeUntracked: true,
        includeIgnored: true,
      });
      const change = full.unstaged.find((candidate) => candidate.path === path)!;
      expect(change).toMatchObject({ path, oldMode: '160000', newMode: '160000' });
      const target = {
        kind: 'working' as const,
        area: 'unstaged' as const,
        path,
        previousPath: change.previousPath,
      };
      const expectedSnapshot = await createWorkingSnapshot(cwd, target, change);
      const diff = await readRepositoryDiff(git, { repositoryId, cwd, target, whitespace: 'normal' });
      expect(diff).toMatchObject({ state: 'text', snapshot: expectedSnapshot });
      if (state === 'mixed') expect(diff.content).toContain('-dirty');
      else expect(diff.content).toBe('');
      if (state === 'renamed' || state === 'staged') {
        const stagedChange = full.staged.find((candidate) => candidate.path === path)!;
        const stagedTarget = { ...target, area: 'staged' as const };
        const staged = await readRepositoryDiff(git, {
          repositoryId,
          cwd,
          target: stagedTarget,
          whitespace: 'normal',
        });
        expect(staged.snapshot).toBe(await createWorkingSnapshot(cwd, stagedTarget, stagedChange));
      }
      expect(await readFile(join(cwd, path, 'untracked.txt'), 'utf8')).toBe('new\n');
    },
  );

  it('keeps missing unstaged targets rejected after a fresh untracked-aware status read', async () => {
    const cwd = await fixtureDirectory();
    const git = new GitRunner();
    await git.run(['init', '--quiet'], { cwd });
    await writeFile(join(cwd, 'untracked.txt'), 'new\n');
    await expect(
      readRepositoryDiff(git, {
        repositoryId,
        cwd,
        target: { kind: 'working', area: 'unstaged', path: 'untracked.txt', previousPath: null },
        whitespace: 'normal',
      }),
    ).rejects.toThrow(/no longer in the selected working-tree changes/u);
  });

  it('propagates cancellation to the untracked-aware submodule fallback', async () => {
    const controller = new AbortController();
    const runner = {
      run: vi
        .fn()
        .mockResolvedValueOnce({ stdout: '', stderr: '', exitCode: 0, signal: null })
        .mockImplementationOnce((_args: readonly string[], options: GitRunOptions) => {
          expect(options.signal).toBe(controller.signal);
          return new Promise<never>((_resolve, reject) => {
            options.signal!.addEventListener('abort', () => reject(new GitCancelledError()), { once: true });
            controller.abort();
          });
        }),
    };
    await expect(
      readRepositoryDiff(runner, {
        repositoryId,
        cwd: '/unused-disposable-target',
        target: { kind: 'working', area: 'unstaged', path: 'module', previousPath: null },
        whitespace: 'normal',
        signal: controller.signal,
      }),
    ).rejects.toBeInstanceOf(GitCancelledError);
    expect(runner.run).toHaveBeenCalledTimes(2);
  });

  it('cancels the bounded Git read when its owner cancels a large diff', async () => {
    const controller = new AbortController();
    const runner = {
      run: vi
        .fn()
        .mockResolvedValueOnce({ stdout: '', stderr: '', exitCode: 0, signal: null })
        .mockImplementationOnce(
          (_args: readonly string[], options: { signal?: AbortSignal }) =>
            new Promise((_resolve, reject) => {
              expect(options.signal).toBe(controller.signal);
              options.signal?.addEventListener('abort', () => reject(new GitCancelledError()), {
                once: true,
              });
              controller.abort();
            }),
        ),
    };
    await expect(
      readRepositoryDiff(runner, {
        repositoryId,
        cwd: '/unused-disposable-target',
        target: { kind: 'commit', commitId: 'a'.repeat(40), path: 'large.txt', previousPath: null },
        whitespace: 'normal',
        options: { loadLarge: true },
        signal: controller.signal,
      }),
    ).rejects.toBeInstanceOf(GitCancelledError);
  });

  it('changes context and exposes the full file while large diffs require an explicit bounded load', async () => {
    const root = await fixtureDirectory();
    const git = new GitRunner();
    await git.run(['init', '--quiet'], { cwd: root });
    const base = Array.from({ length: 80 }, (_, index) => `line ${index + 1}`).join('\n') + '\n';
    await writeFile(join(root, 'file.txt'), base);
    await git.run(['add', '--', 'file.txt'], { cwd: root });
    await git.run([...author, 'commit', '--quiet', '-m', 'base'], { cwd: root });
    await writeFile(join(root, 'file.txt'), base.replace('line 40\n', 'changed 40\n'));
    const target = {
      kind: 'working' as const,
      area: 'unstaged' as const,
      path: 'file.txt',
      previousPath: null,
    };
    const narrow = await readRepositoryDiff(git, {
      repositoryId,
      cwd: root,
      target,
      whitespace: 'normal',
      options: { contextLines: 0 },
    });
    const wide = await readRepositoryDiff(git, {
      repositoryId,
      cwd: root,
      target,
      whitespace: 'normal',
      options: { contextLines: 6 },
    });
    const entire = await readRepositoryDiff(git, {
      repositoryId,
      cwd: root,
      target,
      whitespace: 'normal',
      options: { entireFile: true },
    });
    expect(narrow.content).not.toContain('\n line 39\n');
    expect(wide.content).toContain('line 34');
    expect(entire.content).toContain('line 80');
    expect(entire.snapshot).toBe(narrow.snapshot);
    await writeFile(
      join(root, 'file.txt'),
      Array.from({ length: 60000 }, (_, index) => `new line ${index}`).join('\n') + '\n',
    );
    expect(
      (await readRepositoryDiff(git, { repositoryId, cwd: root, target, whitespace: 'normal' })).state,
    ).toBe('too-large');
    const loaded = await readRepositoryDiff(git, {
      repositoryId,
      cwd: root,
      target,
      whitespace: 'normal',
      options: { loadLarge: true },
    });
    expect(loaded.state).toBe('text');
    expect(loaded.content).toContain('+new line 59999');
  });

  it("diffs an amend target against the commit's parent, including files only in the commit", async () => {
    const root = await fixtureDirectory();
    const repository = join(root, 'repository');
    await mkdir(repository);
    const git = new GitRunner();
    await git.run(['init', '--quiet'], { cwd: repository });
    await writeFile(join(repository, 'file.txt'), 'base\n', 'utf8');
    await git.run(['add', '--', 'file.txt'], { cwd: repository });
    await git.run([...author, 'commit', '--quiet', '-m', 'base'], { cwd: repository });
    await writeFile(join(repository, 'file.txt'), 'amended\n', 'utf8');
    await git.run(['add', '--', 'file.txt'], { cwd: repository });
    await git.run([...author, 'commit', '--quiet', '-m', 'commit to amend'], { cwd: repository });
    await writeFile(join(repository, 'extra.txt'), 'staged later\n', 'utf8');
    await git.run(['add', '--', 'extra.txt'], { cwd: repository });

    const committed = await readRepositoryDiff(git, {
      repositoryId,
      cwd: repository,
      target: { kind: 'amend', path: 'file.txt', previousPath: null },
      whitespace: 'normal',
    });
    expect(committed).toMatchObject({ state: 'text', target: { kind: 'amend' }, snapshot: null });
    expect(committed.content).toContain('-base');
    expect(committed.content).toContain('+amended');

    const alsoStaged = await readRepositoryDiff(git, {
      repositoryId,
      cwd: repository,
      target: { kind: 'amend', path: 'extra.txt', previousPath: null },
      whitespace: 'normal',
    });
    expect(alsoStaged.content).toContain('+staged later');
  });

  it('reports an amend diff as unavailable before the first commit', async () => {
    const root = await fixtureDirectory();
    const repository = join(root, 'repository');
    await mkdir(repository);
    const git = new GitRunner();
    await git.run(['init', '--quiet'], { cwd: repository });

    await expect(
      readRepositoryDiff(git, {
        repositoryId,
        cwd: repository,
        target: { kind: 'amend', path: 'file.txt', previousPath: null },
        whitespace: 'normal',
      }),
    ).resolves.toMatchObject({ state: 'unavailable' });
  });

  it('reads staged, unstaged, untracked, and committed text diffs with literal paths', async () => {
    const root = await fixtureDirectory();
    const repository = join(root, 'repository');
    await mkdir(repository);
    const git = new GitRunner();
    await git.run(['init', '--quiet'], { cwd: repository });
    await writeFile(join(repository, 'file.txt'), 'first\nkept\n', 'utf8');
    await git.run(['add', '--', 'file.txt'], { cwd: repository });
    await git.run([...author, 'commit', '--quiet', '-m', 'base'], { cwd: repository });

    await writeFile(join(repository, 'file.txt'), 'changed\nkept\n', 'utf8');
    const unstaged = await readRepositoryDiff(git, {
      repositoryId,
      cwd: repository,
      target: { kind: 'working', area: 'unstaged', path: 'file.txt', previousPath: null },
      whitespace: 'normal',
    });
    expect(unstaged).toMatchObject({ state: 'text', target: { kind: 'working', area: 'unstaged' } });
    expect(unstaged.snapshot).toMatch(/^[a-f0-9]{64}$/u);
    expect(unstaged.content).toContain('-first');
    expect(unstaged.content).toContain('+changed');

    await git.run(['add', '--', 'file.txt'], { cwd: repository });
    const staged = await readRepositoryDiff(git, {
      repositoryId,
      cwd: repository,
      target: { kind: 'working', area: 'staged', path: 'file.txt', previousPath: null },
      whitespace: 'normal',
    });
    expect(staged.content).toContain('-first');
    expect(staged.content).toContain('+changed');

    await writeFile(join(repository, 'untracked.txt'), 'new file\n', 'utf8');
    const untracked = await readRepositoryDiff(git, {
      repositoryId,
      cwd: repository,
      target: { kind: 'working', area: 'untracked', path: 'untracked.txt', previousPath: null },
      whitespace: 'normal',
    });
    expect(untracked.state).toBe('text');
    expect(untracked.content).toContain('+new file');

    const commitId = (await git.run(['rev-parse', 'HEAD'], { cwd: repository })).stdout.trim();
    const committed = await readRepositoryDiff(git, {
      repositoryId,
      cwd: repository,
      target: { kind: 'commit', commitId, path: 'file.txt', previousPath: null },
      whitespace: 'normal',
    });
    expect(committed.state).toBe('text');
    expect(committed.snapshot).toBeNull();
    expect(committed.content).toContain('+first');
  });

  it('applies whitespace comparison modes and classifies binary changes', async () => {
    const root = await fixtureDirectory();
    const repository = join(root, 'repository');
    await mkdir(repository);
    const git = new GitRunner();
    await git.run(['init', '--quiet'], { cwd: repository });
    await writeFile(join(repository, 'file.txt'), 'value\n', 'utf8');
    await git.run(['add', '--', 'file.txt'], { cwd: repository });
    await git.run([...author, 'commit', '--quiet', '-m', 'base'], { cwd: repository });

    await writeFile(join(repository, 'file.txt'), 'value  \n', 'utf8');
    const normal = await readRepositoryDiff(git, {
      repositoryId,
      cwd: repository,
      target: { kind: 'working', area: 'unstaged', path: 'file.txt', previousPath: null },
      whitespace: 'normal',
    });
    expect(normal.content).toContain('+value  ');
    const ignored = await readRepositoryDiff(git, {
      repositoryId,
      cwd: repository,
      target: { kind: 'working', area: 'unstaged', path: 'file.txt', previousPath: null },
      whitespace: 'ignore-space-at-eol',
    });
    expect(ignored).toMatchObject({ state: 'text', content: '' });

    await writeFile(join(repository, 'binary.bin'), Buffer.from([0, 1, 2, 3]), 'binary');
    const binary = await readRepositoryDiff(git, {
      repositoryId,
      cwd: repository,
      target: { kind: 'working', area: 'untracked', path: 'binary.bin', previousPath: null },
      whitespace: 'normal',
    });
    expect(binary).toMatchObject({
      state: 'binary',
      content: '',
      message: 'Binary changes do not have an inline text diff.',
    });
  });

  it('returns an explicit oversized state when patch output exceeds the read budget', async () => {
    const runner = {
      run: vi
        .fn()
        .mockResolvedValueOnce({ stdout: '', stderr: '', exitCode: 0, signal: null })
        .mockRejectedValueOnce(new GitOutputLimitError('stdout')),
    };
    const diff = await readRepositoryDiff(runner, {
      repositoryId,
      cwd: '/tmp/repository',
      target: { kind: 'commit', commitId: 'a'.repeat(40), path: 'large.txt', previousPath: null },
      whitespace: 'normal',
    });
    expect(diff).toMatchObject({ state: 'too-large', content: '', byteLength: null });
  });

  it('keeps conflicted files out of the ordinary text diff view', async () => {
    const root = await fixtureDirectory();
    const repository = join(root, 'repository');
    await mkdir(repository);
    const git = new GitRunner();
    await git.run(['init', '--quiet'], { cwd: repository });
    await writeFile(join(repository, 'conflict.txt'), 'base\n', 'utf8');
    await git.run(['add', '--', 'conflict.txt'], { cwd: repository });
    await git.run([...author, 'commit', '--quiet', '-m', 'base'], { cwd: repository });
    const mainBranch = (
      await git.run(['symbolic-ref', '--short', 'HEAD'], { cwd: repository })
    ).stdout.trim();

    await git.run(['checkout', '--quiet', '-b', 'conflict-branch'], { cwd: repository });
    await writeFile(join(repository, 'conflict.txt'), 'theirs\n', 'utf8');
    await git.run(['add', '--', 'conflict.txt'], { cwd: repository });
    await git.run([...author, 'commit', '--quiet', '-m', 'theirs'], { cwd: repository });
    await git.run(['checkout', '--quiet', mainBranch], { cwd: repository });
    await writeFile(join(repository, 'conflict.txt'), 'ours\n', 'utf8');
    await git.run(['add', '--', 'conflict.txt'], { cwd: repository });
    await git.run([...author, 'commit', '--quiet', '-m', 'ours'], { cwd: repository });
    await expect(
      git.run([...author, 'merge', '--no-commit', '--no-ff', 'conflict-branch'], { cwd: repository }),
    ).rejects.toBeDefined();

    const diff = await readRepositoryDiff(git, {
      repositoryId,
      cwd: repository,
      target: { kind: 'working', area: 'unstaged', path: 'conflict.txt', previousPath: null },
      whitespace: 'normal',
    });
    expect(diff).toMatchObject({
      state: 'unavailable',
      content: '',
      message: 'This file has conflicts. Choose Resolve conflict to review and stage a resolution.',
    });
  });
});

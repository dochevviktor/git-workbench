import { mkdtemp, mkdir, writeFile, rm } from 'node:fs/promises';
import { join } from 'node:path';
import { tmpdir } from 'node:os';
import { GitRunner } from './helpers/git';
import type { FixtureGit } from './helpers/git';

/** P01 shared fixture family: unusual paths, a merge, bare remote and a linked worktree. */
export async function operationFixture<Git extends FixtureGit = GitRunner>(
  git: Git = new GitRunner() as FixtureGit as Git,
) {
  const root = await mkdtemp(join(tmpdir(), 'git-workbench-p01-'));
  const cwd = join(root, process.platform === 'win32' ? '-space café repository' : '-space café\nrepository');
  const unusualFile = process.platform === 'win32' ? '-file café.txt' : '-file café\n.txt';
  await mkdir(cwd);
  const run = async (...args: string[]) => (await git.run(args, { cwd })).stdout.trim();
  await run('init', '--quiet', '--initial-branch=main');
  await run('config', 'user.name', 'Operation Fixture');
  await run('config', 'user.email', 'operations@example.test');
  await run('config', 'commit.gpgsign', 'false');
  await writeFile(join(cwd, unusualFile), 'base\n');
  await run('add', '--', unusualFile);
  await run('commit', '--quiet', '-m', 'base');
  await run('checkout', '--quiet', '-b', 'topic');
  await writeFile(join(cwd, 'topic.txt'), 'topic\n');
  await run('add', '--', 'topic.txt');
  await run('commit', '--quiet', '-m', 'topic');
  await run('checkout', '--quiet', 'main');
  await run('merge', '--quiet', '--no-ff', '-m', 'merge', 'topic');
  const bare = join(root, 'remote.git');
  await run('init', '--quiet', '--bare', '--initial-branch=main', bare);
  await run('remote', 'add', 'origin', bare);
  await run('push', '--quiet', '--set-upstream', 'origin', 'main');
  const linked = join(root, 'linked');
  await run('worktree', 'add', '--quiet', '-b', 'linked', linked);
  return { root, cwd, bare, linked, git, run, cleanup: () => rm(root, { recursive: true, force: true }) };
}

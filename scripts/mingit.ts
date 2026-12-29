/**
 * The Git the Windows installer brings for a system that has none: MinGit, the edition Git for
 * Windows makes for applications to bundle. It has Git, a POSIX shell, OpenSSH and Git Credential
 * Manager; GnuPG and Git LFS are not in it.
 *
 * To update it, take the three values from a release of https://github.com/git-for-windows/git.
 */
import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { mkdir, readFile, rm, stat, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { promisify } from 'node:util';

export const minGit = {
  version: '2.56.1.2',
  url: 'https://github.com/git-for-windows/git/releases/download/v2.56.1.windows.2/MinGit-2.56.1.2-64-bit.zip',
  sha256: 'e9a9cad9be796c049d2bf709aadb728d85615011675b8e0c67548bda66f30d28',
};

/** What the application starts from it; `src-tauri/crates/core/src/git/executable.rs` looks there. */
const needed = ['cmd/git.exe', 'usr/bin/sh.exe', 'usr/bin/ssh.exe', 'LICENSE.txt'];

export const minGitNotice = [
  `Git for Windows (MinGit ${minGit.version}), a separate program installed in the folder "mingit"`,
  '',
  'Git is free software under the GNU General Public License version 2; the parts that come with it',
  'have their own licenses. The texts are in mingit/LICENSE.txt and the "licenses" folders below',
  'mingit. The complete source code is offered with the release the copy was taken from:',
  minGit.url.replace(/\/download\/(.*)\/[^/]*$/u, '/tag/$1'),
  '',
].join('\n');

/** Downloads MinGit once, checks it against the pinned checksum and unpacks it. */
export async function prepareMinGit(directory = 'out/mingit'): Promise<string> {
  const root = resolve(directory);
  const archive = `${root}-${minGit.version}.zip`;
  const checksum = (data: Uint8Array) => createHash('sha256').update(data).digest('hex');
  let data = await readFile(archive).catch(() => undefined);
  if (!data || checksum(data) !== minGit.sha256) {
    const response = await fetch(minGit.url, { signal: AbortSignal.timeout(600_000) });
    if (!response.ok) throw new Error(`MinGit could not be downloaded (HTTP ${response.status}).`);
    data = Buffer.from(await response.arrayBuffer());
    if (checksum(data) !== minGit.sha256) throw new Error('MinGit does not match its pinned checksum.');
    await mkdir(resolve(root, '..'), { recursive: true });
    await writeFile(archive, data);
  }
  await rm(root, { recursive: true, force: true });
  await mkdir(root, { recursive: true });
  // Windows has its own bsdtar, which reads zip archives; the `tar` of a Bash session does not.
  if (process.platform === 'win32')
    await promisify(execFile)(join(process.env.SystemRoot ?? 'C:\\Windows', 'System32', 'tar.exe'), [
      '-xf',
      archive,
      '-C',
      root,
    ]);
  else await promisify(execFile)('unzip', ['-q', archive, '-d', root]);
  for (const file of needed) if (!(await stat(join(root, file))).isFile()) throw new Error(`No ${file}.`);
  return root;
}

if (import.meta.main) console.info(`MinGit ${minGit.version} is in ${await prepareMinGit()}.`);

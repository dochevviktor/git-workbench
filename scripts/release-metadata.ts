import { createHash } from 'node:crypto';
import { createReadStream } from 'node:fs';
import { lstat, readFile } from 'node:fs/promises';

// Stable versions also map directly to Arch's pkgver. Prereleases need an explicit Arch policy.
export function releaseVersion(value: unknown): string {
  if (typeof value !== 'string' || !/^(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$/u.test(value))
    throw new Error('Release versions must be plain major.minor.patch numbers in package.json.');
  return value;
}

export function compareVersions(left: string, right: string): number {
  const a = releaseVersion(left).split('.').map(BigInt);
  const b = releaseVersion(right).split('.').map(BigInt);
  for (let index = 0; index < 3; index++) {
    if (a[index]! > b[index]!) return 1;
    if (a[index]! < b[index]!) return -1;
  }
  return 0;
}

export async function readReleaseVersion(): Promise<string> {
  const metadata = JSON.parse(await readFile('package.json', 'utf8')) as { version?: unknown };
  return releaseVersion(metadata.version);
}

export function releaseRepository(
  value = process.env.GITHUB_REPOSITORY ?? 'dochevviktor/git-workbench',
): string {
  if (!/^[A-Za-z0-9][A-Za-z0-9-]*\/[A-Za-z0-9][A-Za-z0-9_.-]*$/u.test(value))
    throw new Error('Expected a GitHub owner/repository.');
  return value;
}

/** The release name of each package Tauri builds, and how to recognise the bundler's own file. */
export function packageNames(version: string) {
  releaseVersion(version);
  return {
    appimage: { extension: '.AppImage', file: `git-workbench-${version}-linux-x86_64.AppImage` },
    deb: { extension: '.deb', file: `git-workbench-${version}-linux-amd64.deb` },
    rpm: { extension: '.rpm', file: `git-workbench-${version}-linux-x86_64.rpm` },
    nsis: { extension: '.exe', file: `git-workbench-${version}-win-x64.exe` },
    dmg: { extension: '.dmg', file: `git-workbench-${version}-mac-universal.dmg` },
  };
}

/**
 * Whether this release is for Linux alone. Only a manually started workflow can ask for it: a push
 * publishes the installers of all systems or nothing.
 */
export function isLinuxOnly(environment: NodeJS.ProcessEnv = process.env): boolean {
  return environment.GIT_WORKBENCH_LINUX_ONLY === 'true';
}

/**
 * The installers of a release. No AppImage: WebKitGTK's sandbox cannot start from one
 * (`scripts/package-tauri.ts`).
 */
export function installerNames(version: string, linuxOnly = false): string[] {
  const { deb, rpm, nsis, dmg } = packageNames(version);
  return [deb, rpm, ...(linuxOnly ? [] : [nsis, dmg])].map(({ file }) => file);
}

export function releaseFiles(version: string, linuxOnly = false): string[] {
  return [
    ...installerNames(version, linuxOnly),
    'PKGBUILD',
    'git-workbench-bin.SRCINFO',
    `git-workbench-bin-${version}.tar.gz`,
  ];
}

export async function digestFile(path: string): Promise<{ bytes: number; sha256: string }> {
  const info = await lstat(path);
  if (!info.isFile() || info.size === 0) throw new Error(`Expected a nonempty regular artifact: ${path}`);
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(path)) hash.update(chunk as Buffer);
  return { bytes: info.size, sha256: hash.digest('hex') };
}

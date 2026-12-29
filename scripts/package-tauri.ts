/**
 * Builds the application's packages with Tauri's bundler and copies them to `release/` under the
 * names a release uses (`release-metadata.ts`).
 *
 *   node scripts/package-tauri.ts                the host platform's packages
 *   node scripts/package-tauri.ts deb rpm        only these
 *   node scripts/package-tauri.ts dir            the application binary alone, not packaged
 */
import { spawn } from 'node:child_process';
import { copyFile, mkdir, readdir, rm } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { prepareMinGit } from './mingit.ts';
import { packageNames, readReleaseVersion } from './release-metadata.ts';

const platforms: Partial<Record<NodeJS.Platform, string[]>> = {
  linux: ['deb', 'rpm'],
  win32: ['nsis'],
  darwin: ['dmg'],
};
// Built only when it is asked for by name: WebKitGTK's sandbox cannot start from an AppImage, whose
// libraries look for `/usr/bin/bwrap` inside the image, and the application does not run without it.
const onRequest = process.platform === 'linux' ? ['appimage'] : [];
const supported = platforms[process.platform];
if (!supported) throw new Error('Packages are built on Linux, Windows and macOS.');
const requested = process.argv.slice(2);
const unpacked = requested.length === 1 && requested[0] === 'dir';
const bundles = unpacked ? [] : requested.length ? requested : supported;
const unsupported = bundles.find((bundle) => ![...supported, ...onRequest].includes(bundle));
if (unsupported)
  throw new Error(`${unsupported} is not one of: ${[...supported, ...onRequest, 'dir'].join(', ')}.`);

const args = [
  'node_modules/@tauri-apps/cli/tauri.js',
  'build',
  '--config',
  'src-tauri/tauri.package.conf.json',
  ...(unpacked ? ['--no-bundle'] : ['--bundles', bundles.join(',')]),
];
// The Debian and RPM packages name a maintainer. A release passes a public contact.
const maintainer = process.env.GIT_WORKBENCH_MAINTAINER;
if (maintainer) {
  if (!/^[^<>\r\n]+ <[^<>\s@]+@[^<>\s@]+\.[^<>\s@]+>$/u.test(maintainer))
    throw new Error('GIT_WORKBENCH_MAINTAINER must look like "Public Name <public@example.org>".');
  args.push('--config', JSON.stringify({ bundle: { publisher: maintainer } }));
}
if (process.platform === 'win32' && !unpacked) {
  await prepareMinGit();
  args.push('--config', JSON.stringify({ bundle: { resources: { '../out/mingit/': 'mingit/' } } }));
}
const universal = 'universal-apple-darwin';
if (process.platform === 'darwin') args.push('--target', universal);
const target = resolve(process.env.CARGO_TARGET_DIR ?? 'src-tauri/target');
const output = join(target, ...(process.platform === 'darwin' ? [universal] : []), 'release');
// The directories keep earlier packages, also under earlier names.
for (const bundle of bundles) await rm(join(output, 'bundle', bundle), { recursive: true, force: true });
const child = spawn(process.execPath, args, {
  stdio: 'inherit',
  env: {
    // linuxdeploy brings a `strip` that cannot read the libraries of current distributions, and it is
    // an AppImage itself, which needs FUSE unless it is told to unpack.
    NO_STRIP: 'true',
    APPIMAGE_EXTRACT_AND_RUN: '1',
    ...process.env,
  },
});
const code = await new Promise<number>((done, failed) => {
  child.on('error', failed);
  child.on('close', (status) => done(status ?? 1));
});
if (code !== 0) process.exit(code);

if (unpacked) {
  console.info(`Built ${join(output, process.platform === 'win32' ? 'git-workbench.exe' : 'git-workbench')}`);
} else {
  const version = await readReleaseVersion();
  const names = packageNames(version);
  await mkdir('release', { recursive: true });
  for (const bundle of bundles) {
    const directory = join(output, 'bundle', bundle);
    const { extension, file } = names[bundle as keyof typeof names];
    const built = (await readdir(directory)).filter((name) => name.endsWith(extension));
    if (built.length !== 1)
      throw new Error(
        `Expected one ${extension} package of ${version} in ${directory}, found ${built.length}.`,
      );
    await copyFile(join(directory, built[0]!), join('release', file));
    console.info(`release/${file}`);
  }
}

/**
 * Checks the Linux packages in `release/` without installing them: unpacks each into a temporary
 * directory, looks at what it would install, and starts the unpacked application on a private
 * headless desktop (`tauri-headless.ts verify`).
 *
 *   node scripts/verify-package.ts [<package> ...]
 */
import { execFile, spawn } from 'node:child_process';
import { existsSync } from 'node:fs';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { basename, join, resolve } from 'node:path';
import { promisify } from 'node:util';
import { packageNames, readReleaseVersion } from './release-metadata.ts';

if (process.platform !== 'linux')
  throw new Error('Only the Linux packages have an automated check: it needs a private headless desktop.');
const execute = promisify(execFile);
const names = packageNames(await readReleaseVersion());
const packages =
  process.argv.length > 2
    ? process.argv.slice(2).map((path) => resolve(path))
    : [names.deb, names.rpm].map(({ file }) => resolve('release', file)).filter(existsSync);
if (!packages.length) throw new Error('No package of this version in release/. Run npm run package first.');

/** Runs a pipeline with the arguments as `$1`, `$2`, …, never as part of the script. */
const shell = async (script: string, args: string[], cwd?: string) =>
  (await execute('bash', ['-o', 'pipefail', '-c', script, 'bash', ...args], { cwd, maxBuffer: 1 << 26 }))
    .stdout;

/** Unpacks a package and answers the runtime dependencies it declares. */
async function unpack(path: string, root: string): Promise<string> {
  if (path.endsWith('.deb')) {
    await shell('ar p "$1" data.tar.gz | tar -xz -C "$2"', [path, root]);
    await shell('ar p "$1" control.tar.gz | tar -xz -C "$2"', [path, await mkdtemp(join(root, 'control-'))]);
    return shell('cat "$1"/control-*/control', [root]);
  }
  if (path.endsWith('.rpm')) {
    // `rpm2cpio` of rpm 4.18 (Ubuntu 24.04) unpacks everything and ends with status 1 all the same,
    // because Tauri's packages do not note the optional size of the archive. The digests tell
    // whether the package is whole.
    await shell('rpm -K --nosignature "$1"', [path]);
    await shell('(rpm2cpio "$1" || true) | cpio -idm --quiet', [path], root);
    return shell('rpm -qp --requires "$1"', [path]);
  }
  await execute(path, ['--appimage-extract'], { cwd: root, maxBuffer: 1 << 26 });
  return '';
}

async function checkContents(root: string, dependencies: string | undefined): Promise<void> {
  const entry = join(root, 'usr/share/applications/git-workbench.desktop');
  await execute('desktop-file-validate', [entry]);
  const desktop = (await readFile(entry, 'utf8')).split('\n');
  for (const line of [
    'Name=Git Workbench',
    'Exec=git-workbench %F',
    'Icon=git-workbench',
    'StartupWMClass=git-workbench',
  ])
    if (!desktop.includes(line)) throw new Error(`The desktop entry lacks "${line}".`);
  for (const file of [
    'usr/bin/git-workbench',
    'usr/share/icons/hicolor/128x128/apps/git-workbench.png',
    'usr/share/icons/hicolor/512x512/apps/git-workbench.png',
    'usr/lib/git-workbench/LICENSE',
    'usr/lib/git-workbench/THIRD_PARTY_NOTICES.txt',
  ])
    if (!existsSync(join(root, file))) throw new Error(`The package lacks ${file}.`);
  const notices = await readFile(join(root, 'usr/lib/git-workbench/THIRD_PARTY_NOTICES.txt'), 'utf8');
  if (!/^react \d/mu.test(notices) || !/^tauri \d/mu.test(notices))
    throw new Error('The notices must name both the npm packages and the Rust crates.');
  // What the page consists of. A library that slips into it shows here, with its license to read.
  const [pageNotices = ''] = notices.split('Git Workbench — bundled Rust crates');
  const bundled = [...pageNotices.matchAll(/^(\S+) \d\S* \([^()]+\)$/gmu)].map(([, name]) => name).join(' ');
  if (bundled !== '@tauri-apps/api react react-dom scheduler zod')
    throw new Error(`The page has other libraries than expected: ${bundled}.`);
  if (!notices.includes('License texts of the Rust crates') || !notices.includes('Mozilla Public License'))
    throw new Error('The notices must carry the license texts of the Rust crates.');
  if (dependencies !== undefined)
    for (const needed of [
      /\bgit \(?>= /u,
      /libwebkit2gtk-4\.1/u,
      /libgtk-3/u,
      /\bbubblewrap\b/u,
      /\bxdg-dbus-proxy\b/u,
    ])
      if (!needed.test(dependencies)) throw new Error(`The package does not depend on ${needed.source}.`);
}

/** Starts the unpacked application and answers the exit status of its checks. */
function start(binary: string, evidence: string): Promise<number> {
  const child = spawn(
    process.execPath,
    ['scripts/tauri-headless.ts', 'verify', '--binary', binary, '--evidence', evidence],
    { stdio: 'inherit' },
  );
  return new Promise((done, failed) => {
    child.on('error', failed);
    child.on('close', (code) => done(code ?? 1));
  });
}

for (const path of packages) {
  const root = await mkdtemp(join(tmpdir(), 'workbench-package-'));
  try {
    console.info(`\n${basename(path)}`);
    const dependencies = await unpack(path, root);
    const appImage = path.endsWith('.AppImage');
    const installed = appImage ? join(root, 'squashfs-root') : root;
    await checkContents(installed, appImage ? undefined : dependencies);
    console.info('ok   contents, desktop entry, icons, notices and dependencies');
    // Without the profile the application aborts on Ubuntu, whose AppArmor denies the sandbox its
    // namespaces; the headless start below cannot show that on a system that allows them.
    if (path.endsWith('.deb')) {
      const profile = await readFile(join(root, 'etc/apparmor.d/git-workbench'), 'utf8');
      if (!/^profile git-workbench \/usr\/bin\/git-workbench .*\{\n\s+userns,$/mu.test(profile))
        throw new Error('The AppArmor profile does not allow user namespaces.');
    }
    // An AppImage sets up its bundled libraries in its launcher.
    const binary = join(installed, appImage ? 'AppRun' : 'usr/bin/git-workbench');
    const evidence = resolve('test-results/package', basename(path));
    if ((await start(binary, evidence)) !== 0) throw new Error(`${basename(path)} failed its checks.`);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}

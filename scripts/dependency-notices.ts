import { execFile } from 'node:child_process';
import { mkdir, readFile, readdir, writeFile } from 'node:fs/promises';
import { basename, dirname, join } from 'node:path';
import { promisify } from 'node:util';
import type { Plugin } from 'vite';
import { minGitNotice } from './mingit.ts';

/** Derive attribution from the modules actually shipped, not the development dependency tree. */
export function dependencyNotices(): Plugin {
  return {
    name: 'bundled-dependency-notices',
    apply: 'build',
    async generateBundle(_options, bundle) {
      const packages = new Set<string>();
      for (const output of Object.values(bundle)) {
        if (output.type !== 'chunk') continue;
        for (const moduleId of Object.keys(output.modules)) {
          const normalized = moduleId.replaceAll('\\', '/');
          const match = /^(.*\/node_modules\/(?:@[^/]+\/)?[^/]+)\//u.exec(normalized);
          if (match?.[1]) packages.add(match[1].replace(/^\0/u, ''));
        }
      }
      const dependencies: { name: string; version: string; license: string }[] = [];
      const notices: string[] = ['Git Workbench — bundled JavaScript dependency notices\n'];
      for (const directory of [...packages].sort()) {
        const metadata = JSON.parse(await readFile(join(directory, 'package.json'), 'utf8')) as {
          name: string;
          version: string;
          license: string;
        };
        const files = (await readdir(directory)).filter((file) =>
          /^(licen[cs]e|copying|notice)(\.|-|$)/iu.test(file),
        );
        if (!files.length) throw new Error(`Missing license text for bundled package ${metadata.name}.`);
        dependencies.push({ name: metadata.name, version: metadata.version, license: metadata.license });
        notices.push(`\n${metadata.name} ${metadata.version} (${metadata.license})\n`);
        for (const file of files.sort()) notices.push(await readFile(join(directory, file), 'utf8'));
      }
      this.emitFile({ type: 'asset', fileName: 'THIRD_PARTY_NOTICES.txt', source: notices.join('\n') });
      this.emitFile({
        type: 'asset',
        fileName: 'bundled-dependencies.json',
        source: JSON.stringify(dependencies, null, 2) + '\n',
      });
    },
  };
}

interface Crate {
  id: string;
  name: string;
  version: string;
  authors: string[];
  license: string | null;
  license_file: string | null;
  repository: string | null;
  source: string | null;
  manifest_path: string;
}

interface CargoMetadata {
  packages: Crate[];
  resolve: {
    root: string;
    nodes: { id: string; deps: { pkg: string; dep_kinds: { kind: string | null }[] }[] }[];
  };
}

const licenseFile = /^(licen[cs]e|copying|copyright|notice|unlicense)/iu;

/** The license, copyright and notice files a crate was published with, also in a `LICENSES` folder. */
async function licenseTexts(crate: Crate): Promise<string[]> {
  const directory = dirname(crate.manifest_path);
  const files = (await readdir(directory, { withFileTypes: true, recursive: true }))
    .filter((entry) => {
      if (!entry.isFile()) return false;
      if (entry.parentPath === directory) return licenseFile.test(entry.name);
      return dirname(entry.parentPath) === directory && /^licen[cs]es?$/iu.test(basename(entry.parentPath));
    })
    .map((entry) => join(entry.parentPath, entry.name))
    .sort();
  return Promise.all(files.map(async (file) => (await readFile(file, 'utf8')).trim()));
}

const mitTerms = `Permission is hereby granted, free of charge, to any person obtaining a copy of this software and
associated documentation files (the "Software"), to deal in the Software without restriction,
including without limitation the rights to use, copy, modify, merge, publish, distribute,
sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or
substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT
NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES
OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.`;

/** Licenses whose text names no copyright holder, and how it begins. */
const invariable: Record<string, string> = {
  'MPL-2.0': 'Mozilla Public License',
  'BSL-1.0': 'Boost Software License',
};

/**
 * What stands in for the text of a crate published without one: the files of a shipped crate from
 * the same repository, the same invariable text from another crate, or the MIT terms with the
 * crate's own authors.
 */
function standIn(crate: Crate, texts: Map<Crate, string[]>): string[] {
  const repository = crate.repository?.replace(/\/tree\/.*$|\.git$|\/$/gu, '');
  if (repository)
    for (const [other, found] of texts)
      if (found.length && other.license === crate.license && other.repository?.startsWith(repository))
        return found;
  const title = invariable[crate.license ?? ''];
  if (title)
    for (const text of [...texts.values()].flat()) if (text.trimStart().startsWith(title)) return [text];
  if (/\bMIT\b/u.test(crate.license ?? ''))
    return [
      `The MIT License (MIT)\n\nCopyright (c) ${crate.authors.join(', ') || `the ${crate.name} authors`}\n\n${mitTerms}`,
    ];
  throw new Error(`Missing license text for the crate ${crate.name} (${crate.license}).`);
}

/** The crates linked into the application for one target; build and test tools are left out. */
export async function crateNotices(target?: string): Promise<string> {
  const execute = promisify(execFile);
  const options = { cwd: 'src-tauri', maxBuffer: 256 * 1024 * 1024 };
  const platform = target ?? /^host: (\S+)$/mu.exec((await execute('rustc', ['-vV'], options)).stdout)?.[1];
  if (!platform) throw new Error('rustc did not name its host target.');
  const { stdout } = await execute(
    'cargo',
    ['metadata', '--format-version', '1', '--locked', '--filter-platform', platform],
    options,
  );
  const { packages, resolve } = JSON.parse(stdout) as CargoMetadata;
  const nodes = new Map(resolve.nodes.map((node) => [node.id, node]));
  const shipped = new Set([resolve.root]);
  // A set visits what is added to it while it is walked.
  for (const id of shipped)
    for (const dependency of nodes.get(id)?.deps ?? [])
      if (dependency.dep_kinds.some(({ kind }) => kind === null)) shipped.add(dependency.pkg);
  const crates = packages
    // The workspace's own crates have no source.
    .filter((entry) => shipped.has(entry.id) && entry.source !== null)
    .sort((a, b) => a.name.localeCompare(b.name) || a.version.localeCompare(b.version));
  const lines = crates.map((entry) => {
    const license = entry.license ?? (entry.license_file && `see ${entry.license_file}`);
    if (!license) throw new Error(`Missing license for the crate ${entry.name}.`);
    return `${entry.name} ${entry.version} (${license})${entry.repository ? ` ${entry.repository}` : ''}`;
  });
  const texts = new Map<Crate, string[]>();
  for (const crate of crates) texts.set(crate, await licenseTexts(crate));
  // Many crates carry the same text, some with other line breaks: each is printed once.
  const users = new Map<string, { text: string; names: string[] }>();
  for (const [crate, found] of texts)
    for (const text of found.length ? found : standIn(crate, texts)) {
      const key = text.replace(/\s+/gu, ' ');
      const entry = users.get(key) ?? { text, names: [] };
      const name = `${crate.name} ${crate.version}`;
      if (!entry.names.includes(name)) entry.names.push(name);
      users.set(key, entry);
    }
  const rule = '-'.repeat(80);
  return [
    'Git Workbench — bundled Rust crates',
    '',
    ...lines,
    '',
    'License texts of the Rust crates',
    ...[...users.values()].flatMap(({ text, names }) => ['', rule, names.join(', '), rule, '', text]),
    '',
  ].join('\n');
}

// The notices file the packages install: the renderer's, written by its build, the crates' and Git's.
if (import.meta.main) {
  const renderer = await readFile('out/tauri/THIRD_PARTY_NOTICES.txt', 'utf8');
  const crates = await crateNotices();
  await mkdir('out/notices', { recursive: true });
  // Only the Windows installer brings Git (`package-tauri.ts`).
  const git = process.platform === 'win32' ? `\n\n${minGitNotice}` : '';
  await writeFile('out/notices/THIRD_PARTY_NOTICES.txt', `${renderer}\n\n${crates}${git}`);
}

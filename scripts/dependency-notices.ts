import { execFile } from 'node:child_process';
import { mkdir, readFile, readdir, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { promisify } from 'node:util';
import type { Plugin } from 'vite';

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

interface CargoMetadata {
  packages: {
    id: string;
    name: string;
    version: string;
    license: string | null;
    license_file: string | null;
    repository: string | null;
    source: string | null;
  }[];
  resolve: {
    root: string;
    nodes: { id: string; deps: { pkg: string; dep_kinds: { kind: string | null }[] }[] }[];
  };
}

/** The crates linked into the application for this machine's target; build and test tools are left out. */
async function crateNotices(): Promise<string> {
  const execute = promisify(execFile);
  const options = { cwd: 'src-tauri', maxBuffer: 256 * 1024 * 1024 };
  const host = /^host: (\S+)$/mu.exec((await execute('rustc', ['-vV'], options)).stdout)?.[1];
  if (!host) throw new Error('rustc did not name its host target.');
  const { stdout } = await execute(
    'cargo',
    ['metadata', '--format-version', '1', '--locked', '--filter-platform', host],
    options,
  );
  const { packages, resolve } = JSON.parse(stdout) as CargoMetadata;
  const nodes = new Map(resolve.nodes.map((node) => [node.id, node]));
  const shipped = new Set([resolve.root]);
  // A set visits what is added to it while it is walked.
  for (const id of shipped)
    for (const dependency of nodes.get(id)?.deps ?? [])
      if (dependency.dep_kinds.some(({ kind }) => kind === null)) shipped.add(dependency.pkg);
  const lines = packages
    // The workspace's own crates have no source.
    .filter((entry) => shipped.has(entry.id) && entry.source !== null)
    .map((entry) => {
      const license = entry.license ?? (entry.license_file && `see ${entry.license_file}`);
      if (!license) throw new Error(`Missing license for the crate ${entry.name}.`);
      return `${entry.name} ${entry.version} (${license})${entry.repository ? ` ${entry.repository}` : ''}`;
    })
    .sort();
  return ['Git Workbench — bundled Rust crates', '', ...lines, ''].join('\n');
}

// The notices file the packages install: the renderer's, written by its build, and the crates'.
if (import.meta.main) {
  const renderer = await readFile('out/tauri/THIRD_PARTY_NOTICES.txt', 'utf8');
  const crates = await crateNotices();
  await mkdir('out/notices', { recursive: true });
  await writeFile('out/notices/THIRD_PARTY_NOTICES.txt', `${renderer}\n\n${crates}`);
}

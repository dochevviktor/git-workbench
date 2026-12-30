import { spawn } from 'node:child_process';
import { createWriteStream } from 'node:fs';
import { mkdir, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';

const commands: Record<string, string[]> = {
  install: ['ci'],
  capabilities: ['run', 'test:capabilities'],
  check: ['run', 'check'],
  'rust-lint': ['run', 'lint:rust'],
  'rust-test': ['run', 'test:rust'],
  contract: ['run', 'test:contract'],
  // CI checks types in `check`. A local package run keeps that prerequisite; the workflow requires
  // every job for a release.
  package: ['run', 'package:bundle'],
  desktop: ['run', 'test:e2e'],
  'package-smoke': ['run', 'test:package'],
};
const name = process.argv[2] ?? '';
const args = commands[name];
const npm = process.env.npm_execpath;
if (!args || !npm) throw new Error('Run npm run ci:step -- <known step>.');
const directory = resolve(process.env.CI_REPORT_DIR ?? 'test-results/ci');
await mkdir(directory, { recursive: true });
const log = createWriteStream(join(directory, `${name}.log`));
const startedAt = new Date().toISOString();
const started = Date.now();
const child = spawn(process.execPath, [npm, ...args], {
  stdio: ['ignore', 'pipe', 'pipe'],
  windowsHide: true,
  env: { ...process.env, CI_REPORT_DIR: directory, CI_REPORT_GROUP: name },
});
child.stdout.on('data', (data: Buffer) => {
  process.stdout.write(data);
  log.write(data);
});
child.stderr.on('data', (data: Buffer) => {
  process.stderr.write(data);
  log.write(data);
});
const result = await new Promise<{ exitCode: number | null; signal: NodeJS.Signals | null }>((done) => {
  child.on('error', (error) => {
    log.write(`${error.message}\n`);
    console.error(error.message);
  });
  child.on('close', (exitCode, signal) => done({ exitCode, signal }));
});
await new Promise<void>((done, reject) => {
  log.on('error', reject);
  log.end(done);
});
await writeFile(
  join(directory, `${name}.step.json`),
  JSON.stringify(
    {
      name,
      startedAt,
      durationMs: Date.now() - started,
      ...result,
    },
    null,
    2,
  ),
);
process.exitCode = result.exitCode ?? 1;

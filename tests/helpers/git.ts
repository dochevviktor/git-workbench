/**
 * Git for the fixture repositories of tests.
 *
 * It has the calls tests used of the Electron backend's `GitRunner` (`src/backend/git/runner`),
 * and nothing of the application in it: it survives the removal of that backend. Fixtures live in
 * temporary directories; nothing here may be pointed at the working repository.
 */

import { spawn } from 'node:child_process';
import { constants } from 'node:fs';
import { access } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { delimiter, isAbsolute, join } from 'node:path';

export interface GitResult {
  readonly stdout: string;
  readonly stderr: string;
  readonly exitCode: number;
  readonly signal: NodeJS.Signals | null;
}

export interface GitRunOptions {
  readonly cwd: string;
  readonly stdin?: string | Uint8Array;
  readonly timeoutMs?: number;
  /** `base64` for output that is not text, such as a binary patch. */
  readonly stdoutEncoding?: 'utf8' | 'base64';
  /** Stops the command. */
  readonly signal?: AbortSignal | undefined;
  /** Added to the environment of this command. */
  readonly env?: NodeJS.ProcessEnv;
}

export class GitCommandError extends Error {
  readonly args: readonly string[];
  readonly result: GitResult;

  constructor(args: readonly string[], result: GitResult) {
    super(
      `git ${args.join(' ')} ended with ${result.signal ?? `status ${result.exitCode}`}${result.stderr ? `: ${result.stderr.trim()}` : ''}`,
    );
    this.name = 'GitCommandError';
    this.args = args;
    this.result = result;
  }
}

/** Variables that would point a command at another repository than its working directory. */
const inherited = [
  'GIT_DIR',
  'GIT_WORK_TREE',
  'GIT_COMMON_DIR',
  'GIT_INDEX_FILE',
  'GIT_OBJECT_DIRECTORY',
  'GIT_ALTERNATE_OBJECT_DIRECTORIES',
  'GIT_CEILING_DIRECTORIES',
  'GIT_PREFIX',
  'GIT_NAMESPACE',
];

function environment(extra: NodeJS.ProcessEnv = {}): NodeJS.ProcessEnv {
  const result: NodeJS.ProcessEnv = { ...process.env };
  for (const name of inherited) delete result[name];
  for (const name of Object.keys(result))
    if (/^(?:GIT_TRACE|GIT_CONFIG_(?:KEY|VALUE)_)/u.test(name)) delete result[name];
  delete result.GIT_CONFIG_COUNT;
  return {
    ...result,
    GIT_TERMINAL_PROMPT: '0',
    GIT_OPTIONAL_LOCKS: '0',
    GIT_PAGER: 'cat',
    GIT_EDITOR: ':',
    LC_ALL: 'C',
    ...extra,
  };
}

/**
 * What a shared fixture needs of Git. {@link GitRunner} is the default; the unit tests of the
 * TypeScript reference backend hand that backend's own runner to the same fixtures.
 */
export interface FixtureGit {
  run(args: readonly string[], options: GitRunOptions): Promise<GitResult>;
}

export class GitRunner implements FixtureGit {
  private readonly executable: string;

  constructor(options: { executable?: string } = {}) {
    this.executable = options.executable ?? process.env.GIT_EXECUTABLE ?? 'git';
  }

  /** Runs one Git command. A command that does not end with status 0 rejects with {@link GitCommandError}. */
  run(args: readonly string[], options: GitRunOptions): Promise<GitResult> {
    return new Promise((done, failed) => {
      const child = spawn(this.executable, [...args], {
        cwd: options.cwd,
        env: environment(options.env),
        stdio: ['pipe', 'pipe', 'pipe'],
        windowsHide: true,
        ...(options.signal ? { signal: options.signal, killSignal: 'SIGKILL' } : {}),
      });
      const stdout: Buffer[] = [];
      const stderr: Buffer[] = [];
      child.stdout.on('data', (chunk: Buffer) => stdout.push(chunk));
      child.stderr.on('data', (chunk: Buffer) => stderr.push(chunk));
      const timer = setTimeout(() => child.kill('SIGKILL'), options.timeoutMs ?? 30_000);
      child.once('error', (error) => {
        clearTimeout(timer);
        failed(error);
      });
      child.once('close', (exitCode, signal) => {
        clearTimeout(timer);
        const result: GitResult = {
          stdout: Buffer.concat(stdout).toString(options.stdoutEncoding ?? 'utf8'),
          stderr: Buffer.concat(stderr).toString('utf8'),
          exitCode: exitCode ?? -1,
          signal,
        };
        if (exitCode === 0) done(result);
        else failed(new GitCommandError(args, result));
      });
      // A command that ends before it read its input closes the pipe: that is its business.
      child.stdin.on('error', () => undefined);
      child.stdin.end(options.stdin ?? '');
    });
  }

  /** The absolute path of the program. */
  async executablePath(): Promise<string> {
    if (isAbsolute(this.executable)) return this.executable;
    for (const directory of (process.env.PATH ?? '').split(delimiter)) {
      const candidate = join(
        directory,
        process.platform === 'win32' ? `${this.executable}.exe` : this.executable,
      );
      if (
        await access(candidate, constants.X_OK).then(
          () => true,
          () => false,
        )
      )
        return candidate;
    }
    throw new Error(`${this.executable} is not on PATH.`);
  }

  async version(): Promise<string> {
    return (await this.run(['--version'], { cwd: tmpdir(), timeoutMs: 5000 })).stdout.trim();
  }
}

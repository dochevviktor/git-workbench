/**
 * Runs the end-to-end tests that drive the Tauri build, headless:
 *
 *   npm run test:e2e:tauri [-- [--no-build] <Playwright arguments>]
 *
 * 1. builds the renderer for Tauri (`npm run build:renderer`, into out/tauri);
 * 2. builds the application in production mode with the `e2e` feature of the shell, into
 *    src-tauri/target/e2e, apart from the builds that are shipped;
 * 3. checks that the binary is that test build;
 * 4. runs Playwright with GW_E2E_TARGET=tauri: the files of tests/e2e/tauri and the driver's own
 *    conformance test, one line per test.
 *
 * Nothing opens on the desktop of this session: every application runs on a private headless
 * compositor with its own session bus (tests/e2e/support/headless-desktop.ts). A failed test keeps
 * a picture and the document of every window, the windows' consoles, the requests the backend
 * refused and the application's output under test-results/.
 *
 * `--no-build` skips 1 and 2. GW_E2E_TAURI_BINARY names another binary (then nothing is built).
 * GW_TEST_GIT_LFS_DIR names a directory with `git-lfs` where it is not installed.
 */

import { spawnSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import { delimiter, join, resolve } from 'node:path';
import { webKitWebDriver } from '../tests/e2e/support/headless-desktop.ts';

const repository = resolve(import.meta.dirname, '..');
const targetDirectory = join(repository, 'src-tauri/target/e2e');
const marker = 'git-workbench-e2e-control';

function step(
  title: string,
  command: string,
  args: string[],
  options: { cwd?: string; env?: NodeJS.ProcessEnv } = {},
): void {
  console.log(`\n> ${title}`);
  const result = spawnSync(command, args, {
    cwd: options.cwd ?? repository,
    env: options.env ?? process.env,
    stdio: 'inherit',
    shell: process.platform === 'win32',
  });
  if (result.error) throw result.error;
  if (result.status !== 0) {
    console.error(`${title} failed (${result.signal ?? `status ${result.status}`}).`);
    process.exit(result.status ?? 1);
  }
}

const given = process.argv.slice(2);
const build = !given.includes('--no-build') && !process.env.GW_E2E_TAURI_BINARY;
const playwrightArguments = given.filter((argument) => argument !== '--no-build');

if (process.platform !== 'linux') {
  console.error(
    'The Tauri end-to-end driver is implemented for Linux (WebKitGTK through WebKitWebDriver). ' +
      'See tests/e2e/support/webdriver.ts for the seam of the other systems.',
  );
  process.exit(1);
}
if (!existsSync(webKitWebDriver)) {
  console.error(
    `${webKitWebDriver} is missing: install the WebDriver server of WebKitGTK (webkit2gtk-driver).`,
  );
  process.exit(1);
}

if (build) {
  step('Renderer for Tauri', 'npm', ['run', 'build:renderer']);
  // From inside the repository, so that its cargo configuration applies.
  step(
    'Application with the end-to-end control channel',
    'cargo',
    ['build', '-p', 'git-workbench', '--features', 'tauri/custom-protocol,e2e'],
    {
      cwd: join(repository, 'src-tauri'),
      env: { ...process.env, CARGO_TARGET_DIR: targetDirectory },
    },
  );
}

const binary = process.env.GW_E2E_TAURI_BINARY ?? join(targetDirectory, 'debug/git-workbench');
if (!existsSync(binary)) {
  console.error(`${binary} is missing: run without --no-build.`);
  process.exit(1);
}
if (!readFileSync(binary).includes(marker)) {
  console.error(
    `${binary} was built without the \`e2e\` feature: the tests cannot script it. Run without --no-build.`,
  );
  process.exit(1);
}

// The directory the Rust tests take Git LFS from where it is not installed. Git, the tests and the
// application find `git lfs` on the search path.
const lfs = process.env.GW_TEST_GIT_LFS_DIR;
const searchPath = lfs ? { PATH: [lfs, process.env.PATH].filter(Boolean).join(delimiter) } : {};

step(
  'End-to-end tests against the Tauri build',
  process.execPath,
  [join(repository, 'node_modules/@playwright/test/cli.js'), 'test', ...playwrightArguments],
  { env: { ...process.env, ...searchPath, GW_E2E_TARGET: 'tauri', GW_E2E_TAURI_BINARY: binary } },
);

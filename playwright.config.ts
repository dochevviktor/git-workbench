import { defineConfig } from '@playwright/test';
import { join } from 'node:path';
import type { Target } from './tests/e2e/support';
import { isolateTestGitConfiguration } from './tests/test-environment';

isolateTestGitConfiguration();
const reports = process.env.CI_REPORT_DIR;
const group = process.env.CI_REPORT_GROUP ?? 'desktop';

// Two applications. Without GW_E2E_TARGET the suite drives Electron, as it always has, and leaves
// out tests/e2e/tauri. `npm run test:e2e:tauri` sets GW_E2E_TARGET=tauri and drives the Tauri build
// with the files ported so far: those of tests/e2e/tauri, each the port of the file of the same
// name one directory up, and the driver's own conformance test.
const target: Target = process.env.GW_E2E_TARGET === 'tauri' ? 'tauri' : 'electron';
const forTauri = ['tauri/**/*.test.ts', 'driver-conformance.test.ts'];

export default defineConfig<object, { target: Target }>({
  testDir: './tests/e2e',
  fullyParallel: false,
  workers: 1,
  // One launch walks the whole local workflow, from opening a repository to committing.
  timeout: 90_000,
  expect: { timeout: process.platform === 'win32' ? 15000 : 5000 },
  ...(reports ? { outputDir: 'test-results/desktop' } : {}),
  reporter: reports
    ? [
        ['list'],
        ['json', { outputFile: join(reports, `playwright-${group}.json`) }],
        ['html', { outputFolder: join(reports, `playwright-${group}`), open: 'never' }],
      ]
    : 'list',
  // Traces are Playwright's record of its own browser; the Tauri driver keeps its evidence itself.
  use: { trace: target === 'tauri' ? 'off' : 'retain-on-failure' },
  projects: [
    {
      name: target,
      use: { target },
      ...(target === 'tauri' ? { testMatch: forTauri } : { testIgnore: forTauri }),
    },
  ],
});

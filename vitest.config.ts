import { defineConfig } from 'vitest/config';
import { isolateTestGitConfiguration } from './tests/test-environment';

isolateTestGitConfiguration();

export default defineConfig({
  test: {
    environment: 'node',
    include: ['tests/unit/**/*.test.ts'],
    clearMocks: true,
    // Scale budgets must not compete with another unit-test worker for CPU or memory.
    maxWorkers:
      process.env.HISTORY_BENCHMARK === '1' ||
      process.env.P14_BENCHMARK === '1' ||
      process.env.DIFF_BENCHMARK === '1' ||
      process.env.RENDERER_BENCHMARK === '1'
        ? 1
        : 2,
    ...(process.env.CI_REPORT_DIR
      ? {
          reporters: ['default', 'json', 'junit'],
          outputFile: {
            json: `${process.env.CI_REPORT_DIR}/vitest.json`,
            junit: `${process.env.CI_REPORT_DIR}/vitest.xml`,
          },
        }
      : {}),
    expect: { poll: { timeout: process.platform === 'win32' ? 15000 : 5000 } },
    ...(process.platform === 'win32' ? { testTimeout: 30000, hookTimeout: 30000 } : {}),
  },
});

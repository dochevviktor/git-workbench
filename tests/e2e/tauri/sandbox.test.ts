// The Tauri port of tests/e2e/sandbox.test.ts. Electron's command-line switches and process
// metrics have no counterpart; what the kernel says about the process that runs the page, and
// what the page can reach, are asserted as before.
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { expect, launch, test } from '../support';

// AppRun's disabling flag is Linux-specific.
const launches = process.platform === 'linux' ? ['native', 'AppImage disabling flag'] : ['native'];
for (const variant of launches)
  test(`enforces the renderer sandbox (${variant})`, async () => {
    const profile = await mkdtemp(join(tmpdir(), 'workbench-sandbox-'));
    const app = await launch({
      profile,
      args: variant === 'AppImage disabling flag' ? ['--no-sandbox'] : [],
    });
    try {
      const page = await app.firstWindow();
      await expect(page.locator('.app')).toHaveAttribute('data-desktop-status', 'connected');
      expect(
        await page.evaluate(() => ['require', 'process', 'ipcRenderer'].some((key) => key in window)),
      ).toBe(false);
      if (process.platform === 'linux') {
        const renderers = app.tauri.webProcesses();
        expect(renderers).toHaveLength(1);
        const status = await readFile(`/proc/${renderers[0]}/status`, 'utf8');
        test.info().annotations.push({
          type: 'web process',
          description: (status.match(/^(?:NoNewPrivs|Seccomp):.*$/gmu) ?? [])
            .join(', ')
            .replace(/\s+/gu, ' '),
        });
        expect(status).toMatch(/^NoNewPrivs:\s+1$/mu);
        expect(status).toMatch(/^Seccomp:\s+2$/mu);
      }
    } finally {
      await app.close();
      await rm(profile, { recursive: true, force: true });
    }
  });

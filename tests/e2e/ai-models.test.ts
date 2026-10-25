import { join } from 'node:path';
import { _electron as electron, expect, test } from '@playwright/test';
import { statisticsFixture } from '../statistics-fixture';
import { chooseCommand } from './choose-command';
import { launchOptions } from './launch-options';

type ModelDiscoveryState = {
  models: string[];
  failure: boolean;
  hold: boolean;
  aborted: boolean;
  release?: () => void;
  requests: { url: string; method: string; body: string | null }[];
};

test('Ollama discovers local models explicitly and handles refreshed, empty, failed and cancelled lists', async () => {
  const f = await statisticsFixture();
  let app: Awaited<ReturnType<typeof electron.launch>> | undefined;
  try {
    const env = Object.fromEntries(
      Object.entries(process.env).filter(
        ([name, value]) => value !== undefined && !['DISPLAY', 'WAYLAND_DISPLAY'].includes(name),
      ),
    ) as Record<string, string>;
    env.ELECTRON_RENDERER_URL = '';
    app = await electron.launch(launchOptions(join(f.root, 'profile'), env));
    await app.evaluate(() => {
      const state = globalThis as unknown as ModelDiscoveryState;
      state.models = ['local-small:latest', 'local-large:latest'];
      state.failure = false;
      state.hold = false;
      state.aborted = false;
      state.requests = [];
      globalThis.fetch = async (url, init) => {
        state.requests.push({
          url: String(url),
          method: init?.method ?? 'GET',
          body: init?.body ? String(init.body) : null,
        });
        if (String(url) !== 'http://127.0.0.1:11434/api/tags') throw new Error('Unexpected network request');
        if (state.hold) {
          // A late transport response must not repopulate a closed/reopened dialog.
          await new Promise<void>((resolve) => {
            state.release = resolve;
            init?.signal?.addEventListener(
              'abort',
              () => {
                state.aborted = true;
              },
              { once: true },
            );
          });
        }
        if (state.failure) return new Response('must-not-leak-provider-secret', { status: 503 });
        return Response.json({ models: state.models.map((name) => ({ name })) });
      };
    });
    const page = await app.firstWindow();
    await expect(page.locator('.app')).toHaveAttribute('data-desktop-status', 'connected');
    await chooseCommand(page, 'AI Integration…');
    const settings = page.getByRole('dialog', { name: 'AI Integration', exact: true });
    const model = settings.getByRole('combobox', { name: 'AI model', exact: true });
    const enable = settings.getByRole('button', { name: 'Enable for this session', exact: true });
    const connect = settings.getByRole('button', { name: 'Connect to Ollama', exact: true });
    const refresh = settings.getByRole('button', { name: 'Refresh models', exact: true });
    await settings.getByLabel('AI model').fill('account-model');
    await settings.getByLabel('AI provider').selectOption('ollama');
    await expect(model).toBeDisabled();
    await expect(model).toHaveValue('');
    await expect(enable).toBeDisabled();
    expect(await app.evaluate(() => (globalThis as unknown as ModelDiscoveryState).requests)).toEqual([]);
    await connect.click();
    await expect(model).toBeEnabled();
    await expect(model).toHaveValue('');
    await expect(enable).toBeDisabled();
    await expect(model.getByRole('option', { name: 'local-small:latest', exact: true })).toHaveCount(1);
    await expect(model.getByRole('option', { name: 'local-large:latest', exact: true })).toHaveCount(1);
    await model.selectOption('local-small:latest');
    await expect(enable).toBeEnabled();
    await page.screenshot({ path: test.info().outputPath('ollama-models-light.png') });
    await refresh.click();
    await expect(model).toBeEnabled();
    await expect(model).toHaveValue('local-small:latest');
    await expect(enable).toBeEnabled();
    await enable.click();
    await expect(settings).toContainText('Enabled for this session');
    const save = settings.getByRole('button', { name: 'Save settings', exact: true });
    await app.evaluate(() => {
      (globalThis as unknown as ModelDiscoveryState).models = ['local-new:latest'];
    });
    await refresh.click();
    await expect(model).toBeEnabled();
    await expect(model).toHaveValue('');
    await expect(save).toBeDisabled();
    await expect(model.getByRole('option', { name: 'local-small:latest', exact: true })).toHaveCount(0);
    await model.selectOption('local-new:latest');
    await expect(save).toBeEnabled();
    await app.evaluate(() => {
      (globalThis as unknown as ModelDiscoveryState).failure = true;
    });
    await refresh.click();
    await expect(settings.getByRole('alert')).toContainText('Ollama');
    await expect(settings).not.toContainText('must-not-leak-provider-secret');
    await expect(save).toBeDisabled();
    await app.evaluate(() => {
      const state = globalThis as unknown as ModelDiscoveryState;
      state.failure = false;
      state.models = [];
    });
    await settings.getByRole('button', { name: /^(Connect to Ollama|Refresh models)$/u }).click();
    await expect(settings).toContainText('No local models found');
    await expect(save).toBeDisabled();
    await expect(model.getByRole('option', { name: 'local-new:latest', exact: true })).toHaveCount(0);
    await app.evaluate(() => {
      (globalThis as unknown as ModelDiscoveryState).models = ['local-small:latest', 'local-new:latest'];
    });
    await settings.getByRole('button', { name: /^(Connect to Ollama|Refresh models)$/u }).click();
    await expect(model).toBeEnabled();
    await model.selectOption('local-new:latest');
    await page.evaluate(() => {
      document.documentElement.style.colorScheme = 'dark';
    });
    await page.screenshot({ path: test.info().outputPath('ollama-models-dark.png') });
    await page.setViewportSize({ width: 720, height: 680 });
    await expect(model).toBeInViewport();
    await expect(refresh).toBeInViewport();
    await expect(settings.getByRole('button', { name: 'Close', exact: true })).toBeInViewport();
    await page.screenshot({ path: test.info().outputPath('ollama-models-narrow-dark.png') });
    await settings.getByLabel('AI provider').selectOption('codex');
    await expect(model).toHaveCount(0);
    const manualModel = settings.getByRole('textbox', { name: 'AI model', exact: true });
    await expect(manualModel).toHaveValue('');
    await manualModel.fill('cli-model');
    await settings.getByLabel('AI provider').selectOption('ollama');
    await expect(model).toBeDisabled();
    await expect(model).toHaveValue('local-small:latest');
    await expect(save).toBeDisabled();
    await expect(connect).toBeEnabled();
    await expect(model.getByRole('option', { name: 'local-new:latest', exact: true })).toHaveCount(0);
    await app.evaluate(() => {
      (globalThis as unknown as ModelDiscoveryState).hold = true;
    });
    await connect.click();
    await expect
      .poll(async () => app!.evaluate(() => Boolean((globalThis as unknown as ModelDiscoveryState).release)))
      .toBe(true);
    await settings.getByRole('button', { name: 'Close', exact: true }).click();
    await expect(settings).toHaveCount(0);
    await expect
      .poll(async () => app!.evaluate(() => (globalThis as unknown as ModelDiscoveryState).aborted))
      .toBe(true);
    await chooseCommand(page, 'AI Integration…');
    await expect(model).toBeDisabled();
    await expect(model).toHaveValue('local-small:latest');
    await expect(save).toBeDisabled();
    await expect(connect).toBeEnabled();
    await app.evaluate(() => {
      const state = globalThis as unknown as ModelDiscoveryState;
      state.hold = false;
      state.release?.();
    });
    await expect(model).toBeDisabled();
    await expect(connect).toBeEnabled();
    await expect(model.getByRole('option', { name: 'local-new:latest', exact: true })).toHaveCount(0);
    await connect.click();
    await expect(model).toBeEnabled();
    await expect(model).toHaveValue('local-small:latest');
    await expect(save).toBeEnabled();
    const requests = await app.evaluate(() => (globalThis as unknown as ModelDiscoveryState).requests);
    expect(requests.length).toBeGreaterThan(0);
    for (const request of requests)
      expect(request).toEqual({ url: 'http://127.0.0.1:11434/api/tags', method: 'GET', body: null });
  } finally {
    await app?.evaluate(() => (globalThis as unknown as ModelDiscoveryState).release?.());
    await app?.close();
    await f.cleanup();
  }
});

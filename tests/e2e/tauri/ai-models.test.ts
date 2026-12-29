// The Tauri port of tests/e2e/ai-models.test.ts: the same steps and assertions. Ollama is a function of
// this test behind the loopback route of the test build (`fakeHttp`).
import { join } from 'node:path';
import { expect, fakeHttp, test } from '../support';
import type { Application } from '../support';
import { statisticsFixture } from '../../statistics-fixture';
import { chooseCommand } from '../choose-command';
import { start } from './fixture';

test('Ollama discovers local models explicitly and handles refreshed, empty, failed and cancelled lists', async () => {
  const f = await statisticsFixture();
  let app: Application | undefined;
  const ollama = {
    models: ['local-small:latest', 'local-large:latest'],
    failure: false,
    hold: false,
    aborted: false,
    release: undefined as (() => void) | undefined,
  };
  try {
    const launched = await start(join(f.root, 'profile'));
    app = launched.app;
    const page = launched.page;
    const http = await fakeHttp(app, async ({ url, signal }) => {
      if (url.href !== 'http://127.0.0.1:11434/api/tags') throw new Error('Unexpected network request');
      if (ollama.hold) {
        // A late transport response must not repopulate a closed/reopened dialog.
        await new Promise<void>((resolve) => {
          ollama.release = resolve;
          signal.addEventListener(
            'abort',
            () => {
              ollama.aborted = true;
            },
            { once: true },
          );
        });
      }
      if (ollama.failure) return new Response('must-not-leak-provider-secret', { status: 503 });
      return Response.json({ models: ollama.models.map((name) => ({ name })) });
    });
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
    expect(http.requests).toEqual([]);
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
    ollama.models = ['local-new:latest'];
    await refresh.click();
    await expect(model).toBeEnabled();
    await expect(model).toHaveValue('');
    await expect(save).toBeDisabled();
    await expect(model.getByRole('option', { name: 'local-small:latest', exact: true })).toHaveCount(0);
    await model.selectOption('local-new:latest');
    await expect(save).toBeEnabled();
    ollama.failure = true;
    await refresh.click();
    await expect(settings.getByRole('alert')).toContainText('Ollama');
    await expect(settings).not.toContainText('must-not-leak-provider-secret');
    await expect(save).toBeDisabled();
    ollama.failure = false;
    ollama.models = [];
    await settings.getByRole('button', { name: /^(Connect to Ollama|Refresh models)$/u }).click();
    await expect(settings).toContainText('No local models found');
    await expect(save).toBeDisabled();
    await expect(model.getByRole('option', { name: 'local-new:latest', exact: true })).toHaveCount(0);
    ollama.models = ['local-small:latest', 'local-new:latest'];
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
    ollama.hold = true;
    await connect.click();
    await expect.poll(() => Boolean(ollama.release)).toBe(true);
    await settings.getByRole('button', { name: 'Close', exact: true }).click();
    await expect(settings).toHaveCount(0);
    await expect.poll(() => ollama.aborted).toBe(true);
    await chooseCommand(page, 'AI Integration…');
    await expect(model).toBeDisabled();
    await expect(model).toHaveValue('local-small:latest');
    await expect(save).toBeDisabled();
    await expect(connect).toBeEnabled();
    ollama.hold = false;
    ollama.release?.();
    await expect(model).toBeDisabled();
    await expect(connect).toBeEnabled();
    await expect(model.getByRole('option', { name: 'local-new:latest', exact: true })).toHaveCount(0);
    await connect.click();
    await expect(model).toBeEnabled();
    await expect(model).toHaveValue('local-small:latest');
    await expect(save).toBeEnabled();
    expect(http.requests.length).toBeGreaterThan(0);
    for (const request of http.requests)
      expect(request).toEqual({ url: 'http://127.0.0.1:11434/api/tags', method: 'GET', body: null });
  } finally {
    ollama.release?.();
    await app?.close();
    await f.cleanup();
  }
});

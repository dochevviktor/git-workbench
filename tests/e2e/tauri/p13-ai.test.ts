// The Tauri port of tests/e2e/p13-ai.test.ts: the same steps and assertions. Ollama is a function of this
// test behind the loopback route of the test build (`fakeHttp`); file pickers are answered by its script.
import { chmod, copyFile, readFile, writeFile } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { expect, fakeHttp, test } from '../support';
import type { Application } from '../support';
import { statisticsFixture } from '../../statistics-fixture';
import { openTrustedFixture } from '../trusted-fixture';
import { chooseCommand } from '../choose-command';
import { start } from './fixture';

test('P13 saved prompts, local generation, root amend and installed agent adapters stay explicit and read-only', async () => {
  const f = await statisticsFixture();
  let app: Application | undefined;
  try {
    await writeFile(join(f.cwd, 'initial.txt'), 'initial committed content\n');
    await f.commit('Initial subject', '2025-01-01T00:00:00Z');
    const beforeRefs = await f.run('show-ref');
    const beforeIndex = await readFile(join(f.cwd, '.git/index'));
    const executable = join(f.root, 'fake-agent.ts');
    await copyFile(resolve('tests/fixtures/ai-agent.ts'), executable);
    await chmod(executable, 0o700);
    const key = join(f.root, 'key.txt');
    await writeFile(key, 'synthetic-cursor-api-key');
    const launch = async () => {
      const { app, page } = await start(join(f.root, 'profile'));
      await app.desktop.scriptDialogs([
        { kind: 'open', titleIncludes: 'executable', answer: { paths: [executable] } },
        { kind: 'open', answer: { paths: [key] } },
      ]);
      const http = await fakeHttp(app, ({ url }) => {
        if (url.href === 'http://127.0.0.1:11434/api/tags')
          return Response.json({ models: [{ name: 'local-test' }] });
        if (url.href === 'http://127.0.0.1:11434/api/show')
          return Response.json({ details: { family: 'local' } });
        if (url.href !== 'http://127.0.0.1:11434/api/chat') throw new Error('Unexpected network request');
        return Response.json({
          done: true,
          message: { role: 'assistant', content: 'Local amended message' },
        });
      });
      return { instance: app, page, http };
    };
    let launched = await launch();
    app = launched.instance;
    let page = launched.page;
    const menu = (item: string) => chooseCommand(page, item);
    await menu('AI Integration…');
    let settings = page.getByRole('dialog', { name: 'AI Integration', exact: true });
    await settings.getByLabel('AI provider').selectOption('ollama');
    await expect(settings.getByRole('combobox', { name: 'AI model', exact: true })).toBeDisabled();
    await settings.getByRole('button', { name: 'Connect to Ollama', exact: true }).click();
    await expect(settings.getByRole('combobox', { name: 'AI model', exact: true })).toBeEnabled();
    await settings.getByLabel('AI model').selectOption('local-test');
    await settings.getByRole('checkbox', { name: 'Remember model, executable and requests' }).check();
    await settings.getByRole('button', { name: 'Default requests', exact: true }).click();
    await settings.getByLabel('Commit message request').fill('Use a short imperative subject.');
    await settings.getByLabel('Code review request').fill('Focus on concurrency errors.');
    await settings.getByRole('button', { name: 'Enable for this session' }).click();
    await expect(settings).toContainText('Enabled for this session');
    await page.screenshot({ path: test.info().outputPath('p13-ai-prompts-light.png') });
    await settings.getByRole('button', { name: 'Close', exact: true }).click();
    const opened = await page.evaluate(openTrustedFixture, f.cwd);
    if (!opened.ok) throw new Error(opened.error.message);
    await page.reload();
    await page.getByRole('button', { name: /^Local Changes/u }).click();
    await page.getByTestId('commit-amend').check();
    await expect(page.getByTestId('commit-subject')).toHaveValue('Initial subject');
    await page.getByRole('button', { name: 'Commit options' }).click();
    await page.getByRole('menuitem', { name: 'Generate Message…' }).click();
    const generated = page.getByRole('dialog', { name: 'Generate Commit Message', exact: true });
    await generated.getByRole('button', { name: 'Preview material' }).click();
    await expect(generated.getByLabel('Material to send')).toContainText('+initial committed content');
    await expect(generated).toContainText('index against empty tree');
    expect(launched.http.requests).toEqual([
      { url: 'http://127.0.0.1:11434/api/tags', method: 'GET', body: null },
    ]);
    await generated.getByText('Instructions sent to Ollama').click();
    await expect(generated).toContainText('Use a short imperative subject.');
    await generated.getByRole('checkbox', { name: /I reviewed this material/u }).check();
    await generated.getByRole('button', { name: 'Send to Ollama' }).click();
    await expect(generated.getByLabel('AI result')).toHaveValue('Local amended message');
    await generated.getByRole('button', { name: 'Replace commit draft' }).click();
    await expect(page.getByTestId('commit-subject')).toHaveValue('Local amended message');
    expect(await f.run('show-ref')).toBe(beforeRefs);
    await app.close();
    app = undefined;
    launched = await launch();
    app = launched.instance;
    page = launched.page;
    await menu('AI Integration…');
    settings = page.getByRole('dialog', { name: 'AI Integration', exact: true });
    await expect(settings.getByLabel('AI provider')).toHaveValue('ollama');
    await expect(settings.getByLabel('AI model')).toHaveValue('local-test');
    await expect(settings.getByRole('combobox', { name: 'AI model', exact: true })).toBeDisabled();
    await expect(settings.getByRole('button', { name: 'Enable for this session' })).toBeDisabled();
    await expect(settings.getByRole('button', { name: 'Connect to Ollama' })).toBeEnabled();
    await expect(settings).toContainText('Disabled');
    await settings.getByRole('button', { name: 'Default requests', exact: true }).click();
    await expect(settings.getByLabel('Commit message request')).toHaveValue(
      'Use a short imperative subject.',
    );
    await expect(settings.getByLabel('Code review request')).toHaveValue('Focus on concurrency errors.');
    expect(launched.http.requests).toHaveLength(0);
    await settings.getByRole('button', { name: 'Provider', exact: true }).click();
    for (const [provider, label] of [
      ['claude', 'Claude Code'],
      ['codex', 'Codex'],
      ['cursor', 'Cursor'],
    ] as const) {
      await settings.getByLabel('AI provider').selectOption(provider);
      await settings.getByLabel('AI model').fill('ui-test');
      await settings
        .getByRole('button', {
          name: provider === 'cursor' ? 'Select key file and enable…' : 'Select executable and enable…',
        })
        .click();
      await expect(settings).toContainText('Enabled for this session');
      await settings.getByRole('button', { name: 'Close', exact: true }).click();
      await page.getByRole('button', { name: /^Local Changes/u }).click();
      await page.getByTestId('commit-amend').check();
      await page.getByRole('button', { name: 'Commit options' }).click();
      await page.getByRole('menuitem', { name: 'Generate Message…' }).click();
      const request = page.getByRole('dialog', { name: 'Generate Commit Message', exact: true });
      await request.getByRole('button', { name: 'Preview material' }).click();
      await request.getByRole('checkbox', { name: /I reviewed this material/u }).check();
      await request.getByRole('button', { name: `Send to ${label}` }).click();
      await expect(request.getByLabel('AI result')).toHaveValue('Draft from approved material');
      await request.getByRole('button', { name: 'Close', exact: true }).click();
      await menu('AI Integration…');
    }
    await page.evaluate(() => {
      document.documentElement.style.colorScheme = 'dark';
    });
    await page.setViewportSize({ width: 720, height: 680 });
    await page.screenshot({ path: test.info().outputPath('p13-ai-agent-narrow-dark.png') });
    await settings.getByRole('button', { name: 'Disable and forget key' }).click();
    await expect(settings).toContainText('Disabled');
    expect(await f.run('show-ref')).toBe(beforeRefs);
    expect(await readFile(join(f.cwd, '.git/index'))).toEqual(beforeIndex);
    expect(await f.run('status', '--porcelain')).toBe('');
  } finally {
    await app?.close();
    await f.cleanup();
  }
});

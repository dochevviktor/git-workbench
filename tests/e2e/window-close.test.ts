// The windows are closed and the application is quit over the control channel of the test build. A
// panic would show in the output of the application.
import { join } from 'node:path';
import { expect, test } from './support';
import type { Application } from './support';
import { operationFixture } from '../operation-fixture';
import { start } from './fixture';

for (const route of ['titlebar', 'native', 'quit'] as const) {
  test(`closing through ${route} releases inspectors and exits without error dialogs`, async () => {
    const fixture = await operationFixture();
    let application: Application | undefined;
    try {
      const launched = await start(join(fixture.root, 'profile'));
      application = launched.app;
      const page = launched.page;
      const { control, desktop, tauri } = application;
      // A panic or an error of the process, whichever window it belongs to.
      const troubles = () => tauri.output().filter((line) => /panicked|FATAL|CRITICAL/u.test(line));
      const opened = await page.evaluate((path) => window.desktop!.repository.open({ path }), fixture.cwd);
      if (!opened.ok || !opened.value.head.commit) throw new Error('Fixture repository did not open.');
      const request = {
        id: opened.value.id,
        commitId: opened.value.head.commit,
        tab: 'commit' as const,
        theme: 'light' as const,
      };
      const firstReady = application.waitForWindow();
      expect(
        await page.evaluate((request) => window.desktop!.repository.openCommitDetails(request), request),
      ).toMatchObject({ ok: true });
      const first = await firstReady;
      await expect(first.getByTestId('commit-inspector')).toBeVisible();
      const secondReady = application.waitForWindow();
      expect(
        await page.evaluate((request) => window.desktop!.repository.openCommitDetails(request), request),
      ).toMatchObject({ ok: true });
      const second = await secondReady;
      await expect(second.getByTestId('commit-inspector')).toBeVisible();

      const firstClosed = first.waitForEvent('close');
      await control.send('window.command', { window: await application.labelOf(first), action: 'close' });
      await firstClosed;
      expect(await page.evaluate(() => window.desktop!.window.getState())).toMatchObject({ ok: true });
      expect(await second.evaluate(() => window.desktop!.repository.getCommitDetailsContext())).toMatchObject(
        { ok: true },
      );
      expect(troubles()).toEqual([]);
      expect(await desktop.dialogsAsked()).toEqual([]);

      const mainClosed = page.waitForEvent('close');
      const childClosed = second.waitForEvent('close');
      if (route === 'titlebar') {
        await page.bringToFront();
        await page
          .getByTestId('titlebar')
          .getByRole('button', { name: 'Close', exact: true })
          .click()
          .catch((error: unknown) => {
            // The application can be gone before the driver receives the answer to the click. The
            // closed windows and the clean exit below remain mandatory.
            if (
              !(error instanceof Error) ||
              !error.message.includes('Target page, context or browser has been closed')
            )
              throw error;
          });
      } else if (route === 'quit') await control.send('app.quit');
      else await control.send('window.command', { window: await application.labelOf(page), action: 'close' });
      await Promise.all([mainClosed, childClosed]);
      // Nothing but the route under test ended the application, and no signal did (128 + its number).
      expect(await tauri.waitForExit()).toBe(0);
      // Whether it showed a native message box can only be asked while it runs.
      expect(troubles()).toEqual([]);
    } finally {
      await application?.close();
      await fixture.cleanup();
    }
  });
}

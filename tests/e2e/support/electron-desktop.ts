/**
 * The Electron side of `DesktopDouble`: the calls a test makes on the control channel of the Tauri
 * test build, answered by doubles installed in Electron's main process. It exists so that one test
 * file can script dialogs and read what was opened on both targets, for as long as the Electron
 * application is the reference.
 *
 * Message boxes: a confirming answer is the first button (`response: 0`), a declining one is the
 * dialog's `cancelId`, or its last button.
 */

import type { ElectronApplication, Page } from '@playwright/test';
import type { AskedDialog, DialogRule, OpenedTarget, WindowInfo } from './control.ts';

interface DoubleState {
  rules: DialogRule[];
  asked: AskedDialog[];
  opened: OpenedTarget[];
  sequence: number;
}

interface DoubleGlobals {
  gitWorkbenchTestDoubles?: DoubleState;
}

export function electronDesktop(application: ElectronApplication) {
  let installed: Promise<void> | undefined;
  const install = () =>
    (installed ??= application.evaluate(({ dialog, shell, BrowserWindow }) => {
      const globals = globalThis as DoubleGlobals;
      if (globals.gitWorkbenchTestDoubles) return;
      const state: DoubleState = { rules: [], asked: [], opened: [], sequence: 0 };
      globals.gitWorkbenchTestDoubles = state;
      const answerOf = (kind: DialogRule['kind'], title: string, message: string) => {
        const index = state.rules.findIndex(
          (rule) =>
            rule.kind === kind &&
            (rule.titleIncludes === undefined || title.includes(rule.titleIncludes)) &&
            (rule.messageIncludes === undefined || message.includes(rule.messageIncludes)),
        );
        if (index < 0) return undefined;
        const rule = state.rules[index]!;
        if (rule.once) state.rules.splice(index, 1);
        return rule.answer;
      };
      const record = (
        kind: DialogRule['kind'],
        owner: unknown,
        title: string,
        request: Record<string, unknown>,
        scripted: boolean,
        answer: Record<string, unknown>,
      ) => {
        state.sequence += 1;
        state.asked.push({
          sequence: state.sequence,
          kind,
          ownerId: owner instanceof BrowserWindow ? owner.id : 0,
          title,
          request,
          scripted,
          answer,
        });
      };
      // Each dialog function takes an optional window first.
      const split = <Options>(args: unknown[]): [unknown, Options] =>
        args.length > 1 ? [args[0], args[1] as Options] : [undefined, args[0] as Options];

      dialog.showOpenDialog = ((...args: unknown[]) => {
        const [owner, options] = split<Electron.OpenDialogOptions>(args);
        const title = options.title ?? '';
        const answer = answerOf('open', title, '');
        const properties = options.properties ?? [];
        const request = {
          defaultPath: options.defaultPath ?? null,
          filters: options.filters ?? [],
          directories: properties.includes('openDirectory'),
          multiple: properties.includes('multiSelections'),
          createDirectories: properties.includes('createDirectory'),
        };
        if (answer && 'error' in answer) {
          record('open', owner, title, request, true, { error: answer.error });
          return Promise.reject(new Error(answer.error));
        }
        const all = answer && 'paths' in answer ? answer.paths : [];
        const filePaths = request.multiple ? all : all.slice(0, 1);
        record('open', owner, title, request, answer !== undefined, { paths: filePaths });
        return Promise.resolve({ canceled: filePaths.length === 0, filePaths });
      }) as typeof dialog.showOpenDialog;

      dialog.showSaveDialog = ((...args: unknown[]) => {
        const [owner, options] = split<Electron.SaveDialogOptions>(args);
        const title = options.title ?? '';
        const answer = answerOf('save', title, '');
        const request = { defaultPath: options.defaultPath ?? null, filters: options.filters ?? [] };
        if (answer && 'error' in answer) {
          record('save', owner, title, request, true, { error: answer.error });
          return Promise.reject(new Error(answer.error));
        }
        const filePath = answer && 'path' in answer ? answer.path : null;
        record('save', owner, title, request, answer !== undefined, { path: filePath });
        return Promise.resolve({ canceled: filePath === null, filePath: filePath ?? '' });
      }) as typeof dialog.showSaveDialog;

      dialog.showMessageBox = ((...args: unknown[]) => {
        const [owner, options] = split<Electron.MessageBoxOptions>(args);
        const title = options.title ?? '';
        const buttons = options.buttons ?? ['OK'];
        const answer = answerOf('message', title, `${options.message}\n${options.detail ?? ''}`);
        const confirm = answer !== undefined && 'confirm' in answer && answer.confirm;
        record(
          'message',
          owner,
          title,
          { message: options.message, detail: options.detail ?? '', buttons },
          answer !== undefined,
          { confirm },
        );
        const decline = options.cancelId ?? buttons.length - 1;
        return Promise.resolve({ response: confirm ? 0 : decline, checkboxChecked: false });
      }) as typeof dialog.showMessageBox;

      dialog.showErrorBox = (title: string, content: string) => {
        record('message', undefined, title, { message: content, detail: '', buttons: ['OK'] }, false, {
          confirm: false,
        });
      };

      const opened = (kind: OpenedTarget['kind'], target: string) => {
        state.sequence += 1;
        state.opened.push({ sequence: state.sequence, kind, target, opened: true });
      };
      shell.openExternal = (url: string) => {
        opened('external', url);
        return Promise.resolve();
      };
      shell.openPath = (path: string) => {
        opened('path', path);
        return Promise.resolve('');
      };
      shell.showItemInFolder = (path: string) => opened('path', path);
    }));

  return {
    async scriptDialogs(rules: DialogRule[]): Promise<void> {
      await install();
      await application.evaluate(
        (_, added) => (globalThis as DoubleGlobals).gitWorkbenchTestDoubles!.rules.push(...added),
        rules,
      );
    },
    async dialogsAsked(): Promise<AskedDialog[]> {
      await install();
      return application.evaluate(() => (globalThis as DoubleGlobals).gitWorkbenchTestDoubles!.asked);
    },
    async opened(): Promise<OpenedTarget[]> {
      await install();
      return application.evaluate(() => (globalThis as DoubleGlobals).gitWorkbenchTestDoubles!.opened);
    },
    readClipboard: () => application.evaluate(({ clipboard }) => clipboard.readText()),
    writeClipboard: (text: string) =>
      application.evaluate(({ clipboard }, value) => clipboard.writeText(value), text),
    async setZoom(factor: number, page?: Page): Promise<void> {
      const window = await application.browserWindow(page ?? (await application.firstWindow()));
      await window.evaluate((browserWindow, value) => browserWindow.webContents.setZoomFactor(value), factor);
    },
    windows: (): Promise<WindowInfo[]> =>
      application.evaluate(({ BrowserWindow }) =>
        BrowserWindow.getAllWindows()
          // Oldest first, as the Tauri shell lists them.
          .sort((left, right) => left.id - right.id)
          .map((window): WindowInfo => {
            const bounds = window.getBounds();
            const content = window.getContentBounds();
            return {
              label: String(window.id),
              ownerId: window.id,
              kind: window.getParentWindow() ? 'inspector' : 'main',
              inspector: null,
              workspaceId: null,
              parent: window.getParentWindow()?.id ?? null,
              loaded: !window.webContents.isLoading(),
              zoomFactor: window.webContents.getZoomFactor(),
              open: !window.isDestroyed(),
              title: window.getTitle(),
              visible: window.isVisible(),
              focused: window.isFocused(),
              maximized: window.isMaximized(),
              minimized: window.isMinimized(),
              fullscreen: window.isFullScreen(),
              decorated: null,
              scaleFactor: 1,
              position: { x: bounds.x, y: bounds.y },
              innerSize: { width: content.width, height: content.height },
              outerSize: { width: bounds.width, height: bounds.height },
              url: window.webContents.getURL(),
            };
          }),
      ),
  };
}

# Porting an end-to-end test to the Tauri build

Every file here is the port of the file of the same name one directory up: **the same steps and the same
assertions**, on the Tauri build instead of Electron. When every file has its port, Electron goes.

```bash
npm run test:e2e:tauri                                                     # builds, then runs everything
npm run test:e2e:tauri -- --no-build tests/e2e/tauri/patch.test.ts -g "…"  # one file, one test
```

After a change in `src-tauri/` leave out `--no-build`. Git LFS is found on `PATH` or through
`GW_TEST_GIT_LFS_DIR`.

## The mechanical part

1. Copy the file here. First line: `// The Tauri port of tests/e2e/<name>.test.ts: the same steps and
assertions.`, and after it what is different and why.
2. `expect`, `test`, `launch` come from `'../support'`; `GitRunner` from `'../../helpers/git'`, never from
   `src/backend`; the other relative imports get one more `../`. Playwright's types (`Page`, `Locator`) stay.
3. Remove the block that builds `env`; pass only variables the test needs. Then start the application:

   ```ts
   const { app, page } = await start(join(root, 'profile'), { GIT_CONFIG_GLOBAL: file }); // './fixture'
   const app = await launch({ profile, args: ['--', repository], env }); // '../support', then app.firstWindow()
   ```

4. Pictures go to `test.info().outputPath('name.png')`.

## What replaces `app.evaluate`

There is no main process to evaluate in. `app.desktop` is the desktop around the application, `app.control.send(…)`
the rest of the control channel; `src-tauri/src/e2e/commands.rs` starts with the list of its commands.

| Electron                                      | Here                                                                          |
| --------------------------------------------- | ----------------------------------------------------------------------------- |
| `dialog.showOpenDialog = …`                   | `app.desktop.scriptDialogs([{ kind: 'open', answer: { paths: [path] } }])`    |
| `dialog.showSaveDialog = …`                   | `{ kind: 'save', answer: { path } }`                                          |
| `dialog.showMessageBox = …`                   | `{ kind: 'message', titleIncludes: 'Quit', answer: { confirm: true } }`       |
| what a dialog said                            | `(await app.desktop.dialogsAsked()).at(-1)?.request`                          |
| `shell.openExternal`, `shell.openPath`        | `await expect.poll(lastOpened(app)).toBe('https://…')` (`./fixture`)          |
| `clipboard.readText()` / `writeText()`        | `app.desktop.readClipboard()` / `writeClipboard(text)`                        |
| `window.setSize(880, 600)`                    | `app.control.send('window.set-bounds', { width: 880, height: 600 })`          |
| `isMaximized()`, bounds, title, visible       | `(await app.desktop.windows())[0]`                                            |
| `webContents.setZoomFactor(1.25)`             | `app.desktop.setZoom(1.25)`                                                   |
| `window.close()`                              | `page.close()`                                                                |
| `app.quit()`, exit status                     | `app.control.send('app.quit')`, `app.tauri.waitForExit()`                     |
| `application.waitForEvent('window')`          | `app.waitForWindow()`, asked for **before** the click that opens it           |
| `globalThis.fetch = …` (hosting, AI)          | `fakeHttp(app, ({ url, method, body }) => Response.json({ … }))`; `.requests` |
| `safeStorage` (credentials)                   | `launch({ credentialStore: { key } })`, `{ failure: 'unreachable' }`          |
| wrapped `ipcMain` handlers                    | `installIpcGate(app, rules)` from `./ipc-gate`                                |
| `spawn(electron, …)` on the same profile      | `launchSecondInstance({ profile, args, cwd })`                                |
| `app.getAppMetrics()`, CDP heap               | `app.tauri.memory()`                                                          |
| `process.kill(webContents.getOSProcessId())`  | `process.kill(app.tauri.webProcesses()[0]!, 'SIGKILL')`                       |
| `webContents.executeJavaScript` after a crash | `app.control.send('window.evaluate', { expression })`                         |
| `new AxeBuilder({ page })`                    | `analyzeAccessibility(page, tags)` from `'../support/axe'`                    |
| uncaught exceptions of the main process       | `app.tauri.output()` contains no `panicked`                                   |

With several windows, `window: await app.labelOf(page)` names the one a command is for.

`page`, its locators, `keyboard`, `mouse` and `expect` behave as in Playwright; `../driver-conformance.test.ts` holds
them to it. A member the driver lacks throws `UnsupportedError` and says so: add it in `../support/tauri-page.ts`
with a case in the conformance test, instead of working around it in one port. `page.emulateMedia` knows
`colorScheme`, `reducedMotion` and `forcedColors`; `page.on` knows `console`, `pageerror`, `request` and `close`.

## Pitfalls

- A function given to `page.evaluate` is sent as text: it sees its argument, not the variables around it.
- Without a script a picker is cancelled and a question declined. A rule answers every matching dialog; `once: true`
  answers one. An application that is started again needs its script, its `fakeHttp` and its gate again.
- A click is answered before the application acts on it. Poll for what it opened, wrote or closed.
- The first window reads the credential store while it starts, so its state belongs in `launch`, not in a command.
- A real window has a minimum size (880x600) that `window.set-bounds` meets. `page.setViewportSize` goes below it.
- Wayland does not let a window place itself, and does not tell it that it is minimized (`window.commanded` says
  what it was told).
- `page.url()` is synchronous in Playwright and cannot be here: `page.evaluate(() => location.href)`.
- WebDriver runs one script of a page at a time: a click waits for a `page.evaluate` that is still pending.
- Select text with `selectText` of `fixture.ts`. WebKit drops a selection made in code when it is clicked.
- WebKit rounds the colour of half-transparent pixels down when a canvas is read, by up to two steps.

## When a port fails

A failed test leaves in `test-results/` a picture and the document of every window, the consoles, the application's
output, and `ipc-failures.json`: the requests the backend refused, with the reason. Look there first.

Never weaken an assertion, and never add a retry or a fixed pause: wait for the state the assertion is about. When the
application does something else than under Electron, that is a finding. A small, clear fault gets its own `fix:` commit;
anything else is marked `test.fail` with what was observed, and reported.

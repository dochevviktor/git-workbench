# End-to-end tests

They drive a test build of the application, with its real backend and real Git, on a private headless desktop.
Nothing opens on yours.

```bash
npm run test:e2e                                             # builds, then runs everything
npm run test:e2e -- --no-build tests/e2e/patch.test.ts -g "…" # one file, one test
```

After a change in `src-tauri/` leave out `--no-build`. Git LFS is found on `PATH` or through
`GW_TEST_GIT_LFS_DIR`. The driver exists for Linux (WebKitGTK through WebKitWebDriver).

## Writing one

- `expect`, `test` and `launch` come from `./support`, `GitRunner` from `../helpers/git`. Repositories and profiles
  live in temporary directories; pictures go to `test.info().outputPath('name.png')`.
- Start the application with `start` from `./fixture`, or with `launch` and `app.firstWindow()`:

  ```ts
  const { app, page } = await start(join(root, 'profile'), { GIT_CONFIG_GLOBAL: file });
  const app = await launch({ profile, args: ['--', repository], env });
  ```

- `page`, its locators, `keyboard`, `mouse` and `expect` behave as in Playwright; `driver-conformance.test.ts` holds
  them to it. A member the driver lacks throws `UnsupportedError` and says so: add it in `support/tauri-page.ts` with
  a case in the conformance test, instead of working around it in one test. `page.emulateMedia` knows `colorScheme`,
  `reducedMotion` and `forcedColors`; `page.on` knows `console`, `pageerror`, `request` and `close`.

## Around the page

`app.desktop` is the desktop around the application, `app.control.send(…)` the rest of the control channel;
`src-tauri/src/e2e/commands.rs` starts with the list of its commands. With several windows,
`window: await app.labelOf(page)` names the one a command is for.

| To …                                    | use                                                                           |
| --------------------------------------- | ----------------------------------------------------------------------------- |
| answer a folder or file picker          | `app.desktop.scriptDialogs([{ kind: 'open', answer: { paths: [path] } }])`    |
| answer a save dialog                    | `{ kind: 'save', answer: { path } }`                                          |
| answer a question                       | `{ kind: 'message', titleIncludes: 'Quit', answer: { confirm: true } }`       |
| read what a dialog said                 | `(await app.desktop.dialogsAsked()).at(-1)?.request`                          |
| see which link or folder was opened     | `await expect.poll(lastOpened(app)).toBe('https://…')` (`./fixture`)          |
| read or write the clipboard             | `app.desktop.readClipboard()`, `writeClipboard(text)`                         |
| size a window                           | `app.control.send('window.set-bounds', { width: 880, height: 600 })`          |
| read a window's title, bounds and state | `(await app.desktop.windows())[0]`                                            |
| zoom a page                             | `app.desktop.setZoom(1.25)`                                                   |
| close a window, quit                    | `page.close()`; `app.control.send('app.quit')`, `app.tauri.waitForExit()`     |
| get the next window                     | `app.waitForWindow()`, asked for **before** the click that opens it           |
| stand in for a hosting or AI service    | `fakeHttp(app, ({ url, method, body }) => Response.json({ … }))`; `.requests` |
| set the system's credential store       | `launch({ credentialStore: { key } })`, `{ failure: 'unreachable' }`          |
| hold a request of the page              | `installIpcGate(app, rules)` from `./ipc-gate`                                |
| launch again on the same profile        | `launchSecondInstance({ profile, args, cwd })`                                |
| measure memory                          | `app.tauri.memory()`                                                          |
| kill the web process                    | `process.kill(app.tauri.webProcesses()[0]!, 'SIGKILL')`                       |
| evaluate in a page WebDriver has lost   | `app.control.send('window.evaluate', { expression })`                         |
| check accessibility                     | `analyzeAccessibility(page, tags)` from `./support/axe`                       |
| notice a panic                          | `app.tauri.output()` contains no `panicked`                                   |

## Pitfalls

- A function given to `page.evaluate` is sent as text: it sees its argument, not the variables around it.
- Without a script a picker is cancelled and a question declined. A rule answers every matching dialog; `once: true`
  answers one. An application that is started again needs its script, its `fakeHttp` and its gate again.
- A click is answered before the application acts on it. Poll for what it opened, wrote or closed.
- The first window reads the credential store while it starts, so its state belongs in `launch`, not in a command.
- A real window has a minimum size (880x600) that `window.set-bounds` meets. `page.setViewportSize` goes below it.
- Wayland does not let a window place itself, and does not tell it that it is minimized (`window.commanded` says
  what it was told).
- WebDriver runs one script of a page at a time: a click waits for a `page.evaluate` that is still pending.
- Select text with `selectText` of `fixture.ts`. WebKit drops a selection made in code when it is clicked.
- WebKit rounds the colour of half-transparent pixels down when a canvas is read, by up to two steps.
- `page.url()` is synchronous in Playwright and cannot be here: `page.evaluate(() => location.href)`.

## When one fails

A failed test leaves in `test-results/` a picture and the document of every window, the consoles, the application's
output, and `ipc-failures.json`: the requests the backend refused, with the reason. Look there first.

Never weaken an assertion, and never add a retry or a fixed pause: wait for the state the assertion is about. When the
application does something wrong, that is a finding: fix it, or mark the test `test.fail` with what was observed and add
it to `docs/reviews/tauri-migration-defects.md`.

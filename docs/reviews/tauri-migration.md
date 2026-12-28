# Migration from Electron to Tauri — 2026-12-29

Scope: replace the Electron main and preload processes and the TypeScript backend with a Tauri 2
shell and a Rust backend, keeping the React renderer, the IPC contract and every channel name. This
is a platform change. It claims no new Fork feature-family parity, and P14 remains partial.

State: the Rust backend answers all 158 request channels and emits the 7 event channels. Linux is
built, tested and packaged. **Windows and macOS have not been compiled or run.** The Electron
backend in `src/backend/` is still in the tree as the target of the end-to-end files that are not
ported yet; nothing ships from it.

## What changed

- `src-tauri/crates/core` (`git-workbench-core`, no Tauri dependency, `#![forbid(unsafe_code)]`):
  Git execution and discovery, stores, repository services, hosting, AI, custom commands and
  external tools, and `backend/`, which holds the session core (sessions, trust, the mutation
  queue, operations, lifecycle) and eight feature slices that register the request handlers.
- `src-tauri/src` (`git-workbench`): windows and their state, menus, dialogs, clipboard, the single
  `ipc` command with its window and document checks, the 12 channels that are about the desktop,
  and `connect.rs`, which builds the backend. The same binary is Git's credential helper and the
  sequence editor of an interactive rebase.
- `src/frontend/react/bridge/`: the renderer's side of the `ipc` command. It builds the same
  `window.desktop` API the preload script built, validates every request and result against
  `src/common/ipc/`, and is the only renderer code that imports `@tauri-apps/api`.
- `tests/contract/` with `vitest.contract.config.ts`: Rust tests record one accepted sample of
  every request and result they send; the check parses each sample with the zod contract.
- `tests/e2e/support/`, `tests/e2e/tauri/`, `scripts/e2e-tauri.ts`: an end-to-end harness that
  drives the real Tauri build through WebKitWebDriver on a private headless desktop, with
  Playwright's selector engine and `expect`.
- Packaging: Tauri's bundler builds the deb and the rpm; the Arch recipe repackages the deb. CI has
  new jobs for the Rust checks, the packages, and Windows/macOS builds (allowed to fail).
- Review corrections in the renderer made alongside: request options that destroy work or
  overwrite a remote are no longer remembered between dialogs (see the
  [alignment record](../research/fork-catalogue-alignment.md#request-option-persistence-correction--2026-12-29)).

Decisions and their reasons are in [architecture](../architecture.md#tauri-shell-and-rust-backend-2026-12-29).

## Verification — Linux, 2026-12-29

| Check                                                          | Result                                                    |
| -------------------------------------------------------------- | --------------------------------------------------------- |
| `cargo test --workspace` (core unit tests)                     | 2235 passed, 0 failed, 6 ignored                          |
| core integration tests (credential helper, hosting, Git LFS)   | 11, 5 and 5 passed                                        |
| shell unit tests, without and with the `e2e` feature           | 67 and 92 passed                                          |
| `cargo clippy --workspace --all-targets -- -D warnings`        | clean, also with `e2e`                                    |
| `cargo fmt --all -- --check`                                   | clean                                                     |
| contract check                                                 | every recorded sample parses                              |
| routing test                                                   | the backend leaves exactly the shell's 12 channels        |
| `npm run check`                                                | 803 tests passed, 13 capability/benchmark skips           |
| `npm run test:e2e:tauri`                                       | 19 of 19 passed (13 ported tests, 6 driver tests)         |
| `npm run test:package` (deb and rpm, unpacked, headless start) | contents and dependencies ok, 19 of 19 start-up checks    |
| Arch recipe (`makepkg` in a container)                         | builds, dependencies resolve; the application not started |

The six ignored core tests need something a routine run must not touch (the system credential
store, for one). Git LFS tests ran against a local Git LFS (`GW_TEST_GIT_LFS_DIR`).

What the end-to-end smoke set covers: start-up and the web-process sandbox; trust, cancellation and
quitting while a Git hook runs; history navigation and search; staging selected text, the discard
guard and a failing commit; stashing a hunk; refresh after a commit; creating and checking out a
branch. The other 52 files of `tests/e2e/` (about 100 tests) are not ported.

One regression was found by that set and corrected: under WebKitGTK the process that renders the
page ran without a sandbox (`NoNewPrivs: 0`, `Seccomp: 0`), because the 4.1 API leaves it off
unless the embedder asks. The application now sets `WEBKIT_FORCE_SANDBOX=1` before the first web
process exists, and the ported sandbox test asserts `NoNewPrivs: 1` and `Seccomp: 2` again.

## Measurements

Release build (fat LTO), a repository with 12 commits, one machine, headless.

|                                                 | Tauri        | Electron        |
| ----------------------------------------------- | ------------ | --------------- |
| Installed size                                  | 15.7 MiB     | 284.9 MiB       |
| deb / rpm                                       | 7.1 MiB each | not measured    |
| Launch to first rendered document (3 runs)      | 345–400 ms   | not measured    |
| Memory (PSS) of all processes, 10 s after ready | 382–384 MiB  | 331 MiB (1 run) |

Tauri's installed size excludes the system's WebKitGTK. The memory figures are not like for like:
Tauri ran on a software-rendered headless compositor under WebDriver, Electron on Ozone `headless`
with the GPU off. About 260 MiB of Tauri's figure is the WebKit web process. **Memory is not lower
than Electron's in this measurement.** Service-level timings taken during the port (10,000 files):
staging 0.2 s and 2 Git processes against 3.1 s and 101; unstaging 0.9 s against 10.1 s; a discard
preview 0.13 s against about 19 s.

## Known defects and differences

[The defect list](tauri-migration-defects.md) has 204 defects taken over from the original backend
(18 of them can lose or overwrite a user's work), 136 the port no longer has, 100 deliberate
differences, 88 items that were not ported, tested or verified, and 34 requests for later. The
later packages ported the original as it was and only listed what they found.

## Remaining work

Ordered by what blocks a release first.

### Verify what could not be verified here

- [ ] Run the application on a real desktop session: moving, edge resizing, minimize/maximize and
      the frame on native Wayland and on X11; file dialogs, the clipboard, opening the browser and
      the file manager; HiDPI and zoom; an input method.
- [ ] Exercise the system credential store. `OsKeyProvider` has never run: every test uses a
      memory key provider on purpose.
- [ ] Start the deb on a stock Ubuntu 24.04 or later. Ubuntu restricts the unprivileged user
      namespaces the web-process sandbox needs; the package may need an AppArmor profile. CI lifts
      the restriction on its runner and would not show the problem.
- [ ] Run the CI workflow. `.github/workflows/ci.yml` was only parsed.
- [ ] Use real services once: a push and a fetch over HTTPS and SSH with the credential helper, a
      GitHub, GitLab and Bitbucket account (OAuth device flow, token renewal, notifications), an AI
      provider, a Git LFS server with TLS. All of these ran against fakes only.
- [ ] Measure on a real session with a GPU and on a large repository (history paging, status with
      100,000 files, memory over a long session). The one memory measurement shows no gain.

### Port the remaining end-to-end tests, then remove Electron

- [ ] Port the other 52 files of `tests/e2e/` to `tests/e2e/tauri/`. The harness still lacks: a
      loopback HTTP helper for the hosting and AI stubs, clipboard and "open externally"
      assertions, the secret-store commands end to end, recording of "open terminal", several
      windows, pointer coordinates at a zoom other than 1, axe-core for the accessibility file,
      heap measurement, `forcedColors`, and request events.
- [ ] Move the shared fixtures (`tests/operation-fixture.ts`, `tests/e2e/p14-fixture.ts` and
      others) off `GitRunner` from `src/backend` onto `tests/helpers/git.ts`.
- [ ] Remove Electron: `src/backend/`, `electron.vite.config.ts`, `electron-builder.json`,
      `scripts/package-deb.ts`, the `electron*` dependencies and `postinstall`, the scripts
      `dev:electron`, `build:electron` and `test:e2e`, the Node type-check project's Electron
      parts, and the unit tests of the TypeScript backend (their Rust ports are in the core crate).
- [ ] Then rewrite the sections of `docs/architecture.md` that still describe main and preload.

### Windows and macOS

- [ ] Compile the workspace for both and run the Rust tests; fix what does not build. Nothing
      platform-specific in the port has been compiled: file modes, process groups and job objects,
      path and argument quoting for the credential helper and the sequence editor, WebView2 and
      WKWebView behaviour, the window frame.
- [ ] Windows Git: the runner now tries Git for Windows' standard locations after `PATH`
      (untested). Decide whether to ship a pinned, checksummed MinGit as a bundle resource and
      pass it as a further fallback; check that it contains the `sh`, `ssh` and `gpg` needed.
- [ ] macOS: the stylesheet uses `light-dark()`, which needs Safari 17.5; the configured minimum
      system version is 13.0. There is no WebDriver for WKWebView, so the end-to-end harness
      cannot run there.

### Defects to decide on

- [ ] Go through the 18 data-loss items of the [defect list](tauri-migration-defects.md). The ones
      seen with real Git: an edit in a file marked assume-unchanged is overwritten by aborting or
      skipping a rebase, by aborting a stash application, and by a merge Git refuses. A wider fix
      was written during the port and set aside.
- [ ] External tools: a tool open longer than 300 s is stopped and its merge lost, more than
      64 KiB of output stops it, and only the exit status decides whether a merge result is used.
- [ ] Dropping or renaming a stash uses its position in a list read earlier.
- [ ] The 34 requests for later in that list: contract additions, a log for the backend slices,
      one `for-each-ref` for the reference listing, and the schema checks in the core crate that
      still count UTF-16 units where the contract counts code points.

### Packaging and release

- [ ] AppImage: it builds, but Tauri's bundling rewrites the path of `bwrap` inside the bundled
      WebKit and the application aborts at start with the sandbox on. It is out of the default
      packages and the release set. Either keep it out or find a bundling that keeps the sandbox.
- [ ] Release assembly waits for the Windows and macOS installers; decide whether a Linux-only
      release may be published.
- [ ] Set the public maintainer contact for the deb and the rpm (repository variable
      `GIT_WORKBENCH_MAINTAINER`).
- [ ] The notices list each Rust crate's name, version, license and repository, not the license
      texts; decide whether that is enough.
- [ ] Local packages were built on Fedora 44 and may need a newer glibc than other distributions
      have; CI builds on `ubuntu-latest`.
- [ ] Rewrite [the release record](ci-releases.md) for the Tauri packages once CI has run.

### Small cleanups

- [ ] The renderer bundle is one 966 kB chunk; split it if start-up time matters.
- [ ] `src-tauri/examples/shell-harness` predates the end-to-end harness and is unused by it.

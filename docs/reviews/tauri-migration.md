# Migration from Electron to Tauri — 2026-12-29

Scope: replace the Electron main and preload processes and the TypeScript backend with a Tauri 2
shell and a Rust backend, keeping the React renderer, the IPC contract and every channel name. This
is a platform change. It claims no new Fork feature-family parity, and P14 remains partial.

State: the Rust backend answers all 158 request channels and emits the 7 event channels. Linux is
built, tested and packaged. On Windows the Rust tests pass and the installer is built, both in CI. On
macOS one of the tests failed in the last run that got a machine, and is corrected since. **Nobody has used
the application on Windows or macOS yet.** The Electron application and the TypeScript backend are removed; commit `6e0d99f` is the
last one that ran on them alone.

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
- `tests/e2e/`, `scripts/e2e.ts`: the end-to-end suite and, in `support/`, a harness that
  drives the real Tauri build through WebKitWebDriver on a private headless desktop, with
  Playwright's selector engine and `expect`.
- Packaging: Tauri's bundler builds the deb and the rpm; the Arch recipe repackages the deb. CI has
  new jobs for the Rust checks, the packages, and Windows/macOS builds (allowed to fail).
- Review corrections in the renderer made alongside: request options that destroy work or
  overwrite a remote are no longer remembered between dialogs (see the
  [alignment record](../research/fork-catalogue-alignment.md#request-option-persistence-correction--2026-12-29)).

Decisions and their reasons are in [architecture](../architecture.md#tauri-shell-and-rust-backend-2026-12-29).

## Verification — Linux, 2026-12-30

| Check                                                                          | Result                                                                         |
| ------------------------------------------------------------------------------ | ------------------------------------------------------------------------------ |
| `cargo test --workspace` (core unit tests)                                     | 2354 passed, 0 failed, 6 ignored                                               |
| core integration tests (credential helper, hosting, Git LFS)                   | 11, 5 and 5 passed                                                             |
| shell unit tests, without and with the `e2e` feature                           | 68 and 93 passed                                                               |
| `cargo clippy --workspace --all-targets -- -D warnings`                        | clean, also with `e2e`, and for Windows and macOS                              |
| `cargo fmt --all -- --check`                                                   | clean                                                                          |
| contract check                                                                 | every recorded sample parses                                                   |
| `npm run check`                                                                | 178 tests passed, 1 capability skip                                            |
| `npm run test:e2e` on Fedora 44 (WebKitGTK 2.54, Git 2.55)                     | 126 passed, 3 opt-in benchmarks skipped                                        |
| `npm run test:e2e` on Ubuntu 24.04 (WebKitGTK 2.52, Git 2.43)                  | 126 passed, 3 opt-in benchmarks skipped                                        |
| `npm run test:rust` on Ubuntu 24.04 (Git 2.43, Git LFS 3.4.1)                  | 2354 core unit tests passed, 6 ignored; all integration and shell tests passed |
| `npm run test:package` on Ubuntu 24.04 (deb and rpm, unpacked, headless start) | contents and dependencies ok, 20 of 20 start-up checks each                    |
| Arch recipe (`makepkg` in a container)                                         | builds, dependencies resolve; the application not started                      |

The six ignored core tests need something a routine run must not touch (the system credential
store, for one). Git LFS tests ran against a local Git LFS (`GW_TEST_GIT_LFS_DIR`).

CI (GitHub's runners, `ce1ba4d`, run 52754311578):

| System       | Result                                                                                                                                       |
| ------------ | -------------------------------------------------------------------------------------------------------------------------------------------- |
| Linux        | 2518 core, 21 integration and 69 shell tests passed; 132 end-to-end tests passed, 3 benchmarks skipped; 20 of 20 start-up checks per package |
| Windows      | 2255 core, 16 integration and 57 shell tests passed; the installer is built                                                                  |
| macOS        | types, lint and unit tests of the renderer passed; the job for Rust and the installer got no machine                                         |
| macOS before | `85b9722`: 2508 core and 69 shell tests passed, 1 failed; the disk image is built                                                            |

The first run on Windows failed 61 core tests and showed seven faults of the application, and macOS showed
one; the [defect list](tauri-migration-defects.md) has them. The other failures came from tests that used
names, paths or dates Windows does not have.

56 of the 57 end-to-end files of the Electron build were ported, and their assertions compared with the
originals before those were removed; the 57th, about the package, became `npm run test:package`. Some of
it has no counterpart. What only Windows can show (window states and placement, its credential store, Git
for Windows) and windows recreated from the Dock on macOS wait for a driver of those web views. WebKitGTK
does not tell the size of a page's heap, so the performance budgets measure what the web process took for
itself since the launch. The driver was checked against Playwright's own page in Electron one last time:
they agree, except that Chromium rounds pointer coordinates down.

Porting them found five faults of the new build, all corrected: right-clicking a text field did nothing;
"Copy" in the menu of a file or a diff copied nothing; a damaged image showed as an empty one; copied
patches lost their carriage returns on Linux; and lines selected in a diff that had only just appeared
were deselected.

Running the suite on Ubuntu 24.04 found two more: a refresh disabled "Merge" in a conflict for a moment and
undid the choice of a side, and the history list took back a scroll made right after "Home". Its GTK 3.24.41
ends an application that starts a drag while no pointer is over its window; newer versions refuse the drag.
Only the test driver got there, with a scripted pointer.

One regression was found by the first ported tests and corrected: under WebKitGTK the process that renders the
page ran without a sandbox (`NoNewPrivs: 0`, `Seccomp: 0`), because the 4.1 API leaves it off
unless the embedder asks. The application now sets `WEBKIT_FORCE_SANDBOX=1` before the first web
process exists, and the ported sandbox test asserts `NoNewPrivs: 1` and `Seccomp: 2` again.

## Measurements

Release build (fat LTO) of 2026-12-30, a repository with 12 commits, one machine, headless.

|                                                 | Tauri                             | Electron        |
| ----------------------------------------------- | --------------------------------- | --------------- |
| Installed size                                  | 16.6 MiB                          | 284.9 MiB       |
| deb / rpm                                       | 7.3 MiB each                      | not measured    |
| Launch to first rendered document (3 runs)      | 340–360 ms, the very first 510 ms | not measured    |
| Memory (PSS) of all processes, 10 s after ready | 357 MiB                           | 331 MiB (1 run) |

Tauri's installed size excludes the system's WebKitGTK. The memory figures are not like for like:
Tauri ran on a software-rendered headless compositor under WebDriver, Electron on Ozone `headless`
with the GPU off. About 250 MiB of Tauri's figure is the WebKit web process. **Memory is not lower
than Electron's in this measurement.** Service-level timings taken during the port (10,000 files):
staging 0.2 s and 2 Git processes against 3.1 s and 101; unstaging 0.9 s against 10.1 s; a discard
preview 0.13 s against about 19 s.

The same build on large generated repositories, two runs each, opened untrusted (history only):

|                                                 | 100,000 commits, 5,000 references | 100,000 files, 50 commits |
| ----------------------------------------------- | --------------------------------- | ------------------------- |
| Launch to first rendered document               | 350 and 400 ms                    | 348 and 349 ms            |
| Memory (PSS) of all processes, 10 s after ready | 387 MiB                           | 375 MiB                   |

Memory hardly grows with the repository. The renderer is one 965 kB script on purpose: compiling it
took a median of 16 ms, so splitting it would not be noticed at start-up.

## Known defects and differences

[The defect list](tauri-migration-defects.md) started with 204 defects taken over from the original
backend (18 of them could lose or overwrite a user's work), 136 the port no longer has, 100 deliberate
differences, 88 items that were not ported, tested or verified, and 34 requests for later. What was
corrected since is in its section "Fixed after the port", with the commit of each; what stays is under
"Known limits that stay", with the reason. No defect is open. The later packages ported the original as it
was and only listed what they found.

## Remaining work

Ordered by what blocks a release first.

### Verify what could not be verified here

- [ ] Run the application on a real desktop session: moving, edge resizing, minimize/maximize and
      the frame on native Wayland and on X11; file dialogs, the clipboard, opening the browser and
      the file manager; HiDPI and zoom; an input method.
- [x] Exercise the system credential store. The one test that uses `OsKeyProvider` ran in a container
      against a private GNOME keyring: the key is written, read by a second instance and deleted.
      With a locked keyring the store is reported as unreachable. KWallet, the macOS keychain and
      the Windows credential manager have not been tried.
- [x] Start the deb on a stock Ubuntu 24.04 or later. It aborted there: Ubuntu's AppArmor restricts
      the user namespaces the web-process sandbox needs. The deb now installs a profile that allows
      them. Tested in a virtual machine with Ubuntu 24.04.5; the web process has its sandbox. CI
      starts the installed deb with the restriction in force.
- [x] Pass the Rust tests with Git 2.43, the oldest version the application supports and the one of CI's
      Ubuntu 24.04. Three failed: two expected the wording of a newer Git, and one showed that the preview
      of a merge, cherry-pick or rebase called a commit Git cannot find a conflict.
- [ ] Pass the CI workflow. Every job for Linux and Windows does. The one for macOS has to pass once more
      after the last correction; GitHub cancels it when no machine is free within 15 minutes. `release-assets`
      runs after it and has not run yet.
- [ ] Use real services once: a GitHub, GitLab and Bitbucket account (OAuth device flow, token
      renewal, notifications) and an AI provider. Tests run real clones, fetches, pulls and pushes
      over HTTPS with the credential helper, over SSH with an agent and an encrypted key, and Git
      LFS with TLS, but against servers on this machine; the hosting and AI services are fakes.
- [ ] Measure on a real session with a GPU, and memory over a long session. Large repositories were
      measured headless (see Measurements).

### Port the remaining end-to-end tests, then remove Electron

- [x] Port the other files of `tests/e2e/`. The harness learned what they needed: hosting and AI
      stand-ins, the clipboard, opened links, several windows, accessibility checks and memory.
- [x] Move the shared fixtures onto `tests/helpers/git.ts`.
- [x] Remove Electron: the TypeScript backend, its unit tests, the build and packaging configuration, and
      the packages. `npm run test:e2e` is the Tauri suite now.
- [x] Rewrite the sections of `docs/architecture.md` that described main and preload. The dated feature
      notes in it stay as they were written.

### Windows and macOS

- [x] Compile the workspace for both. It compiles and lints with `-D warnings`, tests included, for
      `x86_64-pc-windows-gnu` and `aarch64-apple-darwin` (cross-checked in containers).
- [x] Run the Rust tests on both. They cover file modes, process groups and job objects, and the quoting of
      paths and arguments for the credential helper and the sequence editor.
- [ ] Run the application on both. Not tried: WebView2 and WKWebView behaviour, the window frame, the
      installers. There is no WebDriver for WKWebView, so the end-to-end harness cannot run on macOS.
- [x] Windows Git: the installer brings MinGit 2.56.1.2, pinned by checksum (`scripts/mingit.ts`),
      as the last fallback after `PATH` and Git for Windows' standard locations. It has `sh` and
      `ssh`; GnuPG and Git LFS are not in it. CI builds the installer on Windows.
- [x] macOS: the stylesheet uses `light-dark()`, which needs the web view of macOS 14.5. That is now
      the minimum system version.

### Defects to decide on

- [x] The 18 data-loss items of the [defect list](tauri-migration-defects.md) are corrected, one commit
      each. More are found while the code is worked on; the list marks them.
- [x] External tools: a tool runs until the user closes it, blocks nothing meanwhile, and what it saved
      decides whether a merge result is used.
- [x] A stash is dropped, popped and renamed by its commit, not by its position in a list read earlier.
- [x] The requests for later in that list. All are done or decided against; the list says why.
- [x] The other 155 defects that were still in the list. Each was checked again and corrected, with a commit
      of its own; a few stay as limits, with the reason. Two narrow cases can still cost an edit, both inside
      one Git command: one saved while Git already deletes a worktree, and a file written into a submodule in
      the moment before its checkout.

### Packaging and release

- [x] AppImage: it stays out. Tauri's bundling rewrites the path of `bwrap` inside the bundled WebKit,
      and the application aborts at start with the sandbox on. Turning the sandbox off is not an
      option, and the deb, the rpm and the Arch recipe cover the distributions with a new enough
      WebKitGTK. `node scripts/package-tauri.ts appimage` still builds one for a later try.
- [x] A release for Linux alone may be published, but only by a manual workflow run with
      `linux_only`. A push publishes the installers of all systems or nothing.
- [x] Build the deb and the rpm from the present state on Ubuntu 24.04 and run `npm run test:package` there.
      Ubuntu's `rpm2cpio` reports a failure after unpacking a Tauri rpm completely, so the check looks at the
      digests now. The rpm also installs, verifies and is removed cleanly in a Fedora 44 container.
- [x] Repeat the measurements above with a present build.
- [x] The maintainer contact of the deb and the rpm stays blank for now (decided 2026-12-30). The repository
      variable `GIT_WORKBENCH_MAINTAINER` sets one.
- [x] The Arch recipe takes everything from the deb. It was built, installed with its dependencies and
      started in an Arch container: all 20 start-up checks pass.
- [x] The version is 2.0.0: 1.0.0 is published, as the Electron application, and CI publishes only a
      version that is newer.
- [x] The notices contain the license texts of the Rust crates, not only their names.
- [x] CI builds the packages on `ubuntu-24.04`, the oldest Ubuntu whose Git the application supports,
      because a package needs the glibc it was built with. One built on Fedora 44 is for that system.
- [x] [The release record](ci-releases.md) describes the Tauri packages; the Electron one is kept beside it.

### Small cleanups

- [x] The renderer bundle stays one chunk (see Measurements).
- [x] `src-tauri/examples/shell-harness` is removed; its checks are in `tests/e2e/shell-windows.test.ts`.

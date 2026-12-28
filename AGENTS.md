# Working on Git Workbench

Read `docs/implementation-plan.md` and `docs/architecture.md` before implementing a new phase.
Use the requested phase and its acceptance criteria as the scope. Preserve unrelated user changes.

The application is a Tauri 2 shell with a Rust backend (`src-tauri/`) and a React renderer
(`src/frontend/react`). The earlier Electron/TypeScript backend in `src/backend/` is a frozen
reference kept only until the remaining end-to-end tests are ported; do not extend it. See
`docs/reviews/tauri-migration.md` for the state of the migration and what is left.

- Author the renderer, the shared contracts, scripts, JavaScript-side tests and executable
  configuration in TypeScript/TSX. Author the backend and the shell in Rust: Git semantics, stores
  and services in `src-tauri/crates/core` (no Tauri dependency, `#![forbid(unsafe_code)]`), windows,
  dialogs, menus and the IPC command in `src-tauri/src`. JSON/YAML/TOML configuration, HTML, CSS,
  generated output, and third-party dependencies are allowed.
- Keep Tauri APIs, Node, filesystem, process execution, and credentials out of the renderer and
  shared layer. The renderer reaches the backend only through `src/frontend/react/bridge/` and the
  single `ipc` command; the capability file grants no plugin command. Extend `src/common/ipc/`
  (the zod contract), the Rust request and result types with their validation, and the handler in
  the owning backend slice together, then run the contract check
  (`npx vitest run --config vitest.contract.config.ts` after the Rust tests recorded samples).
- Validate IPC inputs and results at runtime on both sides. Keep channel names stable. Preserve the
  window and document checks (`src-tauri/src/security.rs`), the content security policy, the
  web-process sandbox, and exact subscription cleanup. Text limits count Unicode code points, as
  zod's `z.string().max` does.
- Put Git semantics in backend services; do not expose a generic command executor to the renderer.
  Use temporary repositories for tests. Never exercise mutating Git tests on the user's working
  repository, the user's global Git configuration, or the system credential store: tests use the
  isolated environment of `git_workbench_core::testing` and a memory key provider, and reach no
  real network host.
- Use the user-supplied black-box catalogue in `docs/research/fork-reference-new/` as the primary
  Windows 2.22.0.0 reference. Read its `reference/catalogue/START_HERE.md`, the relevant feature dossiers,
  original cases, and linked screenshots/Git evidence. Supplement gaps with public documentation,
  release notes, and screenshots. Do not obtain Fork's application, binaries, source, or bundled assets,
  or run the historical Windows capture harness. Record case/finding IDs or public source URLs, dates,
  confidence, and platform differences in `docs/research/fork-public-surface.md` and its alignment record.
- Use independently authored visual assets and implementation. Do not present inferred behavior as
  observed behavior or a placeholder as an implemented feature.
- Before and after layout or styling work, compare the app with the catalogue's original screenshots
  for the relevant case and state (Linux follows Windows). Consult
  `docs/research/fork-catalogue-alignment.md` for corrections and deliberate adaptations. For public
  reference gaps, run `npm run research:references` and browse the restored git-ignored
  `docs/research/fork-references/INDEX.md` by topic. That command does not restore the private bundle.
  Add new public screenshots to `docs/research/fork-references.json` with source, date, platform, stated
  version, and theme. Preserve the private bundle unchanged; never commit its images or copy them into
  the application. Capture coverage is not implementation completion; retain case-level unknowns.
- Use npm and the committed lockfile, and cargo with the committed `src-tauri/Cargo.lock`. For a
  completed phase run the relevant tests plus `npm run check`, `npm run build`, `npm run lint:rust`,
  `npm run test:rust` and `cargo fmt --all -- --check` in `src-tauri`; run
  `npm run test:e2e:tauri` when changing startup, the bridge, the shell, or packaging, and
  `npm run test:package` when changing packaging.
- A known defect taken over from the original backend is recorded in
  `docs/reviews/tauri-migration-defects.md`; update that list when one is fixed or found.
- Update the plan's progress ledger and feature coverage when a phase is actually verified.
  Report any unverified acceptance criteria and leave the phase partial if needed.

## Building and running

- `npm run dev` starts the Tauri application against the vite development server.
- A plain `cargo build` produces a development binary that looks for that server and shows nothing
  without it. A binary that carries the bundled renderer needs `npm run build:renderer` first and
  the cargo feature `tauri/custom-protocol` (`npm run package:dir` builds one).
- The one binary is also Git's credential helper and the sequence editor of an interactive rebase;
  `src-tauri/src/helper.rs` decides that before anything graphical starts.
- Git LFS tests skip themselves unless `git-lfs` is on `PATH` or `GW_TEST_GIT_LFS_DIR` names a
  directory that contains it.
- Parallel cargo builds are memory hungry (several gigabytes per compiler with debug information).
  On a small machine run one cargo command at a time and limit `CARGO_BUILD_JOBS`.

## Local graphical testing

- Detect the host OS. The bridge instructions below apply only to the Linux host. Windows and
  macOS builds of the Tauri shell have not been compiled or run yet. `npm run test:capabilities`
  reports automatic OS/tool/symlink selection. Use `npm.cmd` when PowerShell blocks `npm.ps1`.

- The Linux host uses `wayland-bridge.service` to forward its display through waypipe with `--no-gpu --xwls`.
  `idea.service` inherits `WAYLAND_DISPLAY=wayland-piped` and forwarded PulseAudio, but not `DISPLAY`.
  That display is the user's real desktop.
- Never start the built application directly for a test, and never start `dbus-run-session`,
  a compositor or a portal by hand: a first launch of that kind took over the user's document
  portal. Use the two entry points below, which build a private headless desktop (its own session
  bus that can activate nothing, its own headless compositor) and stop everything they started.
  - `npm run test:e2e:tauri` builds the renderer and a test build of the application (cargo
    features `tauri/custom-protocol,e2e`) and runs the Playwright-style suite in `tests/e2e/tauri/`
    through WebKitWebDriver. `-- --no-build` reuses the binary; a file name or `-g` selects tests.
    The `e2e` feature adds a control channel for scripted dialogs and similar test doubles; it
    cannot be compiled into a release build.
  - `node scripts/tauri-headless.ts verify --binary <binary> --evidence <dir>` checks a built
    application (window, document, bridge, a few requests); `look` opens it with arguments and
    saves a screenshot, the page text, the time to ready and the memory of its processes.
- A test in `tests/e2e/tauri/` is the port of the file of the same name in `tests/e2e/`: it imports
  `test`, `expect` and `launch` from `tests/e2e/support`, and replaces each reach into Electron's
  main process by a call on `app.desktop` or `app.control`. Keep the original assertions. A test
  that fails because the application behaves differently is recorded, not rewritten to pass.
- `npm run test:e2e` still runs the not yet ported files against the Electron reference build,
  headless on Ozone's `headless` platform, with `DISPLAY` and `WAYLAND_DISPLAY` dropped from the
  child environment. It never opens a window on the user's desktop. Use it as is.
- To watch an Electron run, set `ELECTRON_TEST_OZONE_PLATFORM=x11` and read the bridge's X11 display
  from `$XDG_RUNTIME_DIR/piped-display` for each launch; do not hardcode a display number or execute
  the file as shell code. Add `ELECTRON_TEST_DISABLE_GPU=1` there, because that display is software
  rendered. Native Wayland Playwright startup times out on this host.
- Reuse the bridge rather than starting another X server. Preserve the Wayland/audio environment and
  the sandboxes; do not change or restart the user's bridge or IDE services for routine testing.
- The web process runs in WebKitGTK's bubblewrap sandbox, which the application turns on at
  start-up. It needs `bubblewrap` and `xdg-dbus-proxy`. Do not turn it off to make a test pass.
- Check window moving, edge resizing, minimize/maximize, and the window frame on native Wayland
  (`npm run dev` on a real session). The headless desktop has no seat keyboard and no window
  decorations to judge.

To watch an Electron reference test through the existing Linux bridge (Bash):

```bash
DISPLAY="$(< "$XDG_RUNTIME_DIR/piped-display")" ELECTRON_TEST_OZONE_PLATFORM=x11 \
  ELECTRON_TEST_DISABLE_GPU=1 npm run test:e2e
```

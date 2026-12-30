# Git Workbench

A Linux-first desktop Git client built with Tauri, React and Rust. Linux is built and tested;
Windows and macOS builds are configured but have not been built yet.

## Features

- Repository management, tabs and named workspaces.
- Commit graph and search, file history, blame and reflog recovery.
- Unified, split and image diffs; file, hunk and line staging; commits and amendments.
- Branches, tags, remotes, fetch, pull and push.
- Merge conflict resolution, interactive rebase, cherry-pick, revert, stashes and recovery tools.
- Worktrees, submodules, Git-flow, Lean Branching, Git LFS, GPG signing and manual bisect.
- Hosting accounts, GitHub issues/PRs and notifications, and browser handoffs for pull requests.
- Quick Launch, custom commands, external tools, statistics, treemaps and optional AI assistance.
- Light, dark and system appearance.

See the [feature coverage](docs/research/fork-public-surface.md#feature-coverage) for supported scope
and known limitations.

## Installation

Install **Git 2.43 or newer** and make sure it is available on your `PATH`.
Git LFS and GnuPG are optional dependencies for LFS and signing.

For packaged builds, check [GitHub Releases](https://github.com/dochevviktor/git-workbench/releases)
or [CI build artifacts](https://github.com/dochevviktor/git-workbench/actions).

| Platform    | Package | Install                                                                         |
| ----------- | ------- | ------------------------------------------------------------------------------- |
| Linux x64   | `.deb`  | `sudo apt install ./git-workbench-<version>-linux-amd64.deb`                    |
| Linux x64   | `.rpm`  | `sudo dnf install ./git-workbench-<version>-linux-x86_64.rpm`                   |
| Arch Linux  | recipe  | Extract `git-workbench-bin-<version>.tar.gz`, review `PKGBUILD`, `makepkg -si`. |
| Windows x64 | NSIS    | Configured, not built yet.                                                      |
| macOS 14.5+ | `.dmg`  | Configured, not built yet.                                                      |

The packages use the system's WebKitGTK 4.1 and need `bubblewrap` and `xdg-dbus-proxy` for the
web view's sandbox; the package managers install them. The `.deb` needs Ubuntu 24.04, Debian 13 or
newer. On Ubuntu it installs an AppArmor profile, because Ubuntu lets only programs with a profile
create the user namespaces that the sandbox is built from. There is no AppImage: its bundled web view
cannot start the sandbox.

The Arch recipe repackages the release's `.deb` and depends on Arch's own WebKitGTK. Every release carries a
`PKGBUILD` with the checksum of its `.deb`, and an archive with the `.SRCINFO`, ready for an AUR
repository named `git-workbench-bin`. Nothing is published to the AUR automatically.

Downloads include `SHA256SUMS`. Updates are manual.

Open an existing repository, initialize one or clone a remote. Existing repositories open for browsing;
choose **Trust Repository…** to enable working changes and network operations.

## Development and build

Use **Node.js 24.13+ within the Node 24 line**, **npm 11+**, **Rust 1.85+** with cargo, **Git 2.43+**
and the [Tauri system dependencies](https://tauri.app/start/prerequisites/) (WebKitGTK 4.1 on Linux).

```sh
git clone https://github.com/dochevviktor/git-workbench.git
cd git-workbench
npm ci
npm run dev
```

Development runs the Tauri application against the vite development server with React Fast Refresh;
the Rust backend is rebuilt when its sources change. On Windows, use `npm.cmd` if PowerShell blocks
`npm.ps1`.

```sh
npm run check          # Type checks, lint, formatting and JavaScript-side tests
npm run lint:rust      # cargo clippy for the workspace, warnings refused
npm run test:rust      # cargo test for the workspace
npm run build          # Type checks and the renderer bundle Tauri embeds (out/tauri)
npm run test:e2e       # Build a test build and run the end-to-end tests headless
npm run package        # Build the host platform's packages into release/
npm run package:dir    # Build the release binary without packaging it
npm run test:package   # Check the built packages and start the application from each
```

The backend and the shell are in `src-tauri/` (a core crate without a Tauri dependency, and the
shell crate); the renderer is in `src/frontend/react`; the IPC contract both sides validate against
is in `src/common/ipc`. Linux packaging produces a deb and an rpm; build installers on their
respective operating systems. Local packaging does not publish a release. `package.json` is the
sole source of the application release version.

The application was an Electron one until December 2026. See the
[migration record](docs/reviews/tauri-migration.md) for what is left of the move, and the
[record of defects, limits and differences](docs/reviews/tauri-migration-defects.md).

End-to-end tests run on a private headless desktop and never open a window on yours. Run
`npm run test:capabilities` to inspect available test tools.

See [contributor instructions](AGENTS.md) for local testing,
[architecture](docs/architecture.md) for the code structure, and
[release documentation](docs/reviews/ci-releases.md) for packaging and publication details.
Development progress lives in the [implementation plan](docs/implementation-plan.md) and
[review records](docs/reviews/).

## Inspiration and credits

With thanks to the developers of [Fork](https://fork.dev/) for the inspiration. Git Workbench began
as an independent attempt to bring a Fork-like experience to Linux, with Windows and macOS as
further targets.

Fork screenshots served only as visual references during development. The application code and
visual assets were authored independently: no Fork source code was used, decompiled or reverse
engineered. Reference screenshots and supporting evidence are retained locally and are not bundled
with the application. The [research record](docs/research/fork-public-surface.md) documents the
screenshot references, public documentation and supplied workflow observations.

Git Workbench is an independent project and is not affiliated with or endorsed by Fork.

## License

[MIT](LICENSE).

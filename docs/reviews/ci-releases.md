# CI, installers and releases

How the Tauri application is checked, packaged and published. The Electron packages and their hosted runs
up to version 1.0.0 are described in the [earlier record](ci-releases-electron.md). What the migration
verified by hand is in the [migration record](tauri-migration.md).

## Packages

| System  | File                                                                          | Contents and needs                                                                                                        |
| ------- | ----------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------- |
| Debian  | `git-workbench-<version>-linux-amd64.deb`                                     | Ubuntu 24.04, Debian 13 or newer, x64. Uses the system's Git and WebKitGTK 4.1; brings an AppArmor profile for Ubuntu.    |
| Fedora  | `git-workbench-<version>-linux-x86_64.rpm`                                    | x64. The same program and dependencies.                                                                                   |
| Arch    | `PKGBUILD`, `git-workbench-bin.SRCINFO`, `git-workbench-bin-<version>.tar.gz` | x86_64. Repackages the `.deb` of the same release and depends on Arch's WebKitGTK.                                        |
| Windows | `git-workbench-<version>-win-x64.exe`                                         | NSIS installer for the current user, x64. Brings MinGit for a system without Git and fetches WebView2 when it is missing. |
| macOS   | `git-workbench-<version>-mac-universal.dmg`                                   | macOS 14.5 or newer, Intel and Apple Silicon. Needs Git 2.43 or newer.                                                    |

There is no AppImage: WebKitGTK's sandbox cannot start from one, and it is not turned off to make one work.
The Windows installer is unsigned. The macOS application has an ad-hoc signature and is not notarized. Both
systems warn at the first start. Updates are manual.

`SHA256SUMS` covers every file. `artifact-manifest.json` records the source commit, the version, the digest of
the lockfile and the size and digest of each file.

## The workflow

`.github/workflows/ci.yml` runs for every push, for pull requests and by hand.

| Job               | System                | What it does                                                                                                                                                          |
| ----------------- | --------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `validate`        | Linux, Windows, macOS | Types, lint, format, and the unit tests of the renderer, the contract and the scripts.                                                                                |
| `backend`         | Linux                 | Clippy, the Rust tests and the contract check with the samples they record.                                                                                           |
| `desktop`         | Ubuntu 24.04          | The end-to-end suite on a private headless desktop.                                                                                                                   |
| `package`         | Ubuntu 24.04          | Builds the `.deb` and the `.rpm`, installs the `.deb`, starts it with Ubuntu's restriction of user namespaces in force, and starts the application from each package. |
| `other-platforms` | Windows, macOS        | Clippy, the Rust tests and the installer.                                                                                                                             |
| `release-assets`  | Linux                 | Collects the installers, writes the Arch recipe and the checksums, and builds the recipe in an Arch container without network.                                        |
| `publish`         | Linux                 | Only on the default branch: creates a draft release for the commit, uploads and compares every file, then publishes it and its tag.                                   |

Every run keeps its installers and reports as artifacts for 14 days, also on a branch that publishes nothing.

A package needs the glibc of the system it was built on or a newer one. The Linux packages are therefore built
on Ubuntu 24.04, the oldest Ubuntu whose Git (2.43) the application supports.

## Version and publication

- The version is `major.minor.patch` in `package.json`; `src-tauri/Cargo.toml` and the lockfiles carry the same.
  Suffixes are refused, because no order for Arch's `pkgver` is defined for them.
- A push to the default branch publishes when its version is newer than every published one. An equal or older
  version skips the publication; everything else still runs.
- A push publishes the installers of all systems or nothing. A run started by hand with `linux_only` may release
  for Linux alone.
- Tags are never moved and published files never replaced. An interrupted release continues only from its own
  draft and commit; otherwise raise the version.
- The job that publishes is the only one with `contents: write`. Pull requests get no publishing token, and the
  script refuses to run outside GitHub Actions.

## Arch and the AUR

`scripts/package-aur.ts` writes the recipe from the finished `.deb` and its checksum; `scripts/verify-aur.ts` lets
`makepkg` build it in a container, compares `.SRCINFO` with what `makepkg` prints, and checks that Arch has every
dependency. The recipe has no maintainer line; add one before submitting it.

To publish it, extract the archive of a release into a clone of the AUR repository `git-workbench-bin`, commit
`PKGBUILD` and `.SRCINFO`, and push. That is not automated, and nothing has been submitted.

## Optional settings

The repository variable `GIT_WORKBENCH_MAINTAINER` (`Public Name <public@example.org>`) names a contact in the
`.deb` and the `.rpm`. It is blank for now.

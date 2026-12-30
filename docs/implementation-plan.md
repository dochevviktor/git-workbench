# Git Workbench implementation plan

Request-option persistence (2026-10-25): reusable workflow options now retain the last explicit
choice globally across repositories, workspaces, windows and restart, including Cancel. Reset Branch
always starts at Mixed. The [alignment record](research/fork-catalogue-alignment.md#request-option-persistence--2026-10-25)
distinguishes observed merge retention from the broader user-requested policy. Verification is
recorded in the progress ledger; native-platform and broader P14 gates remain unchanged.

Performance optimization (2026-10-25): the [application/CI review](reviews/performance-optimization.md)
records bounded F05/F09/P14 improvements: reused collapse ancestry, early syntax-size checks, reduced
working-diff status visibility with submodule snapshot preservation, and one typecheck/bundle pass
per CI OS. Existing scale budgets and platform/release gates remain. Verification and the initial
export-test timing failure are recorded in the progress ledger; P14 remains partial.

Branch-use follow-up (2026-10-15): correct F12/P05 checkout conflict reporting, sidebar multi-selection
and missing-upstream presentation, with F15/F17/P06 abort-to-source recovery and bounded P14 performance
work. The source-return option is explicitly requested behavior; the catalogue's captured Abort stayed
on the destination. [Alignment and evidence](research/fork-catalogue-alignment.md#branch-use-correction--2026-10-15)
retain this distinction and native-platform limits. Verification is recorded in the progress ledger.

CI toolbar correction (2026-10-09): [packaged native failures](reviews/ci-releases-electron.md#compact-toolbar-correction--2026-10-09)
at `5d27bc6` share an accessible-name change at compact widths. Explicit toolbar action labels and
a three-width native/package regression address it. The first hosted rerun also exposed a watcher-limit
notification failure, corrected with a controlled regression. Final hosted validation, installer
uploads, complete bundle assembly and Arch verification pass on `2c64340`. P14 remains partial.

CI release-validation correction (2026-10-08): [first hosted-run failures and fixes](reviews/ci-releases-electron.md#first-hosted-run-correction--2026-10-08)
records successful native installer generation at `efedbb4` and validation failures that blocked
uploads/publication. Corrections drain directory-watcher resources, use cross-platform test commands,
respect responsive editor width, reconcile intentional window shutdown and align one Windows Git-flow
integration deadline. Release policy and P14's wider gates remain unchanged; native reruns are required.

CI distribution follow-up (2026-10-08): [versioned installers and Arch packaging](reviews/ci-releases-electron.md)
extends the green three-OS CI with native installer artifacts and version-gated GitHub Releases.
Local Linux packaging, sandbox smoke, Arch recipe construction and release-policy tests are verified;
the new hosted Windows/macOS packaging and actual publication need their first run. P14 remains partial.

Fifth CI correction (2026-10-08): [history-menu readiness](reviews/cross-platform-portability.md#fifth-ci-failure-follow-up--2026-10-08)
records green Windows/macOS jobs and Linux packaging at `6d9c4a4`, with one remaining F19 desktop
failure. Commit menus now refresh their captured loading state through the existing scoped menu
handle, retaining their target and respecting dismissal/replacement. Controlled mouse/keyboard
regressions join native/package smoke. A new hosted run is still required; P14 remains partial.

Fourth CI correction (2026-10-08): [hunk-refresh and harness evidence](reviews/cross-platform-portability.md#fourth-ci-failure-follow-up--2026-10-08)
records the green Windows job at `eb0702b` and the distinct remaining macOS/Linux failures. Hunk actions
retain the displayed snapshot during refresh; controlled gates keep real Git checks while removing
per-command Node startup overhead. Native smoke and package checks include the new click/stale-file
regressions. The latest correction still needs a hosted rerun; P14 remains partial.

Third CI correction (2026-10-08): [hosted results and reference-readiness fixes](reviews/cross-platform-portability.md#third-ci-failure-follow-up--2026-10-08)
records a green macOS job and passing Linux package/sandbox checks at `facdfb2`. The remaining desktop
failures lead to matching-HEAD reference actions, fresh Create Branch reviews, visible stale refusals
and a Linux-only AppImage flag regression alongside native sandbox checks on every OS. Four controlled
reference regressions are included in native smoke and package verification. P14 stays partial.

CI correction (2026-10-08): [remaining runner failures and fixes](reviews/cross-platform-portability.md#second-ci-failure-follow-up--2026-10-08)
addresses Unix socket limits, GPG fixture homes, AppImage sandbox enforcement, native smoke menus,
gated-test deadlines and Quick Launch readiness. Local check (718 tests), build, full routine desktop
suite (88 scenarios), AppImage creation and eight package scenarios pass. Hosted Windows/macOS reruns and P14's broader gates
remain outstanding; no phase status is promoted.

CI correction (2026-10-07): [fixes and local verification](reviews/cross-platform-portability.md#ci-failure-follow-up--2026-10-07)
address credential-file symlinks, canonical temporary paths, LFS attribute mapping and fixture cleanup,
and add sandbox setup plus failure archives to CI. Local check/build/package and focused desktop/package
verification pass; hosted Windows/macOS and the privileged Linux CI route still need a rerun. P14 stays partial.

Cross-platform review (2026-10-06): [portability corrections and verification](reviews/cross-platform-portability.md)
extends the Windows follow-ups with environment filtering, symlink conflicts, Git termination, explicit
paths, macOS file-open/shortcut handling and native CI coverage. P14 remains partial; native macOS
execution and the broader release gates are not inferred from Windows or synthetic tests.

Windows implementation follow-up (2026-10-01): [OS-aware verification and supported workflows](reviews/windows-compatibility.md)
supersedes the initial Windows exclusions below. F32/F33/F37 now have Windows process adapters;
untracked diffs/images, literal search and historical Save As have native path fixes. Shared tests
remain enabled, with capability-based exclusions for POSIX semantics and optional installed tools.
P14's live-service, clean-host, signing and broader native-device gates remain partial.

Windows verification extension (2026-10-01): the [Windows portability audit](reviews/windows-portability-audit.md)
records this host's application, E2E and NSIS installation checks. Background index-refresh loops and
inconsistent worktree path identities are corrected; test configuration and common fixtures are portable.
That initial checkpoint retained failing tests and unsupported workflows; the implementation follow-up
above records their corrections. Historical Linux verification below is unchanged, and P14 remains partial.

P14 audit (2026-10-01): the [release audit](reviews/p14-release-audit.md) records all F01–F38 scopes,
reference/test links and remaining unknowns. Corrections cover IME-triggered commits, modal shortcuts,
accessibility contrast/tab semantics, renderer-crash recovery, the post-commit Amend refresh race,
unsupported LFS refetch and repeated rejected credentials. The 100k/1k graph, 60k-line diff, monorepo/watcher/worktree and statistics benchmarks
pass. Independent icons, bundled-dependency notices, local unsigned AppImage/deb preparation and sandboxed
package checks are implemented. **P14 remains partial** for the native desktop/AT/IME/keyring, live-service
and release-identity/budget agreement gates in the handoff. A container is not a clean-host desktop
matrix; the deb has marked installation-test metadata until a public contact is supplied.

Final P14 local verification: clean `npm ci`, `npm run check` (700 tests with Git LFS 3.8.0; three
scale skips), build, all 86 routine headless desktop scenarios (four explicit skips), separate scale
benchmarks and final AppImage/installed-deb smoke/security checks pass. The handoff retains the earlier
failures, controlled reproductions, correction evidence and unverified acceptance criteria.

P12 completion (2026-10-01): the [productivity/workspace handoff](reviews/p12-productivity-workspaces.md)
closes the requested Linux phase scope. Named workspaces own separate windows, tabs, colors and saved
layouts. Preferences completes supported General/Commit/Git controls, scoped signing/template defaults,
embedded tool/command editors and shortcut customization. Background command output/cancellation,
default historical-file tool shortcuts, reviewed Commit and Push, safe checkout submodule updates and
persisted Lean base choices are verified. The catalogue comparison and explicit retention matrix retain
unknown Fork variants and native-platform gates. `npm run check` passes 670 tests with six existing skips;
build passes; the full headless suite passes 80 routine scenarios with three existing opt-in skips.
All 13 affected desktop scenarios pass after the final target/layout corrections, and the last General
page sizing adjustment passes all three settings/workspace scenarios. No automatic test retries were used.

P11 review follow-up (2026-09-30): the [hosting correction](reviews/p11-hosting.md#review-correction--2026-09-30)
records the previously omitted F16 failure and its controlled startup reproduction. Corrections cover
credential management with damaged preferences, required Bitbucket scopes, retained notification retry
deadlines, independent browsing cursors and initial reference-menu readiness. The earlier blanket green
verification statement is superseded. `npm run check` passes 660 tests with six skips; build passes;
the full headless suite passes all 78 routine scenarios with three skips, no failures and no automatic
retries. The original merge/rebase Git assertions remain intact. Live/provider/keyring/platform and
uncaptured Fork variants remain unclaimed.

P07 focus follow-up (2026-09-29): the [stability correction](reviews/p07-focus-stability.md) resolves
the intermittent rebase-action failure retained by P10. Delayed focus restoration could send a newer
row's shortcut to the previously moved/edited commit. Focus now settles with the DOM update; four
controlled failures pass after the fix, with an additional keyboard-navigation regression. All 27
repeated P07 scenarios pass with the original Git assertions unchanged. `npm run check` passes 630
tests (one opt-in skip), build passes, and the full headless suite passes all 72 routine scenarios
(two existing opt-in skips), without failures or automatic retries.

P10 completion (2026-09-29): the [rich-diff/LFS/signing handoff](reviews/p10-rich-diffs-lfs-signing.md)
supersedes the bounded F24/F27/F28 limitations for the Linux phase. Additional raster formats and
restricted SVG, zoom/pan, cached LFS images, on-demand exact payload retrieval, authenticated object
transfers, tracking rules, ownership-checked locks and atomic GPG defaults are implemented and verified.
The Fork comparison corrected LFS card framing/metadata and retained bottom image mode controls.
`npm run check` passes 630 tests (one opt-in skip), build passes, and all eight targeted desktop
scenarios pass. The broad suite records 66 passes, two opt-in skips and one intermittent P07 scenario;
that scenario also fails on the untouched starting commit, at a different keyboard-action assertion.
The P07 follow-up above closes that failure; the handoff retains the historical results and
native-platform/format/provider limits.

P09 test follow-up (2026-09-29): the [stability correction](reviews/p09-test-stability.md) resolves
history paging interrupted by unchanged refreshes, displayed-patch copying disabled during refresh,
and premature fixture checkout after merge. All 12 repeated targeted scenarios pass with unchanged
pixel tolerances and independent Git assertions. `npm run check` passes 618 tests (one opt-in skip),
build passes, and the complete headless Electron suite passes all 65 routine scenarios (two opt-in
skips), with no failures or automatic retries.

P09 completion (2026-09-29): the [topology/Git-flow handoff](reviews/p09-topology.md) supersedes the
earlier bounded F22/F23/F25 limitations within the Linux phase. Safe linked/detached worktrees and
lock/unlock, nested submodule lifecycle and compact pointer history, missing/interrupted updates,
gitlink conflicts, and all three Git-flow lifecycles with durable finish recovery are verified.
Feature finish now leaves production unchanged. `npm run check` passes 618 tests (one opt-in skip),
build passes, and every P09/legacy topology scenario plus desktop smoke passes. The initial full-suite
failures are resolved by the follow-up above. The handoff retains their historical results and all
native-platform/exact-parity limits.

P08 Bisect follow-up (2026-09-26): the [refresh correction](reviews/p08-bisect-refresh.md) fixes
Start/Good/Bad clicks lost during background reads. Last-validated context remains actionable while
reads refresh; actual mutations retain a synchronous action lock and backend snapshot validation.
Controlled pointer/refresh tests verify normal execution and refusal to classify a changed checkout.
Verification: `npm run check` passes 603 tests (one opt-in skip), production build passes, and the full
headless Electron suite passes all 62 routine scenarios (two opt-in skips), including P03 and Bisect.

P03 viewport verification follow-up (2026-09-26): the [correction record](reviews/p03-viewport.md)
resolves the inherited 914-pixel assertion. The test now waits for the selected commit's reveal before
measuring a visible anchor. Repeated prepend, virtualization, collapsed-branch and zoom cases retain
the original pixel tolerance. Application behavior and phase scope are unchanged.

P08 completion (2026-09-26): the [investigation handoff](reviews/p08-investigation.md) supersedes
the bounded F20/F21/F26/F36 limitations below for Linux. Directory/selected-code history, compact
History/Blame timelines, original-path attribution, exact historical Save As, cancellable search,
named reflog recovery and advanced patch import/export are verified within the phase requirements.
Public-only semantics are independently specified; native platform and unobserved Fork variants stay P14.

P07 completion (2026-09-26): the [interactive-rebase handoff](reviews/p07-interactive-rebase.md)
supersedes the bounded F18 limitations below. The Linux phase now verifies the catalogue-aligned editor,
quick actions, combined messages, dependent refs, explicit merge preservation, published-history review,
retained backups and Edit/conflict recovery across restart. Broader Fork/platform parity remains P14.

Initial baseline: 2026-09-16. **Realigned: 2026-09-20**, using the supplied Fork Windows **2.22.0.0**
black-box catalogue. Target: an independently implemented Linux-first desktop Git client covering the
captured Windows workflows and the separately documented public feature families.
[Research and feature IDs](research/fork-public-surface.md) define the target;
[catalogue alignment](research/fork-catalogue-alignment.md) maps all 82 topics, corrections and limits;
[architecture](architecture.md) defines the boundaries. Capture IDs such as P0-022 are research topics,
not project phases P00–P14.

**F17 in P06 — conflict-state inspection and the built-in conflict helper — is implemented and verified
within the bounded text-conflict scope in the [F17 handoff](reviews/f17-conflict-helper.md). F18 in P07
is implemented and verified within the bounded interactive-rebase scope in the
[F18 handoff](reviews/f18-interactive-rebase.md), and F19 in P06 is implemented and verified within the
bounded cherry-pick/revert/reset scope in the [F19 handoff](reviews/f19-history-operations.md).** The
user-authorized single F01–F16 correction pass is also implemented and verified in the
[correction record](reviews/f01-f16-catalogue-corrections.md). Broader feature-family scope and
unobserved variants remain partial; later features have not been silently included or completed.

**F20 in P08 — bounded lost-commit/reflog inspection and recovery mode — is implemented and verified
within the scope in the [F20 handoff](reviews/f20-reflog-recovery.md).** Reflog expiry, named branch/tag
recovery variants, and the broader P08 investigation family remain partial.

**F21 in P08 — bounded rename-aware file history and Blame inspection — is implemented and verified
within the scope in the [F21 handoff](reviews/f21-file-history-blame.md).** Directory/selected-code history,
copy and broader navigation variants remain partial or unverified.

This is a staged product plan. The foundation and initial local F01/F02/F03 slices are complete enough
to exercise the shell, without declaring those features complete. A usable daily Git client is the P06
checkpoint after the outstanding P01–P05 daily-use prerequisites are verified; it is not full Fork
parity. Later phases cover the remaining captured and publicly documented families.
Unknown behavior is recorded in research and must not be invented and labeled equivalent.

P06 completion checkpoint (2026-09-24): merge/rebase conflict previews, the catalogue-aligned top
operation banner and side cards, wide two-input/result helper, text/delete/rename/binary/submodule
choices, file/hunk/line stashes, durable stash application recovery, no-commit/empty history-operation
recovery, mainline selection and safe reset variants are verified for Linux. The
[P06 handoff](reviews/p06-merge-recovery.md) supersedes the earlier bounded F15/F17/F19 descriptions
within the phase requirements. P07 interactive-rebase extensions and P14 platform/parity questions
remain separate. Its verification record also retains unrelated full-suite failures rather than
claiming a completely green application-wide UI matrix.

Review checkpoint (2026-09-19): the audit reproduced mutation-target, operation-lifetime, refresh,
credential-display, and layout defects, and identified missing checkout/pull/fast-forward workflows.
The research correction adds public checkout evidence and records that the complete Pull screenshot
was already available. The [remediation record](reviews/f01-f13-review.md#remediation-verified--2026-09-19)
now closes R1–R12 and verifies the requested branch workflows, including the minimum pull/stash recovery
support and a PR browser handoff brought forward from later phases. F01–F13 still denote partial slices,
not completed feature families.

Catalogue checkpoint (2026-09-20): all 7,295 portable-manifest entries passed size/SHA-256 verification;
82 topic summaries, 275 findings and their limits were reviewed, with representative original screenshots
and focused source inspection. The audit confirms tab-layout and empty-message-tag mismatches and adds
missing state-level requirements. **No implementation status is promoted.** Historical verification
records below remain valid for their original scope; they do not verify catalogue parity. F38 now tracks
the captured Lean Branching menu separately from Git-flow. Its independently specified local
execution workflow is recorded in the [F38 handoff](reviews/f38-lean-branching.md); captured Fork
execution outcomes remain unresolved.

Implementation checkpoint (later 2026-09-20): the single F01–F16 request is verified through 295 routine
tests, production build and nine headless Electron scenarios; the separate 100k-commit/1,002-ref scale
test also passes. Catalogue corrections and deliberately retained adaptations are itemized in the
[F01–F16 record](reviews/f01-f16-catalogue-corrections.md). The runner's scale-allocation defect was fixed
without relaxing memory limits. Phases stay partial where their broader criteria are not yet verified.

Interaction follow-up (2026-09-20): corrected hunk hover regions and horizontal scrolling, added
bounded vertical details resizing with hide/restore and a separate read-only commit-details window,
and split the Branch/Stash toolbar buttons into primary and menu actions. The
[follow-up record](reviews/f01-f16-catalogue-corrections.md#interaction-follow-up) links the observations,
implementation and verification. `npm run check` passes 301 tests; production build and all ten
headless Electron scenarios pass. F17 is verified within the bounded scope in its handoff.

F18 implementation checkpoint (2026-09-20): added a typed newest-first interactive-rebase plan,
reorder/action/message editing, autosquash, root and empty-commit handling, controlled sequence-editor
execution, backup artifacts, explicit local-change recovery, conflict abort, and Edit → Amend → Continue
state. The [F18 handoff](reviews/f18-interactive-rebase.md) records P1-023/P1-024 traceability and
the deliberate merge-preservation/dependent-reference limits. `npm run check` passes with 312 tests and
one existing skip, `npm run build` passes, and the headless Electron suite passes 12 scenarios. P07
remains partial because the handoff deliberately excludes merge preservation and dependent-reference
updates.

F19 implementation checkpoint (2026-09-20): added typed preview/CAS plans, single-commit cherry-pick and
revert with merge-parent selection and no-commit options, operation-specific conflict labels, durable
Recovery Continue/Abort, and Soft/Mixed/Hard reset with a retained tracked-change Recovery copy for Hard.
The [F19 handoff](reviews/f19-history-operations.md) records P1-022/P1-025–027 traceability and the
deliberate single-commit, untracked-reset, and broader Fork-variant limits. `npm run check` passes with
320 tests and one existing skip, `npm run build` passes, and all 13 headless Electron scenarios pass.
P06 remains partial because the broader conflict-family and platform matrices are not verified.

F20 implementation checkpoint (2026-09-20): added a typed, bounded reflog history mode with lost-commit
paging, direct navigation, a dimmed-row Exit banner, and View-menu entry. Lost rows reuse full-ID branch,
tag, checkout, patch, cherry-pick, revert, and F19 preview/CAS reset actions. `npm run check` passes with
322 tests and one existing skip; production build and all 14 headless Electron scenarios pass. Disposable
Git tests and the F20 Electron scenario verify mode entry/Exit, normal-history exclusion, Mixed Reset
recovery, index/worktree semantics, and refresh. Reflog expiry and named branch/tag variants remain
outside this bounded verification; P08 remains partial.

F21 implementation checkpoint (2026-09-20): added typed, bounded rename-aware file History and Blame
inspectors, exact committed historical diffs, line attribution, revision selection, Blame Back/Forward,
and linked read-only commit details. `npm run check` passes with 325 tests and one existing skip; production
build and all 15 headless Electron scenarios pass. Disposable Git tests and the F21 Electron scenario
verify old/new filename traversal, blame content, unsafe path rejection, inspector routing, and unchanged
HEAD/worktree state. Directory/selected-code history, copies, restart persistence, and general main-graph
Back/Forward remain outside this bounded verification; P08 remains partial.

F22 implementation checkpoint (2026-09-20): added typed worktree topology reads and common-directory-
serialized create, local/remote checkout, remove, and prune operations with occupied-branch, current,
main, dirty, locked, missing, and stale-registration states. The Worktrees sidebar, linked-tab marker,
branch/remote context routes, safe force-removal dialog, and file-manager handoff are independently
authored. Disposable Git tests cover the lifecycle and the F22 headless Electron scenario covers
create/open/remove/tab cleanup. The bounded handoff is in [F22 worktrees](reviews/f22-worktrees.md);
detached creation, lock/unlock, nested worktrees, and F23/F25 remain outside this slice and P09 remains
partial.

F23 implementation checkpoint (2026-09-20): added typed recursive submodule reads and common-directory-
serialized add/init/update/sync/remove operations with parent HEAD/index/child revision comparison,
dirty-child paths/counts, detached/missing/conflict states, stale snapshots, exact removal guards, and
an explicit local file-transport allowance for the user-selected action. The Submodules sidebar,
dirty-child revision card, nested path projection, `parent: child` tab handoff, and Add Submodule dialog
are independently authored. Disposable Git tests cover clean/dirty/changed/missing state, successful
local Update, dirty refusal, force removal, parent preservation, and `.gitmodules` cleanup; the F23
headless Electron scenario covers the captured dirty-child/navigation flow and successful local Update.
`npm run check` passes with 333 tests and one existing skip; production build and all 17 headless
Electron scenarios pass. The bounded handoff is in [F23 submodules](reviews/f23-submodules.md). Nested mutation, missing-object,
interrupted-update/cancellation, and submodule-conflict continuation variants remain unverified; P09
remains partial.

F24 implementation checkpoint (2026-09-20): added bounded local Git LFS pointer/materialized-state
inspection, optional `git lfs install --local`, historical payload metadata, native Save As with streamed
SHA-256 verification, cancellable progress, and Changes/File Tree LFS cards. Disposable Git tests and
the F24 headless Electron scenario prove exact payload bytes/hash and unchanged pointer, worktree, and
status state. The bounded handoff is in [F24 LFS](reviews/f24-lfs.md). Authenticated/remote transfers,
push, locks, track/untrack editing, and remote missing-object recovery remain outside this slice; P10
remains partial.

F25 implementation checkpoint (2026-09-20): added a typed native Git-flow context and operation path for
conventional `gitflow.*` configuration, initialization, feature/release/hotfix start, and finish. Finish
supports annotated release/hotfix tags, optional develop back-merges, no-fast-forward selection, branch
retention, clean/stale/pending-operation capability guards, and structured conflict/identity/name refusals.
The Git-flow toolbar/menu and dialogs are independently authored; no external git-flow executable is
required. Disposable Git tests and the headless Electron scenario complete and assert all three lifecycles.
The bounded handoff is in [F25 Git-flow](reviews/f25-git-flow.md). Topic rebase, publish/track/delete-remote,
automatic stash/reapply, specialized conflict continuation, and worktree-owned topic branches remain
outside this slice; F38 Lean Branching remains separate.

## Progress ledger

Tauri migration, 2026-12-30 (platform change, all phases): the Electron main/preload processes and
the TypeScript backend are replaced by a Tauri 2 shell and a Rust backend that answers all
**158 request channels**; the renderer, contract and channel names are unchanged. The Electron
application and its TypeScript backend are removed. On Linux `cargo test --workspace` passes
**2505 core unit tests** plus 21 integration and 69 shell tests, clippy is clean for Linux, Windows
and macOS, `npm run check` passes **189 tests with one capability skip**, the production build
passes, and **126 headless Tauri scenarios** pass with three opt-in benchmarks skipped: the
Electron suite is ported. The Rust, end-to-end and package checks also pass on Ubuntu 24.04 with the
oldest supported Git (2.43). In CI at `ce1ba4d` all Linux jobs pass (**2518 core tests**, **132
end-to-end tests**), and on Windows **2255 core tests** pass and the installer is built; on macOS one of
2509 core tests failed at `85b9722` and is corrected, but not run again yet. This is not a phase
completion: the application has not been used on Windows or macOS, and live providers and a real desktop
session are unverified. The 204 defects of the original backend that
were carried over are corrected or, in a few cases, kept as limits with the reason. P14 stays partial. See the
[migration record](reviews/tauri-migration.md) for evidence and remaining work.

Ollama model discovery, 2026-10-25 (F37/P13 follow-up): `npm run check` passes
**789 tests with 13 capability/benchmark skips**, production build passes, and all **four focused
headless Electron scenarios** pass (model discovery, F37 API workflow, P13 providers/persistence/amend,
and desktop/preload smoke). Explicit connection populates an installed-model selector; refresh,
empty/failure states, timeout, cancellation, late replies, disabled restart and remembered-model
verification are covered. Light/dark/narrow captures were compared with the original settings
reference and existing public Commit preferences image. The initial typecheck caught an optional-id
construction mismatch, corrected before these final gates. This is a bounded independent extension;
live Ollama and native-platform compatibility remain unverified, and P14 stays partial. See the
[follow-up record](reviews/p13-statistics-ai.md#ollama-model-discovery--2026-10-25).

Request-option persistence, 2026-10-25 (F34 and operation forms): `npm run check` passes
**767 tests with 13 capability/benchmark skips**, and production build passes. All **55 selected
headless Electron scenarios** pass across the verification runs, including four new preference
regressions, desktop/preload smoke, signing, network, stash, merge/rebase, history, patch, worktree,
submodule, Git-flow, hosting forms, statistics and workspace workflows. The new cases cover Cancel
and Escape, repository changes, live cross-workspace propagation, full restart, actual staged/untracked
stash-and-checkout restoration, malformed storage, fresh Mixed Reset and its hard confirmation, and
the single-branch Push target after another window changes the saved multiple-branch choice.

The initial new checkout scenario reached a sidebar action before the post-operation reference read
completed; it now waits for the existing Branch action readiness. The initial patch scenario assumed
the destination reset to File; it now asserts retained Clipboard and explicitly selects File. Network
tests likewise select their intended tracking/fast-forward options after verifying retention. Original
Git assertions remain. Final preference/patch runs pass without automatic retries. This is a bounded
user-requested retention correction, not a new whole-phase completion. Native Windows/macOS and live
provider/LFS variants remain unverified for this change; P14 remains partial.

Toolbar/Activity correction, 2026-10-25 (F03/F14): removed automatic Activity openings and centered
the repository control against the window using equal side groups. `npm run check` passes
**767 tests with 13 capability/benchmark skips**, the production build passes, and all **32 targeted
headless Electron scenarios pass**, including preload smoke, network refusal/success, stash,
merge/rebase, history and workspace workflows. The toolbar regression covers responsive centering,
long workspace names and accessible commands; a final sizing follow-up also preserves the existing
720px CSS minimum. [Reference alignment](research/fork-catalogue-alignment.md#toolbar-and-activity-correction--2026-10-25)
records the user's clarification, sampled Windows evidence and Linux visual comparisons.
Native Windows/macOS remain unverified for this correction; no phase status is promoted.

Performance run, 2026-10-25: `npm run check` passes **767 tests with 13 capability/benchmark skips**,
production build passes, and the final full headless desktop run passes **102 scenarios with six
explicit skips**, without automatic retries. All five backend/projection scale tests and both browser
scale cases pass. The real CI package path reuses the build successfully; **20 AppImage scenarios
pass with one Windows-only skip**, including sandbox/preload checks. Workflow lint passes.

Measured improvements include long-branch collapse **16,955 → 137 ms**, oversized syntax fallback
**53.2 → 0.96 ms**, and a seven-read tracked-diff median **106.1 → 54.6 ms** with status output
**755,719 → 139 bytes**. CI reduces typecheck passes **3 → 1** and bundle builds **2 → 1** per OS;
hosted wall-clock savings are unverified. The [review](reviews/performance-optimization.md) records
hardware, fixtures, independent repeat measurements, unchanged broad budgets and reproduction commands.
Independent review corrected submodule visibility/staged-snapshot regressions before the final checks.
The initial full desktop run exposed an asynchronous export-file polling race; the test now waits
only on ENOENT while retaining its content assertion and other errors. The clean desktop/package
runs verify that correction; the original trace and failure remain documented. Git LFS is unavailable
on this host. Native Windows/macOS, hosted CI and P14's wider release gates remain unverified;
P14 stays partial and no Fork case-level unknown is promoted.

Branch-use follow-up, 2026-10-15: `npm run check` passes **753 tests with 11 capability/benchmark skips**,
including type/lint/format checks; production build passes. All **24 targeted headless Electron
scenarios pass**, including desktop/preload smoke, with no automatic retries. Disposable tests cover staged/unstaged
checkout conflicts, restart/finish, return/stay abort, moved/occupied source refusal, index-only
fallback, an interrupted return and retention of older stashes. Headless tests cover Ctrl/Cmd/Shift selection, counted review,
warning tooltip, reload/return and a deliberately held post-checkout reference read. An initial
optimization incorrectly rechecked operation-busy state inside its own registered job; the UI suite
exposed it, and queue discovery plus an operation-registry regression correct it. The old stale-branch
test also used the exact title now extended by the requested tooltip; its assertion now verifies that
tooltip while retaining the same Git checks. Removing the completion wait also exposed an F2 request
arriving during reference refresh. Rename/Delete now acquire a fresh review; the held-refresh scenario
verifies that the keystroke survives until its result arrives. Final checks include these corrections.

The 1,000-branch fixture measures **14 → 9 Git processes per clean checkout** (36% fewer); full
reference enumeration uses one process instead of three, and checkout validation skips unused ancestry
counts. Linux backend samples are roughly 50–64 ms and do not establish a significant wall-clock
speedup alone. The controlled UI test proves completion is no longer held by a slow reference refresh.
Native Windows/macOS latency, other large-repository workloads and P14's wider release gates remain
unverified; no entire phase is promoted by this correction.

CI compact toolbar correction, 2026-10-09: `npm run check` passes **736 unit/integration tests with
11 capability/benchmark skips**, build/AppImage creation pass, and **20 packaged scenarios pass with
one Windows-only skip**. The three-width regression reproduces the original accessible-name change
and passes after the correction; it is included in native and packaged smoke. The full desktop suite
passes **99 scenarios with six explicit skips**, without retries. Hosted verification is recorded in
the [CI record](reviews/ci-releases-electron.md#compact-toolbar-correction--2026-10-09).
The first hosted rerun passes macOS native/package checks but exposes a watcher-limit notification
failure. Its correction passes final check (**739 tests, 11 explicit skips**), build/AppImage,
**20 package scenarios** and **eight session/window desktop scenarios**. At `2c64340`, hosted Windows
passes 740 unit tests, 15 native and 20 package scenarios; macOS passes 744, 14 and 19 respectively;
Linux passes 745 unit, 100 desktop and 20 package scenarios. All installer uploads, complete bundle
assembly and Arch verification pass, with explicit skips and no test retries. Default-branch update
and versioned publication remain separate; P14's wider gates remain partial.

CI release-validation correction, 2026-10-08: local check passes **742 unit/integration tests with five
explicit skips**, including the new service/window/tab watcher-shutdown regressions. Build and AppImage
creation pass; the full desktop suite passes **99 scenarios (five skips)** and the final AppImage
passes **19 scenarios (one Windows-only skip)** without retries. All three close routes also pass
three consecutive runs. The
[release follow-up](reviews/ci-releases-electron.md#first-hosted-run-correction--2026-10-08) records packaged checks,
the successful hosted installer builds and the remaining Windows/macOS/publication verification.
P14 remains partial.

CI distribution, 2026-10-08: `npm run check` passes **733 tests with 11 explicit skips**, including
type/lint/format checks. Linux production build/AppImage creation and **19 packaged scenarios
(one Windows-only skip)** pass. The generated Arch recipe passes source checksums, dependency
resolution, `makepkg --printsrcinfo`, an offline package build and package-content/sandbox-permission
checks. Release tests exercise fixture assembly, version conflicts, stale commits, draft retries,
upload failures and checksum validation; `actionlint` accepts the workflow. See the
[release record](reviews/ci-releases-electron.md) for full-check results and unverified hosted/signing/AUR gates.

Fifth CI follow-up, 2026-10-08: the original F19/F20 scenarios and four controlled menu cases pass
three consecutive one-core runs (**18 passes**, no retries). Local check passes **718 tests with five
explicit skips**; production build and AppImage creation pass. The full desktop suite passes **99
scenarios (five skips)**, and the AppImage passes **19 scenarios (one Windows-only skip)**, without retries. See the
[fifth CI record](reviews/cross-platform-portability.md#fifth-ci-failure-follow-up--2026-10-08) for complete
desktop/package results and latest hosted limits. The green native jobs at `6d9c4a4` do not establish
the new revision's hosted status or complete P14's wider release gates.

Fourth CI follow-up, 2026-10-08: local check passes **718 unit/integration tests with five skips**,
and production build/AppImage creation pass. Eleven focused scenarios pass on one CPU core; the six
Bisect/hunk/commit cases pass three consecutive one-core runs (**18 passes**, no retries). The
full desktop suite passes **95 scenarios (five skips)**, and AppImage verification passes **15 scenarios
(one Windows-only skip)**, without retries. The
[fourth CI record](reviews/cross-platform-portability.md#fourth-ci-failure-follow-up--2026-10-08) records
the full desktop/package results and hosted limits. Windows' green `eb0702b` job does not certify
the new corrections or complete P14's broader gates.

Third CI follow-up, 2026-10-08: the hosted `facdfb2` macOS job passes 717 unit/integration tests and
three native smoke scenarios, and Linux passes its eight applicable packaged scenarios. The new
reference corrections pass four controlled regressions plus all four F16 variants and both Linux
sandbox launch modes with one CPU core. Local `npm run check` passes **718 tests with five explicit
skips**; production build and AppImage creation pass. The complete desktop suite passes **93 scenarios
(five explicit skips)**, and the AppImage passes **13 scenarios (one Windows-only skip)**, with no retries. See the
[third CI record](reviews/cross-platform-portability.md#third-ci-failure-follow-up--2026-10-08) for final
desktop/package results and the latest hosted rerun limits. Feature-family and P14 gates remain partial.

CI follow-up verified locally 2026-10-08: **718 unit/integration tests pass (five explicit skips)**,
production build and AppImage creation pass, and **all 88 routine headless desktop scenarios pass**
with five explicit skips and no retries. All five gated failures were reproduced with one CPU core,
then passed under the same constraint; Quick Launch and forced sandbox checks passed three times
with two cores. Real GPG/LFS suites also pass with a long temporary parent. **Eight packaged scenarios
pass with one Windows-only skip**, including launcher and forced-flag sandbox checks. The
[second CI record](reviews/cross-platform-portability.md#second-ci-failure-follow-up--2026-10-08)
retains the observed three-OS failures and hosted verification limits. P14 remains partial.

CI correction verified locally 2026-10-07: **716 unit/integration tests pass (five explicit skips)**,
production build and AppImage packaging pass, **six focused headless desktop scenarios** pass, and
**seven packaged scenarios** pass with one Windows-only skip. The
[CI follow-up](reviews/cross-platform-portability.md#ci-failure-follow-up--2026-10-07) records the
observed failures, changes, artifacts and native/hosted limits. This does not establish a green remote
OS matrix or promote P14's remaining release gates.

Portability review verified 2026-10-06: **704 unit/integration tests pass (10 explicit skips)**,
production build passes, and **nine targeted native Windows Electron scenarios pass** with the
sandbox enabled and no retries. Environment filtering, conflict symlinks, process lifetime, explicit
paths and macOS event/shortcut handling are recorded in the
[cross-platform review](reviews/cross-platform-portability.md). Synthetic macOS coverage and added CI
jobs do not establish native macOS execution or package verification. P14 remains partial.

Windows extension verified 2026-10-01: **697 unit/integration tests pass (10 explicit skips)** and
the complete native desktop suite passes **88 scenarios (four explicit skips)**. OS/capability selection,
F32/F33/F37 native process adapters, Git path/diff corrections and refresh-race fixes are covered in the
[Windows follow-up](reviews/windows-compatibility.md). The unsigned NSIS installer installs/uninstalls
successfully and passes all eight installed-app scenarios. The historical Linux phase statuses below remain;
P14's clean-host, native-device, live-service and public-release gates are still partial.

| Phase | Deliverable                                                          | Status                                                                                                                                                                                                                                           | Depends on                            |
| ----- | -------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | ------------------------------------- |
| P00   | Vite migration, isolated desktop shell, typed IPC, research and plan | Complete (2026-09-16)                                                                                                                                                                                                                            | —                                     |
| P01   | Git runner, capabilities, operations, cancellation, fixtures         | Complete for Linux (2026-09-22); capabilities, trust, queue/process lifetime and Activity verified; see P01 handoff                                                                                                                              | P00                                   |
| P02   | Repository sessions, open/init/local clone, persistence, tabs        | Complete for Linux (2026-09-23); manager organization, scan jobs, watchers, session isolation and persistence/recovery verified; see P02 handoff                                                                                                 | P01 runner/jobs                       |
| P03   | History graph, references, commit details, revision tree             | Complete for Linux (2026-09-23); F04–F07 history/search/revision scope and 100k/1k browser budgets verified; see P03 handoff                                                                                                                     | P02 sessions                          |
| P04   | Changes, diff, staging, commit/amend, safe discard                   | Complete for Linux (2026-09-23); F08–F11 phase scope, syntax, precise staging/discard, composer and catalogue states verified; see P04 handoff                                                                                                   | P01 writes, P02/P03 views             |
| P05   | Branches/tags/remotes, authentication, network operations            | Complete for Linux phase scope (2026-09-23); provider account forms and HTTPS authentication corrected 2026-09-24; see P05 and provider accounts handoffs                                                                                        | P01 jobs, P02/P04, P06 recovery       |
| P06   | Merge/conflicts, stash, cherry-pick/revert, recovery controls        | Complete for Linux phase scope (2026-09-24); conflict families, file/hunk/line stash, restart recovery, mainline/no-commit operations and safe reset verified; see P06 handoff                                                                   | P01/P04/P05 capabilities              |
| P07   | Interactive rebase and history editing                               | Complete for Linux phase scope; focus correction verified 2026-09-29 with controlled shortcut regressions, 27 repeated P07 scenarios and the full 72-scenario suite passing; see P07 handoffs                                                    | P06                                   |
| P08   | Search, history/blame, reflog, bisect, patches                       | Complete for Linux phase scope (2026-09-26); investigation, recovery and patch scope verified; Bisect refresh corrected and all 62 routine Electron scenarios pass; see P08 handoffs                                                             | P03/P04; recovery for mutations       |
| P09   | Worktrees, submodules, Git-flow                                      | Complete for Linux phase scope (2026-09-29); safe topology, nested lifecycle, compact pointer history and durable Git-flow finish verified; full suite green after stability follow-up                                                           | P02/P05, common-repo queue            |
| P10   | Binary/image diffs, LFS, signing                                     | Complete for Linux phase scope (2026-09-29); bounded rich formats/SVG, zoom, cached LFS images, authenticated transfers, tracking/ownership, GPG defaults and protected-agent workflows verified; see P10 handoff                                | P04, safe assets; P05 transfers       |
| P11   | Hosting providers, issues/PRs, notifications                         | Complete for researched Linux matrix; review corrections verified (2026-09-30): credential/preferences isolation, Bitbucket scopes/cursors, polling deadlines and F16 readiness; all 78 routine Electron scenarios pass; see P11 handoff         | P05 auth; browser handoff independent |
| P12   | Command palette, custom commands, external tools, workspace polish   | Complete for Linux phase scope (2026-10-01); workspace windows/layouts, expanded Preferences, command/tool defaults, keyboard and retention verified; see P12 handoff; native/platform parity gates remain P14                                   | P02/P03 plus relevant domain services |
| P13   | Statistics and explicitly enabled AI integrations                    | Complete for independently specified Linux phase scope (2026-10-01): nested statistics, CLI/local AI adapters, saved public choices, prompts and amend verified; live-provider/native/P14 gates remain; see P13 handoff                          | P03 history; P12 tools for AI         |
| P14   | Parity audit, performance, accessibility, Linux release hardening    | Partial (2026-10-09): local audit and hosted three-OS checks, installer uploads and bundle/Arch verification pass; versioned publication, signing and native desktop/AT/keyring/live-service/budget gates remain; see P14 and CI release records | Every claimed workflow                |

The phases retain stable IDs and ownership. The correction sequence below supersedes the previous
strict P00→P14 execution chain: shell/workspace foundations from P12 and large-diff handling from P10
must arrive with the workflows that need them. “Depends on” names required capabilities, not an assertion
that an earlier partial phase is complete. Public-only extensions keep their scope and may follow the
captured core without blocking unrelated work. Keep implementation and research coverage separate.

## Catalogue correction sequence

The **F01–F16 corrections are verified** as of 2026-09-20 within the scope and adaptations in their
record. C04's bounded F17, F18, and F19 slices are verified in their handoffs; advanced C05/C06 work
remains planned. A completed correction does not
complete all of its owning phases. Each implementation handoff records case/finding IDs, original image paths, changed
components/services, validation, and deliberate deviations in the alignment record. Use the catalogue's
current dossiers to find later subcases that resolve earlier capture failures.

| Correction                                | Ownership and prerequisites                                         | Deliverable and acceptance boundary                                                                                                                                             |
| ----------------------------------------- | ------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| C01 — Shell and interaction               | P02/P03/P12; existing sessions, graph and menus                     | Additive repository list plus horizontal tabs, state/shortcut policy, menu availability, splitters and light/dark baselines. No new Git mutation workflows.                     |
| C02 — Local Changes and diff              | P04 plus bounded diff infrastructure; C01 composition               | Complete selection/diff/staging/discard/commit transitions, context/full-file/wrap/popup/Load Diff and external refresh.                                                        |
| C03 — References, remotes and stash       | P01/P02/P05 and F15 in P06; existing jobs/recovery, C02 state model | Correct tag and stash-new-file semantics; checkout/dialogs, local clone, remote activity/cancellation, and separately specified authentication.                                 |
| C04 — Conflicts and history editing       | P06 then P07; C02 staging/composer, C03 refs/jobs                   | Merge modes, two-input/result helper, operation-specific resolution/abort, cherry-pick/revert/reset, then interactive rebase.                                                   |
| C05 — Investigation and advanced surfaces | P08/P09/P10/P12/P13; each slice's domain prerequisites              | Search/History/Blame/Quick Launch, patches, worktrees/submodules, images/LFS, external tools/custom commands and statistics. Split by feature; no single monolithic acceptance. |
| C06 — Cross-feature verification          | P14 plus unresolved infrastructure in P01/P02; verified core slices | State retention matrix, scaling/accessibility, performance, failures and Linux packaging; publish bounded parity and deviation coverage.                                        |

### C01 acceptance — retained criteria and verified core

- Inspect P0-003–013, P2-012–015 and P2-017. Match the shell at comparable client bounds, theme and
  focus. Add a toggled repository list grouped by workspace **alongside** horizontal tabs; both share
  repository identity, active selection and order. Test switching, closing, reopening and drag reorder.
- Replace the assumption that Appearance's Horizontal/Vertical controls mean repository tab orientation.
  Model repository-list visibility and Commit List Layout independently. The latter's alternate outcome
  is not captured: do not enable a placeholder or claim parity from its label alone. Migrate stored tab
  orientation without losing paths/order; retain any exclusive mode only as an explicit project extension.
- Reconcile Windows/Linux view shortcuts (Ctrl+0/1/2, Ctrl+Shift+D), tab cycling/reopen and New Tag
  Ctrl+Shift+G with current tab-number/zoom conflicts. One command map drives labels and handlers;
  execution still requires implemented capabilities. Verify disabled root/current-branch/no-remote states.
- Distinguish hover, active/inactive selection, text selection and keyboard focus. Use measured splitter
  states as references; keep primary controls reachable at the supported Linux minimum. Do not reproduce
  severe clipping or trapped focus. New preferences/Lean Branching/workspace configuration remain
  unavailable until implemented; captured labels alone do not complete those workflows.
- Define the retention matrix before changing persistence: tab order/active repository/window/sidebar
  restore; normal restart selects HEAD and Commit, while drafts and pending recovery survive. Existing
  useful pane-size persistence can remain as a documented deviation. Compare in-session retention
  separately; the catalogue does not establish a universal restore-everything rule.
- Verify disposable-repository Electron scenarios and before/after light/dark captures. Run the phase
  checks below; native Wayland moving/resizing/frame verification remains a manual gate when affected.

### C02 acceptance — local workflow corrections

- Use P0-014–032, P2-004, P2-007 and P2-016. Check selected staged/unstaged side, duplicate partial-file
  rows, filtered count/header, action enablement and next selection after file removal. Preserve the
  existing snapshot-validated backend and prove insertion-only staging with an intermediate index blob.
- Add context increase/decrease, entire-file view, whitespace/symbol controls, unified wrap and split
  availability. Retain line anchors across file/view/repository/layout switches in the captured scope;
  after partial hunk Stage, retain viewport, clear highlight and focus the file row.
- Keep `@@` range lines in the scrolling text flow. Stage/Unstage/Discard controls belong to a separate
  hover/focus outline around changed rows; they must not reserve a permanent header row or scroll off the
  visible diff. Test this with long range labels, long content and full-file/split presentation.
- Add a selection-linked diff popup (Down changes underlying file; Space closes), independent layout
  state and focus return. Add explicit bounded Load Diff with cancellation/error/resource limits.
  The 60,000-line fixture establishes an opt-in state, not the threshold or an unbounded-load policy.
- Finish file/multi-file discard with exact preview, Cancel invariance, recovery and unrelated-work
  preservation. Verify rename-only empty diff, deleted text, binary metadata fallback, normal commit,
  disabled states and read-only amend/cancel; a message-only merge amend preserves tree and both parents.

### C03 acceptance — semantic and dialog corrections

- Use P1-001–015. Correct empty-message Create Tag to produce an annotated object; preserve the ability
  to inspect existing lightweight tags. Test tag object type/message/target, not just the visible label.
- Separate clean checkout's immediate action from dirty checkout choices and detached confirmation.
  Test refusal, successful reapply, reapply conflict and tracked discard. Retain stronger preview/recovery
  safeguards; staged/untracked/ignored behavior outside the capture needs an explicit independent policy.
- Reconcile Save Stash's **Stage new files** option and two-parent/index-parent result with the current
  checked include-untracked implementation. Do not relabel a different Git operation as equivalent.
  Test existing staged work and conflict retention; Fork's full staged-restoration policy remains unknown.
- Add local Clone and Test Connection with reviewed destination, progress, auto-open, failure and Cancel.
  Reconcile Fetch/Pull/Push/remote forms and Activity against the captured states. Preserve local bare-remote
  tests; credential/askpass/keyring work remains required P05 scope but is not established by this catalogue.
- Model cancel-requested separately from terminal outcome and verify remaining local/remote refs. A delayed
  rejecting receiver does not prove accepting-remote cancellation. Keep unfinished Git state authoritative.

### C04 acceptance — operation state machines

- Use P1-006 and P1-015–027. Add FF/No-FF/Squash/Don't Commit modes with distinct parent/index/message/
  pending-state assertions. The don't-commit trial is non-fast-forward; test FF interaction independently.
- Implement two visible source panes above an editable result, operation-aware labels, resolution count,
  disabled Resolve, side selection, write-and-stage and subsequent Commit/Continue. Base content stays
  available to the backend; a permanently visible third source pane is not a captured requirement.
- Cover merge/rebase/stash/cherry-pick/revert conflict continuation and abort from a fresh app launch.
  Test multi-region/manual and non-text conflicts independently; a one-region trial does not prove them.
  Rebase Skip may remain a project capability; an explicit Fork GUI route is still unestablished.
- Then implement P07's newest-first plan, reordered actions, squash/fixup message rules and Edit pause →
  Amend → Continue. Test graph, trees, authors/messages and retained recovery refs. Keep unexercised
  backup/dependent-ref options distinct from verified captured effects.

### C05/C06 acceptance — bounded advanced work and closure

- Implement P1-028–033 and P2-001–011 as individual slices under their owning phases. Search scopes and
  graph highlights, inspector navigation/rename traversal, staged patch application, worktree/submodule
  transitions and local historical LFS retrieval now have concrete references. Do not convert a submodule
  Update failure into successful-init coverage or infer authenticated LFS/locks from local Save As.
- Keep public-only feature families and per-case unknowns visible. F38 Lean Branching entry points need
  a researched or explicitly independent execution specification; they are not Git-flow evidence.
- Test Linux focus, small-window usability and fractional scaling independently. P2-014 is blocked at
  125% DPI; P2-017's 351 commits are navigation evidence, not the 100k/1k performance acceptance.
  P14 closes only after each claimed state has implementation evidence or an explicit deviation/limit.

## How to execute a future request

1. Read the requested correction/phase, architecture, related F-items and repository instructions.
2. Check the current worktree and prerequisite acceptance criteria. Preserve unrelated changes.
3. Read the relevant catalogue dossiers and original cases; inspect the matching PNG/UIA/Git evidence.
   Consult public Fork/Git sources for remaining gaps, preserving dates/platforms. Record case/finding IDs,
   confidence and deliberate Linux adaptations; do not run the historical capture harness.
4. Implement one complete vertical workflow: contracts, service, bridge, UI, failures, and verification.
5. Test with disposable repositories and independent Git CLI assertions. Run `npm run check` and
   `npm run build`; run the Electron smoke test for changes to startup, bridge, or packaging.
6. Update this ledger with actual outcomes and remaining gaps. Mark feature rows implemented only when
   their complete stated behavior is verified; use partial status otherwise.
7. Report what changed, tests performed, limitations, and the next eligible slice.

No phase authorizes publishing releases, uploading repository data, or changing a user's unrelated
repositories. Tests create their own local repositories/remotes. Normal product operations act only
on repositories and actions the user selects.

## Cross-cutting completion criteria

- All authored executable code is TypeScript. Shared contracts are independent of Electron and React.
- Every privileged operation has runtime validation, sender checks, structured failures, and bounded
  resource lifetime. No raw command string, filesystem access, or arbitrary IPC is exposed to React.
- Main remains responsive. Long work uses jobs with progress/cancellation, independent of short IPC deadlines.
- UI shows real data and meaningful empty/loading/error/busy states. Unavailable commands explain why.
- Mutations revalidate repository state and serialize conflicting work. Destructive actions preview their
  exact scope and provide recovery where possible. No automatic force push, hard reset, or lock deletion.
- Persisted data has a schema version, migration, atomic write, and recovery from invalid data.
- Keyboard access, focus management, scaling, and readable contrast are included as each view is built.
- Performance claims include machine/repository details and measurements. Do not use a toy repository as
  evidence of large-repository behavior.
- Acceptance covers visible state transitions and independent Git outcomes. A present menu item, an
  “observed” capture topic or a passing implementation test alone does not establish full Fork parity.
- Compare each visual workflow with its specific catalogue state before and after changes; supplement
  with the restored public reference library where the catalogue lacks evidence. Keep images unbundled.

## P00 — Foundation

Scope: modernize the existing starter and establish the implementation baseline.

Implemented:

- electron-vite builds main, sandboxed preload, and React renderer from TypeScript.
- Webpack plugins/loaders, Preact aliases, demo Redux state, and the old event/endpoint classes are removed.
- Named schemas, explicit preload methods, typed result envelopes, sender/frame authorization,
  subscription cleanup, short request deadlines, and correct window ownership.
- Strict type checks for shared/backend/renderer code, lint/format commands, IPC unit tests, Electron smoke test.
- Empty workspace, native menus, appearance selection, backend information, and window controls.
- npm lockfile, Linux AppImage configuration, unpacked packaging, Windows/macOS target definitions.
- Public feature inventory, layout observations, architecture decisions, and this plan.

Acceptance: `npm ci`, `npm run check`, `npm run build`, and a real Linux Electron launch succeed;
the built and unpacked app can reach its preload bridge; startup and IPC tests pass.
Installer signing, publishing, other operating systems, and actual Git workflows are outside this phase.

Verification record (2026-09-16, Fedora Linux x64, Node 24.13.0):

- Clean `npm ci` succeeded; `npm run check` passed all type/lint/format checks and 26 unit tests.
- `npm run package` passed, including the production build and Linux AppImage generation.
- The real Electron smoke test passed against both `out/` and `release/linux-unpacked/git-workbench`,
  using X11 via Xwayland with Chromium sandboxing enabled. These smoke runs used the test's
  `ELECTRON_TEST_DISABLE_GPU=1` option for the virtual display.
- The built application smoke test also passed through the existing `wayland-bridge.service` waypipe
  session, reading `DISPLAY` from `$XDG_RUNTIME_DIR/piped-display`. This is the preferred local
  automation setup; no additional X server or changes to the bridge or IDE services are needed.
- The Vite development renderer passed the same smoke scenario; a main-process edit triggered the
  configured rebuild/restart. Native Wayland launch and backend communication were also checked with
  `--ozone-platform=wayland`; the broader desktop matrix remains P14 work.
- AppImage was generated, not installed on a clean distribution. Windows/macOS builds and the remote
  CI workflow have not been executed here. The product still uses Electron's default package icon.
- Debian packages wait for maintainer contact metadata in P14. Upstream Zod/Rollup annotation warnings
  are non-blocking; no application build or test failure remains.

## P01 — Git execution and operation infrastructure

Coverage: backend prerequisites, F14. This phase supplies services and a small diagnostics/activity surface.
It does not yet need the repository browser.

1. Discover configured/system Git; resolve its executable; expose version and capabilities. Handle
   missing Git and unsupported optional flags. Choose/document a minimum version after testing it.
2. Build a runner around asynchronous child processes with argument arrays, explicit cwd, controlled
   environment, bounded stdout/stderr, exit-code classification, and redacted command logging.
   Never interpolate shell commands. Handle filenames/refs beginning with dashes and option delimiters.
3. Add an operation registry: accepted job ID, status/progress events, completion query, cancellation,
   process-tree termination strategy per OS, and shutdown cleanup. Cancellation reports the state that
   actually remains; it does not promise rollback. Avoid retrying unknown-outcome writes.
4. Coordinate operations by common repository and worktree scope; bound concurrent reads, serialize
   conflicting writes, and keep unrelated repositories independent. Define generation IDs for results.
5. Define repository trust before invoking hooks, filters, credential helpers, diff drivers, or custom
   programs. Honor Git ownership checks; never auto-edit safe-directory configuration or delete lock files.
6. Create TypeScript fixtures for disposable repositories, bare remotes, linked worktrees, merge histories,
   unusual filenames, failures, and slow/cancellable subprocesses.

Acceptance:

- Missing executable, nonzero exit, spawn failure, cancelled child, excessive output, timeout, and
  paths containing spaces/Unicode/newlines/leading dashes produce deterministic outcomes.
- Cancelling a running process does not leave children or watchers behind; cancelling a queued job
  never starts it. Two writes cannot interleave on shared state, while unrelated repositories progress.
- Arguments and private output never become shell code or unredacted credentials in the UI/log.
- A backend job continues to have queryable state after a UI subscription is removed.

P01 completion (2026-09-22, Linux): the [infrastructure handoff](reviews/p01-infrastructure.md)
records the tested Git 2.43.0 minimum, resolved executable/capability diagnostics, argv/environment/output
boundary, queryable operation records, cancellation and shutdown cleanup, shared-worktree write queues,
bounded cancellable reads, generation invalidation, repository trust and disposable TypeScript fixtures.
Activity follows the original P1-011 Windows screenshots with documented Linux adaptations. Existing
repositories start with history browsing; working-tree reads, background fetch and configured programs
require a remembered trust grant. Ownership checks and existing locks remain intact.

The handoff records the actual check/build/Electron matrix and three inspector/Quick Launch/settings
automation failures reproduced on unchanged baseline `27e403c`. Native Windows/macOS runtime validation
and live accepting-remote/provider behavior remain P14/P05 gates, without promoting those phases or the
entire F14 feature family.

Verification: `npm run check` passes 483 tests (one existing opt-in skip); production build passes;
13 distinct targeted headless Electron scenarios pass, including shutdown during a real Git hook.
The 95-test minimum-version matrix also passes against official Git 2.43.0 built locally.

Window-close follow-up (2026-09-22): fixed the two destroyed-object dialogs by retaining the renderer
emitter before native destruction, unregistering before cleanup callbacks, and making window/IPC cleanup
idempotent. New regressions cover destroyed native getters, reentrant inspector disposal, and title-bar,
native and application-quit routes with error-dialog detection. See the
[P01 close record](reviews/p01-infrastructure.md#window-close-follow-up--2026-09-22).
`npm run check` passes 486 tests (one existing opt-in skip); build and eight relevant Electron scenarios
pass, including the previously failing inspector-close scenarios. The existing Quick Launch chooser
race remains recorded separately.

## P02 — Repository sessions and persistence

Coverage: F01–F03, F33 foundation.

1. Add open/init/local-clone dialogs and repository discovery. Handle nested paths, bare repositories,
   detached/unborn HEAD, symlinks, and `.git` files. Track working directory, Git directory, and common
   directory separately. Remote cloning waits for P05 authentication.
2. Introduce backend repository IDs, session ownership, typed summaries, close/reopen behavior,
   debounced filesystem invalidation, and stale-response protection. Repositories from separate tabs
   cannot share selected state accidentally.
3. Persist recent repositories, theme, window bounds, tab order, per-repository preferences, and drafts
   using versioned atomic storage and the C01 retention matrix. Show recovery options for missing/corrupt
   settings. Keep in-session selection/scroll retention separate from restart behavior.
4. Build basic tabs and repository manager; support opening a path from CLI/desktop launch and forward
   a second-instance request to the existing application. C01 adds the optional workspace repository list
   alongside horizontal tabs; both share one session/order model. Choose shared renderer state management here.
5. Evaluate/introduce an allowlisted application asset protocol before adding repository-content views.
   File content must never navigate the privileged renderer.

Acceptance:

- Open, close, reopen, and restart preserve expected session state; missing/moved repos remain recoverable.
- An initialized empty repo and a linked worktree open correctly. The same canonical path is not
  duplicated unintentionally. No repository is modified just by opening it.
- Switching tabs while a slow request completes cannot display data from the previous repository.
- Tests isolate preferences, watchers, repository fixtures, and local clone destinations.

Completion checkpoint (2026-09-23): all five P02 requirements and four acceptance criteria are verified
for the Linux baseline. Manager hierarchy/display names/default sources, actual repository summaries,
cancellable scan jobs, debounced filesystem invalidation and owner cleanup now accompany the retained
open/init/clone/CLI/tab foundation. Initialize has a normal/bare form with Cancel. Per-session caches
retain state while switching and clear on close; delayed reads cannot restore closed tabs or overwrite
another repository. Missing/moved tabs and damaged settings have visible recovery controls; aliases,
order and drafts survive relocation, including at tab capacity. Renderer settings migrate to versioned
atomic entries; recent writes serialize. The asset-protocol evaluation retains bounded typed content
reads and the existing document/sandbox/CSP boundary.

The [P02 handoff](reviews/p02-repository-sessions.md) records acceptance, resource limits, catalogue/public
sources, visual comparisons, tests and deliberate adaptations. F01's live provider/platform matrix is
still P05/P14; named workspaces, multiple main windows and further tab customization stay in P12.
Historical started-slice paragraphs below describe their dates, not the current P02 status.

Verification: `npm run check` passes **504 tests** (one existing opt-in skip); production build passes;
the full headless Electron suite passes **40 scenarios** (one existing opt-in statistics skip), including
four new P02 workflows. Light/dark/880×600 manager captures were compared with the referenced originals.
The previously recorded Quick Launch chooser race reproduced on untouched starting commit `ef55ca2`,
but the final full suite passes it; the handoff retains that intermittent P12 issue without claiming a fix.
After the final committed-diff cache cleanup correction, the six P02/history/desktop Electron scenarios
also pass on the rebuilt application.

Verified local F01 slice (2026-09-16, Fedora Linux x64, Git 2.55.0): open an existing repository,
initialize a normal or bare directory, canonicalize nested paths/symlinks, retain separate worktree,
Git, and common-directory paths, classify branch/detached/unborn HEAD, deduplicate an open session,
close/reopen it, and persist a bounded recent list with corrupt-file quarantine. Remote clone, local
clone jobs, filesystem invalidation, CLI/second-instance opening, and the restricted asset protocol
remain unverified.

Started F02 manager slice (2026-09-16): persist up to ten canonical source directories in a separate,
versioned atomic store; scan each source directory for normal, `.git`-file, and bare repository markers;
rebuild deterministic folder hierarchy DTOs; deduplicate overlapping source roots; show missing and
unreadable roots; bound depth, entries, repositories, and warning output; skip symlink entries without
leaving the selected source tree; and open/select discovered repositories through the existing session
boundary. Tests use disposable repositories and verify persistence, nested folders, bare repositories,
overlapping/symlink paths, missing roots, and depth limits. Custom manager folders, repository renaming,
automatic filesystem invalidation, cancellable background scans, and cross-window manager ownership
remain unverified.

Started F03 tab slice (2026-09-16): add bounded porcelain-v2 worktree summaries with clean, dirty,
unavailable, and unknown states; refresh open-tab status on a five-second renderer poll; persist
canonical tab order, active tab, and vertical/horizontal orientation in a separate versioned atomic
store; restore persisted tabs when the repository service is recreated; and add close controls plus
Ctrl/Cmd+1–9, Ctrl/Cmd+Tab, Ctrl/Cmd+W, and Ctrl/Cmd+Shift+T tab shortcuts. Disposable-repository
unit tests verify newline-containing filenames, dirty counts, preference persistence, and tab restore;
the Electron test verifies two tabs, external dirty-state refresh, orientation switching, and shortcut
reopening. Full-app closed-tab history across restart, filesystem watchers, drag reordering, multiwindow
ownership, and the remaining P12 workspace polish remain unverified.

Started F04 history slice (2026-09-16): add a bounded `repository:get-history` capability backed by
machine-formatted Git log/reference reads; return full commit IDs, parents, author/committer identities
and dates, subjects/bodies, branch/remote/tag/stash labels, detached HEAD labels, and tracking counts;
validate the DTO at the IPC boundary; assign independently computed graph lanes; and render a selectable
history list with full-hash commit details, inert commit messages, reference chips, refresh, and incremental
page loading. Disposable merge/tag/unborn fixtures compare commit IDs and parents with `git rev-list`,
and the Electron test selects a real commit through the isolated preload. The initial reference/commit
filtering slice is recorded under F06 below. File/path/content search, selection/scroll persistence, virtualization, detached and
multiple-root integration fixtures, and the 100,000-commit/1,000-ref performance baseline remain
unverified, so P03 and F04 remain partial. The merge-collapse portion is covered by the partial F05
slice below; the F07 revision-inspection portion is recorded below.

Workspace chrome, graph drawing, and context-menu slice (2026-09-16, requested ahead of sequence):
align the workspace with the public Fork layout recorded under F34 in the research document. Linux
and Windows now use a frameless window with a renderer-drawn title bar, menu bar with Alt mnemonics,
and window controls; macOS keeps inset traffic lights and a reduced native menu. The shell uses a Fork
style toolbar, equal-width tabs with `*` dirty markers and middle-click close, a Repository Manager new
tab, a repository sidebar with view switching, filter, and a keyboard-navigable reference tree, a
headerless commit table with avatars, lane-colored reference labels, HEAD emphasis and unreachable
commit dimming, resizable panes, and Commit/Changes/File Tree details. The lane algorithm was replaced
by stable columns with join/branch elbows. Renderer context menus cover commits, references, tabs,
repository-manager items, text fields, and selected text. Implemented actions include copying SHAs,
messages, names, and paths; opening repository folders in the file manager; closing tabs; and
switching appearance and tab orientation. Planned Git operations are present but disabled with their
phase. New IPC capabilities are validated and backed by unit tests; the Electron test verifies the
title-bar buttons reach the main-process window methods, menus, appearance, the About dialog, graph
elbows on a real merge, context-menu focus and clipboard copy, tabs, and the Repository Manager.

Started F05 collapse slice (2026-09-17): add a pure loaded-history projection that collapses the
unique ancestry of non-first merge parents, reconnects hidden edges at visible boundaries, retains
merge and decorated tips as navigation handles, and preserves selected-commit metadata when a row is
hidden. Merge-tip buttons expose collapse/expand state; Left/Right work from the commit list; and the
graph context menu supports Collapse All Branches and Expand All Branches. Unit tests cover merge-base
reconnection, stale IDs, decorated tips, and nested merges; the Electron fixture verifies click,
keyboard, context-menu, and restoration behavior. Cross-page collapse stability, full nested-merge
interaction, large-history performance, and exact Fork visual parity remain unverified.

Started F06 reference/commit filtering slice (2026-09-17): add a validated history-filter contract,
reference context-menu actions that scope `git log` to a selected commit target, and a bounded
case-insensitive fixed-string commit-message search with generation-safe replacement paging. The
renderer exposes a search field, clear controls, a no-match state, and an enabled sidebar search action;
the 2026-09-17 design refresh below moved the search into a sidebar panel. Disposable Git tests compare reference results with `git rev-list` and verify literal
search text; the Electron fixture covers reference filtering, clearing, search, and no-match behavior.
File-list filtering, path history, diff-content search, author/hash search, recent-query persistence,
and large-history search performance remain unverified, so F06 remains partial.

Started F07 revision-inspection slice (2026-09-17): add validated commit-change, revision-tree, and
bounded revision-blob contracts; read raw committed paths with rename/copy, mode, and object metadata;
read one revision-tree directory at a time; and expose text previews while explicitly classifying binary
and oversized blobs. The Commit detail tabs now load real Changes and File Tree views with retry, empty,
truncation, directory navigation, parent metadata, and inert text states. Disposable Git tests compare
changed paths and tree entries with independent CLI reads, including a newline-containing filename; the
Electron test covers a root commit's changed file, tree entry, and text preview; unit tests also cover
binary and oversized blob states. Merge diff presentation, tree caching/virtualization, selected path persistence, detached and
multiple-root integration, and large-tree performance remain unverified, so F07 and P03 remain partial.

Started F08 working-changes slice (2026-09-17): add a bounded `repository:get-working-changes` capability
backed by NUL-delimited Git porcelain-v2 status; return separate staged, unstaged, untracked, and ignored
entries, preserve partial-stage duplication, conflict visibility, rename/copy similarity, mode metadata,
and truncation counts; and render per-repository tree/list views with persisted untracked/ignored visibility
toggles and refresh polling. Disposable Git tests compare status categories, paths, rename metadata, and
executable-bit changes, parser tests reject malformed records, the preload contract is validated, and the
Electron fixture covers staged/unstaged partial changes, untracked/ignored toggles, and list mode. Actual
merge-conflict fixture behavior and selection persistence remain unverified; staging and hunk discard are
covered by F10, while commit workflows remain in F11, so F08 and P04 remain partial.

Started F09 diff slice (2026-09-17): add a validated `repository:get-diff` capability with backend-owned
argument construction for staged, unstaged, untracked, ignored, and committed targets; support normal and
three whitespace-comparison modes; bound patch output; and classify binary, oversized, and conflict states
explicitly. The renderer now shows real unified or split text diffs in both Local Changes and committed
Changes, highlights adjacent-line inline edits, provides literal search with navigation, and can display
spaces, tabs, and CR characters. Disposable Git tests compare working and committed patch content and
whitespace behavior; parser, preload, and Electron tests cover line metadata, target validation, split mode,
search, and visible whitespace. Syntax rendering, image/binary viewers, and exact merge-diff presentation
remain unverified; F10 now covers the mutation slice, so F09 and P04 remain partial.

Started F10 staging slice (2026-09-17): add a validated `repository:apply-working-change` capability
for whole-file stage/unstage, hunk and line stage/unstage, and hunk/line discard. Working diffs now carry
backend-issued filesystem/index snapshot tokens; the backend re-reads the target diff immediately before
each mutation, rejects stale snapshots, serializes writes per repository, and builds selected patches from
fresh Git output rather than trusting renderer text. The renderer enables Fork-style pane Stage/Unstage
buttons, per-hunk Stage/Unstage/Discard controls, and explicit added/removed-line selection. Disposable
Git tests verify partial staging reconstruction, repeated selections, CRLF and missing-final-newline
handling, stale edits, unborn repositories, rename/deletion/symlink/binary/mode file actions, and selective
hunk discard; the preload contract, repository service, and Electron flow are covered as well. Whole-file
discard, conflict-specific staging policy, selection persistence, hook failures, and exact current Fork
parity remain unverified, so F10 and P04 remain partial.

Started F11 commit slice (2026-09-17): add validated `repository:get-commit-context` and
`repository:commit` capabilities. The context read reports the identity Git would use (configured,
guessed, or missing), the commit an amend would replace with whether a remote-tracking ref already
contains it, a `commit.template` with comment lines removed, pending merge/cherry-pick/revert/rebase
state with Git's own prepared message, recent messages, the executable commit hooks present, and a
compare-and-swap token over HEAD, that pending state, and the staged entries. Committing re-reads the
context inside the per-repository mutation queue, refuses a stale token, and runs one
`git commit --cleanup=whitespace --file=-` with the message on standard input. Hooks run because a commit
is an explicit user action; their output is returned as bounded inert text and `--no-verify` is offered
only as a separate action after a hook failure. The composer now keeps per-repository subject and body
drafts, counts down from a 50-character subject guide, offers recent messages, prefills an amend from the
previous message, labels the button "Commit N Files", and explains published-amend, detached-HEAD,
pending-merge, identity, and signing situations. Disposable Git tests cover the first commit of an unborn
repository, partial staging, amend (including author-date preservation and unchanged commit count), empty
message, nothing staged, stale snapshots, a failing pre-commit hook with its output and an explicit skip,
a commit-msg hook rewriting the message, templates, recent-message de-duplication, published detection,
merge commits, unmerged refusal, dash-prefixed paths, and comment-like message bodies; the preload
contract, repository service, and a full Electron commit/amend/hook flow are covered as well. Signing,
`--signoff`, co-authors, commit-and-push, spell checking, a configurable subject limit, and prepare-commit-msg
drafting are not implemented, so F11 and P04 remain partial.

Follow-up fixes in the same slice (2026-09-17): the Unstaged and Staged panes now support
Ctrl/Cmd-click, Shift-click and Shift+arrow multiple selection; their button acts on that selection and
reads "Stage All"/"Unstage All" only when nothing is selected; and one request carries every chosen file,
so staging a selection is a single `git add` instead of one round trip per file. Whole-file actions
revalidate each named file against a fresh status read, while hunk and line actions keep the exact content
snapshot. Ticking Amend now previews the amended commit in the Staged pane from
`repository:get-amend-changes` (the index compared with HEAD's parent, or the empty tree for a root commit)
with a matching `amend` diff target; it is a read, so nothing is reset and unticking restores the ordinary
panes. Disposable Git tests cover batched staging, a selection that no longer matches the working tree, the
amend preview including a root commit, and the amend diff; renderer tests cover the selection model; and
the Electron test exercises Ctrl+click staging and the amend preview.

Design realignment with this slice (2026-09-17): the F08 placeholder metadata list (Status, Area,
Previous path, Mode, Blob) above the diff was removed from both the working-change and committed-change
previews, because Fork's published local-changes and Changes views put the diff directly under the file
header. Rename and mode facts now appear as one muted line beside the path, and the status stays available
through the badge's label. Light and dark screenshots of a disposable repository were compared with the
local reference library before and after the change.

Informal check on this Fedora host with software rendering (not the P03 performance baseline): a
local mirror of a public project with 15,318 commits, 2,939 merges, and 116 refs showed its first
50-commit page in about 0.2 s, loaded 2,050 rows by scrolling, and drew up to 13 lanes. Skipping
off-screen row rendering (`content-visibility`) reduced a keyboard selection step with 2,050 rows from
about 78 ms to 31 ms, measured over two animation frames. At 125% and 150% device scale, a pixel scan
found no breaks in lane lines at row boundaries.

This slice does not complete F06 file/path/content filtering, F07's remaining merge/tree-scale work, P04's
remaining whole-file discard and conflict work,
or P12 command availability. On the forwarded Xwayland test display, `BrowserWindow.maximize()` and
`minimize()` had no effect even for a normal framed window, so real maximize/minimize, title-bar
double-click, and edge resizing were not verified there. macOS and Windows chrome, screen-reader output
for the custom menus and tree, fractional scaling, and very wide graphs remain unverified.

Frameless window follow-up (2026-09-17): on that display the title bar could not move the window, edges
did not resize it, the minimize and maximize buttons did nothing, and a light frame surrounded the window.
The bridge's xwayland-satellite 0.8.2 logged that it rejected Chromium's move/resize requests
(`_NET_WM_MOVERESIZE` with button 0) and did not recognize `WM_CHANGE_STATE`. Its source handles only
full screen in `_NET_WM_STATE`. The frame was Electron's solid 4px fallback, drawn because that window
manager cannot show client-drawn shadows. Electron chooses Wayland only from `XDG_SESSION_TYPE`, so
development launches now set it when `WAYLAND_DISPLAY` is reachable outside an X11 session. Over native
Wayland to the host's KDE Plasma session, the title-bar Maximize, Restore, and Minimize buttons changed
the real window state, and Electron used its shadow margin instead of the solid frame. Moving by the
title bar, edge resizing, and title-bar double-click need real pointer input and were not verified
automatically. With the Vite development server on native Wayland, the hidden window never received
`ready-to-show` although the page rendered, so no window appeared; the event arrived only after the window
was shown. The window now also shows when the page finishes loading, and the development run then mapped
and presented the window on the host.

Fork design refresh (2026-09-17, requested after the F05–F08 slices): the public screenshots used for
comparison are listed in `docs/research/fork-references.json`, and `npm run research:references` restores
them into the git-ignored `docs/research/fork-references/` library; the research record lists the dated
observations. Commits are now drawn as dots and merges as rings with a collapse chevron; remote markers
sit in their own label boxes, tags keep a fixed color, and subjects with a message body show an
indicator. The toolbar is compact, with a Branch menu button and a Console button that stay disabled
with their phases, and tabs mark uncommitted changes with a dot. Commit search moved from a bar above
the list into a sidebar Search Commits panel: its results are separate backend-paged queries, and
choosing one selects that commit in the unfiltered list after loading at most 40 further history pages.
A reference filter shows a Filtered by strip with Clear filter. Right-clicking the graph column opens
Collapse, Expand All, and Collapse All, which also end the commit menu. The Commit tab lists changed
files. Changes and File Tree start with a one-line commit summary and place a resizable file list beside
a change-metadata or line-numbered text preview; the File Tree loads folders lazily and lists them first.
Local Changes uses Unstaged and Staged panes with an options menu for tree/list and untracked/ignored
visibility and a commit composer; F10 enables Stage, Unstage, and selected hunk/line actions with
snapshot validation, and F11 enables the composer itself. The F11 slice also dropped the earlier
change-metadata list above the diff, which Fork does not show. Verified on Fedora
Linux with `npm run check`, `npm run build`, the Electron test
through the bridge's X11 display (covering search results, the filter strip, the graph menu, the options
menu, and the dirty-tab dot), and light and dark screenshots of a disposable repository compared with
the references. Exact current palettes and spacing, the Mac segmented detail tabs, View as Combined List,
search scopes other than commit messages, and the eye toggle remain unverified or unimplemented.

## P03 — History, graph, and revision inspection

Coverage: F04–F07, F34 foundation.

Catalogue anchors: P0-003–012, P1-029/P1-033 and P2-017. C01 owns shell corrections; C05 expands search.

1. Parse paged history and references into stable DTOs. Include full IDs, parents, author/committer,
   dates, subject/body, decorations, HEAD, and tracking information. Handle empty and disconnected histories.
2. Implement an independently designed graph lane algorithm and virtualized commit rows. Preserve
   connectivity across page boundaries, multiple parents, branch filtering, and merge collapse/expand.
3. Connect sidebar refs, text/author/hash filters, commit selection, parent navigation, details, changed
   files, and revision tree/blob inspection. Render repository text as inert text.
4. Add resizable graph/detail panes, keyboard selection/navigation, accessible labels, theme tokens,
   and the explicit C01 selection/scroll retention policy. Keep graph colors distinguishable without
   relying on color alone. Reference-tree selection navigates without checkout; parent/HEAD actions
   and sidebar search highlights must preserve the distinction between selection and current branch.

Acceptance:

- Compare graph ancestry and selected revision data against CLI results for merges, octopus merges,
  reordered dates, tags, detached HEAD, and multiple roots.
- Paging and collapse do not lose selected commits or show incorrect parent edges.
- Record baseline cold/warm performance using at least 100,000 commits and 1,000 refs. Establish budgets
  for first-page display, memory, and interaction latency before accepting further rendering work.

Completion checkpoint (2026-09-23): P03 is verified for Linux. The retained paged history and independent
graph now have visible selected-commit retention through collapse, viewport retention on prepend,
SHA search, ten session-scoped recent queries, retained sidebar state, and virtualized reference/search/
revision-tree rows. Commit details add inline changed-file disclosures/Expand All, compact aligned
metadata and full-width separators; large directories can load further pages and restore distant paths.
All four requirements and the three acceptance criteria are covered in the
[P03 handoff](reviews/p03-history.md), including CLI ancestry/metadata comparisons, the 5,101-file tree,
catalogue/public evidence, before/after light/dark/narrow captures and explicit resource limits.

`npm run check` passes 507 tests (one existing opt-in skip); production build and the dedicated 100k/1k
backend/browser benchmarks pass. The full-suite browser baseline has 100,000 commits and 1,003 refs:
first display 1,467 ms, warm refresh 432 ms, keyboard selection 28 ms, renderer heap 22.1 MiB and
Electron working-set growth 208.5 MiB, all within the recorded budgets. The handoff records the full
Electron run and focused rerun, including the pre-existing F31/P12 Quick Launch chooser race; it is
not silently counted as fixed. P08 directory/code history and P12/P14 platform/workspace variants
remain outside this phase. Earlier started-slice paragraphs retain their original historical scope.

## P04 — Working changes, diff, staging, and commits

Coverage: F08–F11, F34; basic text review is the first local-use checkpoint.

Catalogue anchors: P0-014–032, P2-004/P2-007/P2-016; C02 supplies the state-by-state acceptance.

1. Read index/worktree state using a stable machine format; show separate staged/unstaged files, conflicts,
   ignored/untracked toggles, rename/copy metadata, executable-bit changes, and tree/list selection.
2. Build unified and side-by-side text diffs with inline highlighting, context controls, whitespace mode,
   search, syntax rendering, entire-file view, wrap availability and a selection-linked popup. Add an
   explicit bounded Load Diff action and paired binary metadata fallback; large-text access belongs here,
   while image decoding/comparison remains P10.
3. Implement whole-file stage/unstage first. Then hunk and line selection with a tested patch model,
   index/worktree snapshot validation, and useful refresh/retry feedback when files changed externally.
4. Add commit/amend, subject/body drafts, recent messages, templates, identity diagnostics, hook output,
   and detached/published-commit warnings. Preserve drafts and selections after a failed commit.
5. Add discard with exact file/hunk/line preview, confirmation, and recoverable backups where possible.
   Explain what cannot be recovered; never include untracked files implicitly in a broader operation.

Acceptance:

- Independently check working tree, index, and committed tree after each action. Cover partial staging
  with both staged and unstaged edits in one file, CRLF, missing final newline, rename, deletion, symlink,
  binary, mode change, empty commit rejection, and a hook failure.
- An external edit between diff rendering and action is detected and never silently discarded.
- Repeated partial staging reconstructs the intended tree exactly, not merely a visually plausible diff.
- Match insertion-only staging, partial-hunk focus/viewport retention, amend/cancel and merge-amend parent
  preservation to their cases. Test file/view/repository/diff-layout switches without assuming restart parity.

Completion checkpoint (2026-09-23): P04 is complete for the Linux baseline within its five requirements
and four acceptance criteria. The [P04 handoff](reviews/p04-working-changes.md) maps F08–F11 to original
case/PNG/Git evidence, independent index/worktree/commit assertions and before/after light/dark/narrow
captures. Added bounded inert syntax colors, text-drag line selection, paired line numbers, one-line
context steps and a compact composer. Corrected reverse line patches, partial new/deleted-file actions,
unintended mode staging, staged-rename target leakage and combined ignored/untracked visibility.
External edits reject stale discard; hook failures retain subject/body and file selection. Existing
merge-amend parents, full-file viewport/focus, popup/layout/view/repository retention and explicit bounded
Load Diff are reverified. Signing remains available through Commit options; broader P10 signing and P05
commit-and-push scope is not promoted.

`npm run check` passes 518 tests with one existing opt-in skip; production build and P04/catalogue,
desktop smoke, conflict, image, signing and AI scenarios pass. The full headless Electron run reports
38 passed, two opt-in skips and four failures. Rebuilt focused P04/catalogue and both history scenarios
pass; Quick Launch still fails and Bisect is intermittent. An untouched archive of starting commit
`5b5637f98f4713131a2898eecaf1b6cf44cdcaa4` reproduces the same history-position, Quick Launch and Bisect
failures. The handoff records exact results and artifact paths; the full suite is not claimed green.
No P04 acceptance criterion is left unverified for the stated baseline. Broader public assistance,
unobserved catalogue variants and native-platform gates remain explicitly unclaimed.

## P05 — References, remotes, and network operations

Coverage: F01 remote clone, F12–F14.

Catalogue anchors: P1-001–012; C03 corrects existing semantic differences before broader network polish.

1. Add create/rename/delete/checkout for branches and revision/tag inspection; upstream selection,
   stale-reference indicators, and safe handling of dirty working trees and checked-out worktree branches.
   The captured Create Tag route always creates an annotated tag, even with empty Message. Correct the
   current lightweight fallback; retain lightweight-tag reading and label any explicit creation as an
   independent extension until a Fork route is established. Add Tag Details and scoped remote deletion/push.
2. Manage remote URLs and names with validation. Implement credential-helper/SSH-agent integration,
   controlled prompt/askpass handling, and platform secret storage only where secrets must be retained.
3. Add clone/fetch/push with progress, cancellation, background fetch scheduling, tracking counts,
   branch/tag selection, Test Connection, and clear authentication/network errors. Clone reviews URL,
   parent folder and name, then opens the completed repository. Avoid duplicate background operations.
4. Add fast-forward-only pull first. The stabilization slice below brings forward the recovery subset
   needed for merge/rebase pull options. Interactive rebase is implemented in P07 within the bounded F18
   scope. Support lease-based force push
   only with explicit preview and confirmation.

Acceptance:

- Use disposable bare remotes for clone/fetch/push/divergence/lease-rejection tests; keep offline checks deterministic.
- Credential cancellation, expired credentials, unreachable hosts, denied push, invalid ref, and an
  upstream deleted on the remote all leave an actionable state.
- Progress and output are redacted. Force push requires an explicit user action and never silently
  falls back from a rejected ordinary push.
- Verify clean-versus-dirty checkout triggers, empty-message annotated tag objects and local clone outcomes.
  Keep cancellation-requested and terminal state distinct; accepting-remote cancellation and credential
  paths require separate tests from the catalogue's delayed rejecting local receiver.

Completion checkpoint (2026-09-23): the four requirements and four acceptance criteria above are verified
for the Linux phase scope in the [P05 handoff](reviews/p05-network.md). Compact catalogue-aligned forms,
selected-name F2 rename and Delete confirmations, branch-folder suggestions, reviewed batch/stale local
deletion, mapped upstream deletion, combined remote editing and selected push tracking/all-tag behavior
complete the missing daily lifecycle paths. Force pushes require backend-owned exact-ID reviews whose
leases cannot be weakened by later automatic fetch. FF-only refusal and dirty rebase Pull are exercised
through Electron with independent Git outcomes. Existing clean/dirty checkout, tag and clone checks pass.

Credential paths are separately exercised through real Git using authenticated local TLS and a private
loopback OpenSSH server/agent with an encrypted fixture key. Credential cancellation, expired/rejected
credentials, unreachable hosts, invalid references, denied writes and deleted upstreams have explicit
outcomes. Accepting pre-receive/post-receive cancellation verifies both unchanged and already-updated
remote tips. The retained Recovery copy, exact-lease review, additional Options and Linux controls are
documented adaptations. The handoff records actual check/build/Electron results and unrelated suite
failures; historical initial-slice limitations below are superseded only within this verified scope.

Live provider policy/authorization, actual OS-keyring unlock/save, hardware keys, native Windows/macOS
helpers and broader public reference organization remain explicitly unverified/unclaimed. The Linux
phase completion does not promote the full provider/platform matrix or F12's pin/hide/custom-sort family.

Authentication UI follow-up (2026-09-24): the [provider accounts correction](reviews/provider-accounts.md)
adds the user-requested account sidebar, +/− controls and Gitea/GitHub/Enterprise/GitLab/Server forms,
direct token entry and configurable GitHub OAuth. It extends the F29/P11 account surface used by P05
without changing the previously verified Git operation semantics. Live OAuth requires the application's
registered client ID; provider/native-platform limits remain explicit.

Verification: `npm run check` passes **531 tests** (one existing opt-in skip), production build passes,
and **15 relevant headless Electron scenarios** pass. The full routine suite records 43 passes, two
opt-in skips and two failures: Quick Launch reproduces three times on untouched `e5c6c4f`, while Bisect
passes its unchanged replay. These P08/P12 verification issues remain explicit in the handoff; no
unrelated feature fix or fully green broad-suite claim is inferred.

Electron test hosting (2026-09-19): `npm run test:e2e` now launches Electron on Ozone's `headless`
platform and removes `DISPLAY` and `WAYLAND_DISPLAY` from the child environment, so the suite needs no
display server, no Xvfb, and never opens a window on the desktop running it. Setting
`ELECTRON_TEST_OZONE_PLATFORM` to `x11` or `wayland` still puts the same test on a real display for
watching it. This changes only how the test is hosted, not what it checks.

Started F12 branch/tag slice (2026-09-19): add validated `repository:get-reference-context` and
`repository:apply-reference-action` capabilities. The context read returns the local branches with their
upstream, a stale-upstream flag, the linked worktree that has each branch checked out, and whether each
tip is merged into HEAD; the tags with their peeled commit and whether they are annotated; the remote
names and remote-tracking branch names; the working-tree, conflict, and pending-sequencer state; and a
compare-and-swap token over HEAD, the local branches, and the tags. Remote-tracking refs are deliberately
outside that token, so a future background fetch cannot invalidate a dialog the user is still filling in.
The action capability takes exactly one named action — create, rename, or delete a branch, set or unset an
upstream, check out a branch, a remote branch, or a commit, and create or delete a tag — re-reads the
context inside the per-repository mutation queue, refuses a stale token, and runs one Git invocation with
backend-built arguments. A start point is either a commit this window already saw or a reference the same
read reported, so revision syntax such as `HEAD@{1}` never reaches Git; names are bounded by the shared
schema and then validated by Git's own `check-ref-format`. Refusals come back as structured results
naming the exact obstacle — a name already in use, an unmerged branch, a branch another worktree has
checked out, the current branch, local changes a checkout would overwrite with the paths Git listed, a
running merge or rebase, or a missing tagger identity — and only an unmerged deletion offers an explicit
force. The renderer adds Fork-style Create Branch, Create Tag, Rename, Tracking, Delete, remote-checkout,
and detached-checkout dialogs with live name validation, a toolbar Branch menu with a checkout submenu,
real branch/remote/tag/commit context-menu commands, a Ctrl/⌘+Shift+B shortcut, a status strip that
reports what changed or why it did not, and a "gone" marker on branches whose upstream no longer exists.
Disposable Git tests cover the context lists, a deleted upstream, a linked-worktree checkout, branch
creation with and without checkout and tracking, rename, merged and unmerged deletion, current-branch and
worktree refusals, upstream set/unset, branch/commit/remote checkout, a checkout Git refuses because of
local changes, a checkout refused during a merge, lightweight and annotated tags, duplicate names,
invalid names, an unknown start point, and a stale token; the preload contract, the repository service,
and an Electron flow that creates, checks out, tags, and deletes through the real UI are covered as well.
Deleting a branch on a remote, pushing a tag from the create dialog, multiple-reference selection and
deletion, branch folders and moving, pinning, sorting, hiding, "Select Stale Local Branches", checkout as
a worktree, branch-folder autocomplete, and Fork's F2 and ⌘B shortcuts are not implemented, so F12 and
P05 remain partial.

Started F13 remote and network slice, with the F14 operation surface it needs (2026-09-19): add a
main-process operation registry and the validated `repository:start-network-operation`,
`repository:list-operations`, and `repository:cancel-operation` capabilities, plus a
`repository:operation-changed` event routed to the window that started the work. A network request is
accepted and answered with a running record, so the preload's short deadline never decides the outcome of
a fetch or a push; progress, output, and completion arrive as events, the record stays queryable after
every listener has gone, and a closed window cancels its own work. One network operation runs per
repository at a time, which is how duplicate background work is refused, and a pull additionally takes the
per-repository mutation queue because it writes the index and working tree. The runner now streams
standard error for progress and, on POSIX, gives each child its own process group so cancelling a fetch
also stops its transport helper and ssh. Fetch (one remote or all, with prune and tags), fast-forward-only
pull, push (several branches, optional upstream creation, annotated tags, and `--force-with-lease`), and
deleting a branch on a remote are each one Git invocation with backend-built arguments; a push refspec can
only name a local branch, and a rejected ordinary push never falls back to a force. Failures are
classified into authentication, network, rejected, lease, no-upstream, not-fast-forward, local-changes,
not-found, cancelled, and timeout, each with one actionable sentence, and every line of output is stripped
of terminal escapes and of credentials embedded in a URL. `repository:list-remotes` and
`repository:apply-remote-action` add, rename, retarget, and remove remotes with Git's own
`check-ref-format` validation; an `ext::` URL, which would make Git run a local command, is declined
because repository trust is a later phase. The reference read now also reports each branch's ahead and
behind counts, which the sidebar shows beside its name. The renderer adds Fork-shaped Fetch, Push, and
Remotes dialogs, an activity panel with each operation's command, progress, output, and a cancel control,
toolbar Fetch/Pull/Push buttons with live progress, a Ctrl/⌘+Shift+F shortcut, and Remotes sidebar menus.
Disposable Git tests use a local bare remote to cover push with upstream creation, fetch, prune, a
fast-forward pull, a pull that is refused because the branches diverged, a rejected push that reports it
could be retried with a lease, a lease refused as stale and then accepted after a fetch, deleting a branch
on the remote, an unreachable remote, cancellation, the duplicate refusal, the tracking counts, and remote
management including a declined `ext::` URL; parser tests cover progress, redaction, and every failure
class; the registry, the preload contract, and an Electron flow that adds a remote, pushes, fetches, and
pulls through the real UI are covered as well. Merge and rebase pulls, interactive credential and
passphrase prompts, platform secret storage, clone, pushing a single tag,
pushing to a differently named remote branch, and fast-forwarding several branches at once are not
implemented, so F13, F14, and P05 remain partial.

Started F14 background-fetch and activity completion slice (2026-09-19): automatic fetch is enabled for
configured remotes in open tabs on a 20-minute scheduler, with a durable per-repository remote opt-out
shown in the remote context menu. One repository has one scheduler slot, several enabled remotes are
visited in turn, and the repository-global operation acceptance guard prevents duplicate work across
windows. Background operations carry their source through the validated DTO, remain cancellable from
the activity panel, and are separated into All, User, and Background views with redacted command/output
details. Closing a tab or window removes its schedule and cancels a late-starting background operation.
Unit tests cover timer deduplication, cross-window acceptance, preference recovery/rename, and malformed
preference quarantine; disposable Git integration covers a remote opt-out followed by a real scheduled
fetch and independent ref assertions. The global automatic-fetch preference documented by Fork is not
yet exposed, and credential/passphrase prompting, clone, and platform secret storage remain P05 work.

Verified F01–F13 stabilization (2026-09-19): R1–R12 in the review are fixed and covered by permanent
regressions. Checkout offers preserve, stash/reapply, and discard with a precise path preview and retained
recovery copy. Pull shows remote, source, and destination with merge/rebase and stash/reapply controls;
an inactive destination is explicitly checked out first, while Fast-Forward can update it without touching
the current worktree. Push shows each destination and honors configured upstream mappings. Branch menus
include these operations and a validated hosting-site PR form handoff. Commits/checkouts now return jobs
through the stable IPC channels, and operation revisions and repository ownership guards protect late
responses. Recovery persists saved changes and exposes apply, resolve, and continue/abort with state
validation. Literal file handling, full ref identity, credential redaction, external refresh, activity
geometry/keyboard access, graph projection, and query overhead are corrected.

`npm run check` passes 248 tests, type checks, lint and formatting; `npm run test:e2e` builds production
bundles and passes three headless scenarios, including a real 16-second checkout hook and a tab switch.
Git tests use disposable repositories/remotes and compare index, worktree, refs, and sequencer state.
Light/dark UI captures were compared with the restored Fork references. The synthetic graph projection
improved from about 694 to 7 ms at 4,001 commits; this does not satisfy P03's real large-history baseline.
Full conflict-editor parity beyond the bounded F17 text slice, hunk-level stash selection and patch import, clone/authentication, the global
automatic-fetch preference, full hosting accounts, cross-platform runtime behavior, and remaining phase
criteria are still unimplemented or unverified. The review record documents the exact scope and
recovery-copy retention policy.

Started F15 stash and patch slice (2026-09-19): add stable, bounded stash entries to history and the
sidebar, named save operations for all changes or selected whole-file paths with explicit untracked-file
handling, inspect/apply/pop/delete actions, and `--index` staged-state restoration. Re-read the stash
list inside the common-directory mutation queue, use commit IDs rather than renderer-supplied stash
expressions, retain a stash when apply/pop fails, and protect Recovery copies from normal deletion.
Commit, stash, and selected working-tree patch export use a main-process save dialog and bounded backend
Git reads; working patch requests can carry a local-change snapshot. Disposable repositories verify
partial selection, history inclusion, staged restoration, failed-pop retention, and patch contents.
The Electron smoke suite remains green after the new preload capabilities. Hunk/line stash selection,
patch import/apply, multi-commit patch bundles, and exact current Fork defaults remain unverified; the
existing background-fetch test can report a cancellation race when its short test interval starts a
fetch before opt-out, so that unrelated preexisting scheduler issue remains to be isolated.

Started F16 ordinary merge/rebase slice (2026-09-19): add a typed, backend-owned merge/rebase operation
that resolves only branch, tag, or remote-tracking references from a fresh reference snapshot; serializes
against the common repository mutation queue; rejects detached/unborn heads, stale references, existing
sequencers, and unreviewed local changes; and keeps merge/rebase conflicts as explicit unfinished Git
states. The dialog offers named Recovery stash-and-reapply, branch context-menu actions, and drag/drop
between branch rows: a source onto the current branch opens Merge, while the current branch onto another
branch opens ordinary Rebase. Recovery now supports editor-safe continue, rebase skip, and abort after a
fresh app launch. Disposable repositories verify divergent merge parents, rebased history, conflict
continuation, rebase skip, and staged/unstaged/untracked restoration around a merge. Interactive rebase is
now covered by the bounded F18 handoff, and cherry-pick/revert/reset are covered by the bounded F19
handoff; Fork's unverified multi-region/manual presentation, delete/modify/rename/binary/submodule
built-in views, and drag/drop parity remain unverified or deferred to later conflict-family work.

## P06 — Merge, conflicts, stashes, and recovery

Coverage: F13 completion, F15–F17, F19. Daily-use checkpoint after this phase.

Catalogue anchors: P1-006/P1-013–027. C03 reconciles stash semantics; C04 implements conflict workflows.
F38 Lean Branching depends on these operations but remains a separately specified P12 follow-on.

1. Model merge/rebase/cherry-pick/revert sequencer states, including operations started outside the app.
   Add continue/skip/abort where Git supports them and show the exact in-progress operation. Rebase Skip
   is a project recovery capability; explicit Fork GUI Skip remains unobserved. Never let an Activity
   success label erase an unfinished Git operation.
2. Build FF/No-FF/Squash/Don't Commit workflows and a conflict helper with two visible source panes over
   an editable result. Model base/ours/theirs in the backend, with operation-specific visible labels,
   per-region choices, unresolved count, disabled Resolve, write-and-stage and subsequent Commit/Continue.
   Cover delete/modify, rename, binary, and submodule conflict states; offer external-tool handoff.
3. Add stash creation, selection/partial stash, inspect/apply/pop/drop, staged-state preservation, and
   autostash recovery. Reconcile Stage new files with the captured stash index-parent shape instead of
   treating it as a synonym for include-untracked. A conflicted pop must not be reported as deletion.
4. Add cherry-pick/revert including merge-parent selection, safe reset variants with previews, and
   conflict recovery. Enable non-fast-forward pull and ordinary rebase once these paths are verified.

Acceptance:

- Every supported conflict workflow can finish or abort from a fresh app launch after interruption.
- Check content, index stages, refs, and sequencer files against the CLI; preexisting unrelated work survives.
- Display ours/theirs in terms of the current operation so rebase does not misleadingly reverse user intent.
- Never label a binary conflict resolved just because it has no text markers.
- Test merge modes independently: FF moves a ref, No-FF produces two parents, Squash stages before a
  single-parent commit, and the captured non-FF Don't Commit leaves MERGE_HEAD until completion.
  Extend manual/multi-region editing beyond the one-region capture using an explicit project specification.

Completion (2026-09-24): all four requirements and five acceptance criteria are verified for the Linux
phase scope in the [P06 handoff](reviews/p06-merge-recovery.md). It maps P1-006/P1-013–022/P1-025–027
to original screenshots/Git outcomes, independently specified multi-region/non-text behavior, and
disposable CLI/Electron checks. Source choices preserve exact index objects; Resolve is a queryable,
cancellable operation. Stash selection excludes unrelated staged files, keeps Stage new files semantics,
and journals conflicted application for restart/Abort. Ordinary rebase, no-commit cherry-pick/revert,
mainline parents, empty-pick Skip, reset-to-HEAD and untracked/ignored hard-reset guards are tested.

`npm run check` passes **581 tests** (one existing opt-in skip), and production build passes. All five
new P06 headless workflows and the existing conflict/history/Pull/stash/external-tool smoke flows pass.
The full UI run reports **48 passed, 3 failed, 2 opt-in skips**; the handoff records the P03 scroll and
Quick Launch baseline reproductions and the separate Bisect retry outcome. These do not promote any
broader feature or platform scope. Historical started-slice paragraphs above retain their original dates.

## P07 — Interactive rebase and history editing

Coverage: F16 completion, F18.

Focus follow-up (2026-09-29): [the correction record](reviews/p07-focus-stability.md) closes the
intermittent keyboard-targeting failure noted in P10. It includes deterministic before/after browser
events, five new focus regressions and unchanged independent Git outcomes. All 27 repeated P07
scenarios, 630 routine tests and the full 72-scenario headless Electron suite pass; build passes.

Catalogue anchors: P1-023/P1-024, especially plan-execution and Edit/amend/continue subcases; C04 follows P06.

1. Build a reviewed rebase plan with reorder/pick/reword/edit/squash/fixup/drop, autosquash, quick actions,
   root handling, and dependent-reference updates when supported. The captured editor is newest-first;
   show action connectors, dropped rows and inline message editing. Squash combines messages while Fixup
   omits its message. Decide explicit merge-preservation support; dependent-ref/backup option effects
   need independent validation because their captured checkboxes were not exercised.
2. Execute through controlled sequence-editor integration, with temporary recovery refs and job state.
   Preserve user-authored todo/message edits and handle pause/resume without running arbitrary editor commands.
3. Integrate conflict resolution, continue/abort, published-history warnings, and discoverable recovery.
   Add drag gestures only after equivalent keyboard/menu actions are correct.

Acceptance:

- Compare resulting trees, parent graph, messages, and updated refs with independently prepared expected
  repositories. Cover root, empty commits, conflicts, interrupted execution, and a changing upstream.
- Cancel/abort preserves recovery refs until the result is confirmed. No existing local work disappears.
- Edit pauses detached, enters Amend presentation without staging old content, accepts the amendment,
  then Continue restores the branch with the expected replayed tree/messages. Preserve original author
  versus new committer information and test recovery from interruption at each transition.

Completion (2026-09-26): all three requirements and acceptance criteria are verified for Linux in the
[P07 handoff](reviews/p07-interactive-rebase.md). The editor follows P1-023's compact newest-first
plan above revision inspection, with menu/keyboard/drag actions, OK/Cancel message editing and combined
messages. Quick actions include Reword/Edit/Squash/Fixup/Drop. Dependent branches update only by explicit
choice; occupied/dropped-row branches and backup branches remain unchanged. Merge histories preserve
native Git topology with fixed order, ordinary-node Pick/Reword/Edit/Drop and merge-node Pick/Reword.
Combining/reordering across merge topology is deliberately unavailable. Recovery retains original-head
refs through cancellation/Abort, supports inspection/Recover as Branch and explicit dismissal, and
preserves local work and todo/message edits across interruption. Captured optional-checkbox effects
remain Fork unknowns; project semantics are independently validated.

`npm run check`: **594 passed**, one existing opt-in skip. `npm run build`: passed. **18 relevant
headless Electron scenarios passed**, including four new P07 workflows, production preload/renderer
smoke, P06 conflict/restart/composer, F17/F19/F20 and the review workflows. Light/dark and a smaller
window at 125% Electron zoom are checked. Native Windows/macOS, exact DPI and broader parity remain
outside this Linux phase; the complete application-wide UI suite was not rerun for this change.

## P08 — Investigation, recovery, and patches

F36 checkpoint (2026-09-22): file/clipboard applicability preflight, staged three-way application,
conflict diagnostics, Create Patch file/clipboard export, diff Copy as Patch and contextual Ctrl+V
are verified. Tests establish exact mixed add/edit/rename staging, Cancel invariance and raw-byte
round trips. `npm run check` passes 438 tests with one existing skip; production build and F36/desktop
smoke scenarios pass. The initial full Electron suite had 26 passes, one opt-in skip and three older
`review-workflows` failures, all reproduced at unchanged baseline `e38c344` in a separate worktree.
See the [F36 handoff](reviews/f36-patches.md) for exact failures and limits. Mailboxes, merge-parent
export, special-path imports and broader P08 criteria remain partial.

Refresh follow-up (2026-09-22): all three baseline failures above are fixed. Reference context survives
same-repository refresh; operation busy state has an independent generation; empty sidebar sections
retain expansion intent. Review tests wait for the refreshed current branch and enabled actions.
`npm run check` passes 438 tests (one existing skip), production build passes, and the full headless
Electron suite passes 29 scenarios (one opt-in skip). See the
[refresh-fix record](reviews/reference-refresh-fixes.md). This closes the verification caveat without
promoting the remaining P08 scope.

F26 checkpoint (2026-09-22): manual Start/Bad/Good/Skip/Abort, visible range and first-bad/ambiguous
outcomes, graph navigation, and application-restart restoration are implemented. Disposable Git tests
and the headless Electron workflow verify the known threshold, skip log, original branch/ref/index
restoration and local-change guards. See the [F26 handoff](reviews/f26-bisect.md) for evidence, gates
and unverified variants. P08 remains partial for its other feature families.

Coverage: F06 expansion, F15 patch import and advanced export, F20–F21, F26, F36.

Catalogue anchors: P1-028–033, P2-005/P2-006; separate C05 slices for navigation, recovery and patches.

1. Add author/message/hash/path/content history search, rename-aware file/directory history, selected-code
   history, blame navigation, and historical file retrieval without overwriting the checkout.
   Captured search exposes Message/Author/Path/Diff Content and Repository/Current Branch scope, separate
   results and graph highlights. Hash search remains a project extension. History/Blame are separate
   inspectors with timeline/revision navigation; Back/Forward is established in Blame, not the main graph.
2. Show reflog entries and recover a selected lost commit to an explicitly named reference.
3. Add bisect start/good/bad/skip/reset with a visible range and state restored after app restart.
4. Add patch save/copy/import/apply, applicability preview, conflicts, and option to apply without committing.
   Captured preflight shows location and applicability, not a file/content preview, and applies the mixed
   text patch to index and worktree. Treat a content browser as an enhancement. Reject traversal/absolute
   paths and validate the selected repository and current state before application.

Acceptance:

- Validate blame attribution, file history, recovery refs, and bisect result on known fixtures.
- Preserve bytes/line endings when exporting/importing patches and explain rejected hunks.
- Search remains cancellable and bounded; changing the repository invalidates obsolete matches.
- Verify rename traversal, Blame Back/Forward availability, reflog graph mode/Exit, bisect Skip/Abort and
  staged mixed add/edit/rename patch contents with Cancel invariance. Report a first-bad bisect result
  as an outcome, without reproducing the captured Git Error presentation.

Completion (2026-09-26): the four requirements and acceptance criteria are verified for the Linux
phase scope in the [P08 handoff](reviews/p08-investigation.md). Captured History/Blame windows now
use compact revision/attribution rows and a shared timeline, including selected-revision changes and
correct original-file links. File Tree directories and committed-code selections open rename-aware
history; historical Save As preserves raw bytes outside the checkout. Search/graph/inspector reads
are cancellable and bounded, and explicit navigation survives watcher refreshes. Named branch/tag
recovery, expired objects and Bisect restart/Skip/Abort/result behavior have independent Git assertions.
Patch mailboxes preflight in a temporary index and stage one net delta without commits; merge exports
select an exact parent and unusual Linux paths retain their bytes. Scope, resource bounds, safety
refusals, visual evidence and the final verification matrix are recorded in the handoff. Earlier
slice descriptions retain their original dates and do not override this phase checkpoint.

Verification: `npm run check` passes **603 tests** (one opt-in skip), production build passes, and
**14 focused headless Electron scenarios** pass. The broad UI run has 57 passes, two opt-in skips and
one existing P03 viewport-retention failure, reproduced twice on untouched starting commit `3c343240`.
The handoff records that caveat without claiming a fully green application-wide UI matrix.

## P09 — Worktrees, submodules, and Git-flow

Coverage: F22–F23, F25.

**Complete for Linux phase scope — 2026-09-29.** The [phase handoff](reviews/p09-topology.md) contains
the acceptance traceability, original-image comparisons, independent policies and verification.
The earlier slice checkpoints below remain historical; their nested/missing/interrupted, detached/lock,
worktree-owned-topic and finish-continuation limitations are superseded within this phase.

Catalogue anchors: P2-001/P2-002 for worktrees/submodules. Git-flow remains public-only; it is not F38.

1. Worktree list/create/remote-checkout/open/remove/prune with linked-branch visibility and safe
   dirty/locked-worktree handling. Keep worktree tabs distinguishable and respect shared refs.
2. Submodule list/add/init/update/sync/remove, nested status, pointer diffs, navigation, and conflict handling.
   Make network or recursive mutation scope visible.
3. Git-flow initialization and feature/release/hotfix workflows with explicit dependency/capability checks.
   Keep ordinary Git available when the extension is absent.

Started F22 worktree slice (2026-09-20): add bounded `getWorktrees()` and operation-backed create,
remote-tracking checkout, remove, and prune capabilities. Worktree IDs and paths come from backend Git
topology reads; branch sources are revalidated, mutations serialize by common directory, and removal
guards current/main, dirty, locked, and missing states. The renderer adds the Worktrees section, linked
tab marker, Open/file-manager/Delete/Copy Path actions, branch context routes, and explicit force removal.
Disposable tests cover local/remote creation, occupied branches, dirty/locked guards, pruning, and parent
state; the headless Electron scenario covers the captured create/open/remove flow. Detached creation,
lock/unlock, nested worktrees, and the unobserved Fork dirty/locked presentation remain outside this
bounded slice. Submodule variants remain planned; F25 is recorded below.

Started F23 submodule slice (2026-09-20): add bounded recursive topology reads and operation-backed
add/init/update/sync/remove capabilities. Parent gitlinks are compared with the index and initialized
child HEAD; child dirty paths/counts, detached/missing/conflict states, exact parent-prefixed removal
paths, and a snapshot guard stay backend-owned. The renderer adds the nested Submodules section, Local
Changes revision cards and dirty warning, backend-resolved child opening, Update/Initialize/Sync/Remove
routes, and Add New Submodule dialog. Disposable tests verify clean/dirty/changed/missing states,
successful local initialization, dirty refusal, force removal, and parent preservation; the headless
Electron scenario verifies the captured dirty-child/child-tab flow and successful local Update. Nested
mutation, missing objects, interrupted/cancelled updates, and conflict continuation remain outside this
bounded slice.

F25 implementation checkpoint (2026-09-20): add conventional `gitflow.*` repository configuration
inspection and explicit initialize/start/finish actions. Feature branches start from develop and finish
back into develop; release and hotfix branches start from their documented base, finish into production,
create annotated version tags, and optionally merge the topic into develop before cleanup. The native
Git implementation refuses dirty/untracked/conflicted/pending-operation states, stale context, missing
bases, duplicate topics/tags, detached heads, and missing identity with typed capability/result messages.
The renderer adds a Git-flow toolbar/menu and initialize/start/finish dialogs. `tests/unit/gitflow-service.test.ts`
verifies refs, tags, content and refusal invariants; `tests/e2e/gitflow.test.ts` verifies the same three
lifecycles through the real Electron bridge. The [F25 handoff](reviews/f25-git-flow.md) records public
evidence, Linux adaptations and unverified variants. The separate Lean Branching menu remains F38.

Acceptance:

- Test shared/common directory coordination, dirty and locked worktrees, nested submodules, missing commits,
  detached submodule HEAD, and interrupted updates.
- Worktree removal and submodule removal preview exact paths and never recurse into unrelated content.
- Complete one feature, release, and hotfix lifecycle and verify branches/tags against expected Git state.
- Match linked-worktree identity and action availability, submodule old/new revision cards, dirty-child
  count and child-tab opening. The catalogue records failed local-transport Update, not successful init;
  verify success independently without copying the Windows fixture's protocol restriction into Linux.

Verified: all four criteria above. Worktree/submodule/Git-flow unit suites pass 23 tests; queue,
gitlink-conflict and IPC tests add cross-service coverage. Three P09 Electron scenarios plus the three
legacy F22/F23/F25 scenarios pass, including actual application restart. Full checks/build and the
subsequent full-suite correction are recorded in the handoffs. Additional Git-flow automation, captured but
unexecuted submodule Move/tool variants and native-platform/exact-default parity remain P14 questions.

## P10 — Rich diffs, LFS, and signing

Coverage: F24, F27–F28.

**Complete for Linux phase scope — 2026-09-29.** The
[P10 handoff](reviews/p10-rich-diffs-lfs-signing.md) maps all three requirements and acceptance
criteria to catalogue/public evidence, independently authored implementation and disposable Git,
LFS/TLS, GPG-agent and Electron verification. The dated bounded records below remain historical.
GIF first-frame, static WebP, BMP, TGA and restricted SVG join the existing PNG/JPEG modes;
File Tree and cached-LFS previews, zoom/pan and exact payload metadata retain bounded decoding.
LFS management includes explicit download/refetch/upload, root tracking edits, source-aware pattern
inspection and server-verified locks. Historical Save As downloads only the chosen missing object,
verifies size/hash and leaves the checkout pointer intact. Atomic repository GPG defaults preserve
inheritance, and protected-key cancellation/interruption is verified through the native agent.
Graphical pinentry, real hosting policies, native platforms and full codec/color parity remain P14.

Verification: 630 tests pass (one existing opt-in skip), build passes, and eight focused desktop
workflows pass. The original full UI run recorded 66 passes, two opt-in skips and an intermittent P07 keyboard-action
scenario, also reproduced on untouched `7b2624a` with a different assertion. No P10 acceptance criterion
remains unverified for the stated Linux policies. The [P07 focus follow-up](reviews/p07-focus-stability.md)
now resolves that failure and verifies the entire routine suite.

Catalogue anchors: P2-003/P2-011; C05 handles image/local-LFS slices. P04 owns large text and the safe
fallback. Signing, authenticated LFS and locks remain separately sourced public-only scope.

1. Implement safe image decoding and side-by-side/swipe/overlay/pixel comparison, plus binary metadata and
   bounded resource handling. Side-by-side, swipe and onion skin are captured; pixel comparison remains
   public-only. Isolate SVG rendering and avoid executable embedded content.
2. Add LFS capability detection, pointer/materialized state, on-demand content, transfer progress,
   tracked patterns, lock/unlock, and failures. Do not download large objects just by selecting a row.
3. Add signing configuration and verification for documented GPG workflows. Research other signing
   backends independently and record any extension beyond the documented target.

F28 bounded handoff (2026-09-22): implemented GPG/Unsigned/Git-default choices for commit/amend and
annotated tags, a repository-local key editor with effective settings and inheritance removal, and
explicit commit/tag verification. Status distinguishes trusted/untrusted, unsigned, invalid,
expired/revoked, unavailable key and unsupported format. Temporary repositories and isolated GPG
keyrings verify signatures, tampering, missing keys, cancellation, linked-worktree configuration and
stale settings. The headless Electron scenario exercises the real bridge and visible controls.
See [F28 signing](reviews/f28-signing.md) for commands, comparison evidence and verification limits.
Native graphical protected-key pinentry and the agent/platform matrix remain unverified. Global
settings pages remain F34; key generation/import/trust editing and SSH/X.509 verification are not
implemented. This does not complete P10's image/LFS acceptance criteria.

F27 bounded handoff (2026-09-22): static PNG/JPEG Side-by-Side, draggable/keyboard Swipe,
Onion Skin and independently specified decoded-RGBA Pixel comparison are implemented and verified.
Binary cards show original byte sizes and extension; additions/deletions, corrupt/unsupported/oversized
content and ambiguous multi-patch diffs retain explicit fallback states. The stable diff capability
provides optional validated raster payloads, with 4 MiB/4-megapixel/8192-edge bounds, sandboxed decode,
bitmap cleanup, no executable SVG, no file URLs and no lazy fetch for image reads. Disposable Git
tests and the headless Electron image scenario verify versions, alpha, dimensions, failure paths,
pointer/keyboard controls, historical switching and unchanged Git state. Shared diff/startup/inspector
regressions pass. See [F27 image diffs](reviews/f27-image-diffs.md) for the full evidence and limits.
SVG rasterization, other codecs/animation, zoom/pan and LFS-image resolution are not implemented;
exact 16-bit/color-profile comparison and the cross-platform/fractional-scale matrix remain unverified.
The broader P10 phase remains partial.

Acceptance:

- Test corrupt/large images, alpha differences, missing LFS objects, cancelled transfers, lock ownership,
  signing failure/cancel, unavailable keys, and an invalid signature.
- Secrets/passphrases remain outside renderer state and logs. Unsigned results are never labeled verified.
- Historical LFS Save As must retrieve the payload with the expected size/hash while leaving a worktree
  pointer unchanged. Local initialization/retrieval does not verify GUI push, locks or authenticated servers.

## P11 — Hosting integrations

Coverage: F29–F30.

**Complete for the researched Linux phase matrix; review corrections verified — 2026-09-30.** The
[phase handoff](reviews/p11-hosting.md) defines provider-specific account, activity and lifecycle policy
and links requirements/acceptance to mock contracts, private Git-helper checks, disposable Git and
headless Electron. It supersedes the dated limitations below within that matrix. GitHub device OAuth
now supports automatic renewal of returned expiring credentials; alternative client registrations,
live provider/native-keyring authorization and full Fork review/tray parity are not claimed. Azure's
documented browser PR scope is implemented without inventing an Azure account form. For tokens without
a supported safe self-revocation API, explicit provider management in the system browser supplies the
revocation workflow; no remote revocation is inferred from sign-out. The three acceptance criteria
remain below; the review follow-up verifies them without reading or exercising an existing real account.

Provider account correction (2026-09-24): the [new handoff](reviews/provider-accounts.md) supersedes
the clipboard/file acquisition and GitHub-only scope of the dated checkpoints below. Accounts now has
bottom +/− controls, all five requested provider forms, direct masked token entry, server-aware identity,
repository browsing and HTTPS Git credentials. GitHub additionally supports browser device OAuth when
the installation supplies its own registered public client ID. Token entry is an explicit, bounded
write-only exception to the older no-renderer-credential policy; all storage, HTTP and Git use stay in
main. Cancellation, failed replacement, server isolation and legacy saved accounts retain their guards.
P05's previously verified Linux network scope stays complete. F29/P11 remain partial for live OAuth
registration/provider authorization, automatic OAuth renewal, native keyring/platform coverage and
broader hosting features. Verification and evidence are recorded in the handoff; capture coverage is
not promoted.

GitHub accounts correction (2026-09-23): Accounts is embedded in File → Preferences. Login and
same-account token updates read a copied PAT in main, replacing the UI file chooser. Existing saved
accounts and new logins authenticate HTTPS clone/Test Connection/fetch/pull/push via a private
per-process helper. Entry order preserves default-account selection in the existing encrypted store;
hosted HTTPS clone URLs pin the selected public username. No credentials enter shared DTOs, renderer,
Git config, process argv/environment or ordinary logs. SSH retains native agent/key authentication.
Authenticated disposable HTTPS Git tests verify real clone/fetch/pull/push, expired/rejected credentials
and sign-out; Electron verifies Preferences/login/activity/clone handoff and settings/startup regressions.
See the [correction handoff](reviews/github-accounts-correction.md). This supersedes the following dated
file-selection/API-only workflow; prior live API checks are historical, not new live transport validation.

F29 GitHub checkpoint (2026-09-22): implemented File → Accounts, native token-file selection,
session-only accounts and opt-in OS-keyring-encrypted storage, same-account token replacement, sign-out,
paged accessible repositories, current-page filtering, HTTPS/SSH clone selection, and fixed repository,
PR and issue browser destinations. Existing branch PR creation handoffs remain available. Git transport
continues to use installed credential helpers/SSH agents; account tokens are used only for API reads.
No secrets cross shared DTOs/preload/renderer, and Linux plaintext keyring fallback is refused.

`npm run check` passes 367 tests with one existing skip; production build and the hosting/desktop
headless Electron scenarios pass. Mock contracts cover pagination, expired/revoked credentials,
permission/rate-limit/service/offline errors, malformed/oversized responses, cancellation and sign-out
races. Injected encryption tests verify restart, private atomic storage, replacement invariants and
credential removal. The user-supplied token exists only in `.idea/.githubtoken`: the opt-in read-only
verification uses it in memory, saves no credential copy, and suppresses identity/repository details.
Live identity and repository enumeration succeeded; no second page was needed, so live pagination is
not claimed. See [F29 hosting](reviews/f29-hosting.md) for evidence and exact commands.

F30 GitHub checkpoint (2026-09-22): File → Accounts provides Notifications and repository-scoped
Browse issues/Browse pull requests. GitHub searches apply open/closed/all, author, assignee and title
phrase filters with bounded paging and explicit incomplete/1,000-result limit messaging. Recent title
searches survive view changes within the Accounts dialog, scoped by account/repository/list kind.
Notifications show repository, title, timestamp, unread state and reason, with unread/all and
participation filters, Refresh, cancellation and safe browser handoff. Refresh is explicit; no polling,
desktop alerts or remote mark-read mutations are introduced. Full review editing remains unresolved.
Main owns credentials, API queries and window-scoped item selections; typed IPC validates both directions.
Sign-out aborts pending reads and invalidates selections. See [F30 handoff](reviews/f30-hosting-activity.md).
The supplied token remains only at `.idea/.githubtoken`; after implementation the live GET-only check
passed issue search, PR search and notifications without copying credentials or recording private data.
Synthetic contracts and the headless Electron workflow verify filters, paging, failures and browser links.
`npm run check` passes 376 tests with one existing skip; production build, hosting workflow and desktop
startup/isolation smoke pass. Light/dark screenshots were compared with the public reference.
P11 remains partial for the provider/platform matrix; automatic notifications and persistent recent
search history remain outside this explicitly refreshed GitHub slice.

F29/P11 remain partial: GitLab/Bitbucket/Azure/Gitea account setup and enumeration, self-hosted instances,
OAuth and automatic token renewal, remote revocation, live GitHub transport validation, and the real
Linux keyring/platform matrix are not implemented or verified. F30's verified GitHub scope is recorded
above; other providers remain separate. No hosting background polling is introduced.

No authenticated hosting workflow is exercised in the supplied catalogue. Keep public sources and the
verified browser handoff distinct from captured local Git coverage; missing captures do not drop this phase.

1. Define a provider interface and a provider-specific coverage table from fresh public evidence.
   Start with GitHub, then GitLab, Bitbucket, Azure DevOps, and Gitea where documented workflows apply.
2. Implement account setup, repository enumeration/clone selection, pagination, token refresh/revocation,
   self-hosted URL policy, and durable secure credential references.
3. Add documented issue/PR discovery, filters, browser handoff, notifications, and relevant repository links.
   Treat full in-app review editing as unresolved until research establishes its target behavior.

Acceptance:

- Mock service contracts cover pagination, rate limits, expiration, revocation, offline mode, and errors.
- No provider account is required for local Git. Signing out removes local secrets and stops background polling.
- Use a deliberately configured test account only for any future live network validation.

## P12 — Productivity and workspace completion

Coverage: F02–F03 workspace extensions beyond completed P02, F31–F34, F38. C01 brings shell work forward;
C05 covers productivity.
Catalogue anchors: P0-004–013, P1-032, P2-008/P2-009/P2-012–015.

Completion checkpoint — **2026-10-01**: all five requirements and the supported Linux settings
deliverables are implemented and verified under the explicit policies in the
[P12 handoff](reviews/p12-productivity-workspaces.md). Its retention table maps C01 state separately
across tab switches, workspace windows, normal restart, resize/zoom and workarea recovery. New workspace
capabilities preserve sender/owner validation and per-window session cleanup; shared Git mutation
queues remain authoritative. Git settings use fixed keys and the existing atomic config transaction.
The first full run exposed toolbar overflow at 880 pixels; the original geometry assertion now passes.
Repeated window cycles also verified/corrected last-workspace restoration. Ctrl+D targets the active
Changes, File Tree or focused summary file, with independently checked historical bytes.

Verification: 670 routine tests pass (six existing skips), production build passes, and the complete
headless suite passes 80 routine scenarios (three existing opt-in skips). Thirteen affected desktop
scenarios and the final three settings/workspace scenarios pass after the finishing corrections.
Physical native display/frame transitions, real GUI daemon/platform variants, Updates and exact
unobserved Fork semantics remain P14 or explicit deviations; they are not represented as implemented
parity. Earlier checkpoints below remain historical and are superseded within this Linux phase scope.

F38 checkpoint (2026-09-22): Branch and Repository menus expose reviewed Start/Sync/Finish,
also discoverable through Quick Launch. Named validated IPC, upstream-aware snapshots and
common-directory serialization reuse reference and P06 recovery services. Disposable tests
verify single/multiple-commit Finish, upstream/base Sync, stale reviews, clean-state and worktree
guards, and durable conflict Continue/Abort. Headless Electron verifies Cancel invariance,
the complete lifecycle and preload isolation. The [F38 handoff](reviews/f38-lean-branching.md)
separates catalogue UI evidence from the public proposal and independent execution policy.
Remote-ref restoration, base persistence, exact Fork outcomes and native platform/scaling
coverage remain unverified or intentionally excluded; F38/P12 remain partial for parity.

F31 checkpoint (2026-09-22): Quick Launch now supports Ctrl/Cmd+P, toolbar and File-menu
entry, fuzzy commands/recent repositories, branch/tag parameter selection for reviewed
Merge/Rebase, Checkout Branch, and bounded committed-file History lookup. Actual menu
callbacks supply command availability and shortcuts. Focus, dismissal, async cancellation,
lookup limits and stale repository context are covered by independent tests; Git operations
reuse existing backend validation and recovery. See [F31 handoff](reviews/f31-quick-launch.md)
for catalogue/public provenance, verification, screenshots and limits. Exact Fork ranking,
complete command inventory and the platform/performance matrix remain unverified. Custom
commands are owned by F32, and the broader P12 acceptance criteria remain partial.

F32 checkpoint (2026-09-22): File → Custom Commands manages saved/disabled definitions and input forms;
Repository, commit, branch, Local Changes file and submodule menus expose enabled actions. Main owns
preview tokens, target resolution, direct process argv, Bash environment variables, validated HTTP(S)
destinations, native sharing dialogs and common-directory serialization. All runs require review;
imports never enable or execute themselves. Output, cancellation and owner cleanup reuse Activity.
The independent JSON/variable conventions, synchronous-only execution policy and remaining parity
limits are in [F32 custom commands](reviews/f32-custom-commands.md). `npm run check` passes 394 tests
with one existing skip; production build, F32 headless Electron workflow and desktop isolation smoke
pass. Light/dark/narrow screenshots were compared with the catalogue and existing public references.
F32 remains partial for exact Fork aliases/formats, asynchronous/hidden-output modes and the platform
matrix; P12's broader settings, external-tool and workspace acceptance remains incomplete.

F33 checkpoint (2026-09-22): File → External Tools manages profile-owned editor/diff/merge/terminal
definitions with native executable Browse, Save/Cancel and confirmed removal. Historical file menus
materialize the exact selected Git bytes; working diffs distinguish staged/index/worktree/untracked
sides. Editor line handoff, repository terminal cwd and an optional Linux desktop terminal preset are
implemented. Merge tools return a temporary text draft to the conflict editor for review before its
snapshot-validated Resolve and Stage. Named IPC, process supervision, Activity/cancellation, private
temporary files and common-directory serialization preserve the established boundaries. Existing
file-manager and CLI/second-instance workflows are regression-tested.

Disposable tests cover quoting/unusual paths, exact historical/binary/CRLF bytes, rename/deletion,
configuration failures and stale guards, missing tools, cancellation, output limits, merge invariance
and repeated owner-close cleanup. A stale commit-context readiness race exposed by conflict staging
was corrected without relaxing backend validation; the original conflict scenario passes three
consecutive runs. See [F33 external tools](reviews/f33-external-tools.md) for reference findings,
screenshots, independent argument semantics and verification. Non-text/missing-stage merges, GUI
daemon and native platform matrices, crash cleanup and exact default-tool/shortcut parity remain
unverified or unimplemented. P12 remains partial for those variants and its broader settings/workspace
and retention acceptance criteria.

F33 verification: `npm run check` passes 410 tests with one existing skip; `npm run build` passes.
The F33 workflow and desktop isolation/commit/hook smoke both pass against the final build. The
custom-command and CLI/second-instance scenarios pass, and the conflict scenario passes three
consecutive runs after its readiness fix. Light/dark/narrow tool settings, historical handoff and
merge-review screenshots were compared with the original catalogue states. Tests use disposable
repositories/profiles and headless Electron; native terminal/editor windows were not opened.

1. Quick Launch with fuzzy commands, branch/file/repository lookup, discoverable shortcuts, and consistent
   action availability across keyboard, menus, toolbars, and context menus. The captured command →
   parameter chooser → existing action dialog is the baseline; fuzzy matching specifics remain public-only.
2. External editor/diff/merge/terminal/file-manager adapters with explicit executable/argument configuration,
   Linux desktop defaults, missing-tool diagnostics, and line/repository handoff.
3. User-defined contextual commands, optional input forms, shared definitions, variable expansion, output
   and cancellation. Imported definitions never auto-execute; preview expanded intent before first execution.
4. Finish repository grouping/scanning, additive repository-list navigation, tab reopening/reordering/colors,
   workspaces, multiwindow ownership, explicitly scoped saved layouts, preference migrations, issue-link
   rules, avatars, and accessible focus/shortcut customization. Preferences pages have their own captured
   inventory; visible current settings do not prove defaults. The two explicit settings deliverables
   below are required for F34/P12 completion; persisted preferences alone do not satisfy them.
5. Specify F38 Lean Branching Start/Sync/Finish separately from Git-flow. Its entries and a disabled Finish
   state are captured, but outcomes are not. Research the remaining behavior or document an independent
   specification before enabling operations; use P06's validated services.

Acceptance:

- All primary workflows are keyboard operable. Test each C01 retention-matrix entry across in-session
  switches, normal restart and display changes; do not promise that every pane/selection restores.
- Fuzz command-variable quoting and unusual paths. A repository-provided command definition cannot
  escalate into execution without the user selecting and enabling it.
- Repeat open/close/reload cycles without leaked listeners, processes, or repository watchers.
- External tools receive the selected historical blob, not the current checkout. Custom commands stay
  main-owned with validated definitions/variables; a captured Bash Command editor does not authorize a
  generic renderer command API. Forms, variable expansion and failures need independent specifications.

### F34 application settings and repository settings

Correction (2026-09-23): the global Accounts page now owns login, account details, repository/activity
browsing and clone handoff. The separate File → Accounts entry and Integration handoff were removed.
Preferences uses compact tabs, separated settings groups and expandable global Git origin details;
account navigation/details follow the public Windows reference. User-requested placement and clipboard
token acquisition are explicit adaptations. General, Git, Accounts and repository settings screenshots
were compared; the full preference inventory remains partial. See the
[accounts correction](reviews/github-accounts-correction.md).

Checkpoint (2026-09-22): both entry points and their bounded controls are implemented. Preferences
works without a repository and includes appearance, diff font/marks, commit guide/spellchecking,
automatic fetch, global identity, validated next-startup Git selection and existing integration managers.
Repository Settings provides local identity/removal/inheritance/origin, common-directory worktree scope,
one issue-link rule and existing remote/Git-flow handoffs. Save/Cancel, external-change detection and
atomic writes preserve unrelated configuration. Presentation keys remain compatible; Git settings use
the existing Git files, and inspector writes remain denied. See the [F34 handoff](reviews/f34-settings.md).

Verification: `npm run check` passes 421 tests with one existing skip; production build and four headless Electron scenarios pass: settings, desktop startup/
isolation/commit/hooks, catalogue foundation and catalogue changes. Unit verification covers scoped
identity, linked worktrees, includes, no-op invariance, stale writes/locks, failed preparation, executable
selection and validated IPC/listener cleanup. Final settings/startup reruns pass after the config-lock
handoff correction; the settings scenario also verifies live inspector appearance/issue updates and
rejection of inspector global reads. Screenshots were compared with P0-013 and public issue-link
states. F34/P12 remain partial for full preference inventory, workspaces, shortcut/avatar policy, the
complete retention/display matrix and native Wayland frame testing. The acceptance below remains the
full target, not a claim that every field/platform has been completed.

Scope clarification (2026-09-22): global preferences were previously implicit in P12 item 4 and F34;
repository settings lacked an explicit deliverable. Track both independently within F34. P02 supplies
persistence prerequisites; the checkpoint above records the new settings UI. See the
[settings evidence and limits](research/fork-public-surface.md#application-and-repository-settings).

1. **Global application settings:** provide a discoverable application-menu Preferences/Settings entry
   that also works with no repository open. Inventory General, Commit, Git, Integration, Custom Commands,
   and Updates against the captured Windows tabs; implement controls as their owning capabilities arrive.
   Cover appearance/diff/commit presentation, global Git identity, Git executable selection and diagnostics,
   background fetch, and external-tool configuration. Reuse existing preference values and services.
   Coordinate signing with P10, accounts with P11, commands/tools with P12, and updates with P14;
   unsupported sections remain explicitly deferred, not placeholder implementations.
2. **Repository settings:** provide a discoverable Repository-menu/sidebar entry scoped to the selected
   repository, with its name/path visible. Include repository-local author identity and an explicit
   inherit/remove-override action, plus repository issue-link rules and links to existing remote and
   Git-flow configuration where supported. Field inventory beyond public evidence is an independent
   product specification pending further research, not observed Windows 2.22 behavior. Define which
   settings are repository-wide versus worktree-specific before implementing linked-worktree editing.
3. **Scope and persistence:** distinguish application-profile preferences, global Git configuration,
   repository-local Git configuration, and effective inherited values. Show value origin and write scope;
   removing a local override must preserve the global value. Keep Git reads/writes in backend services
   behind named, runtime-validated IPC/preload capabilities. Preserve unrelated configuration, handle
   externally changed/unwritable configuration, and migrate existing preferences without data loss.
   Specify Save/Cancel or immediate-apply behavior per control; captured close-only trials do not prove it.

Acceptance for these two deliverables:

- Verify keyboard access, focus restoration, validation and error states for both entry points; global
  settings work without a repository, and repository settings cannot silently retarget after a tab switch.
- Use temporary repositories and an isolated global Git configuration to verify global/local identity,
  effective inheritance, removing overrides, isolation between two repositories, and linked-worktree scope.
  Opening/closing without edits and canceling unapplied edits must leave configuration and Git state intact.
- Verify persistence after restart, migration of existing preferences, and propagation to affected open
  repositories/windows. Settings must affect their advertised operation, not only save a UI value.
- Test invalid values, missing Git/tools, write failures and external configuration changes without
  losing unrelated settings. Credentials stay outside renderer state and ordinary preference storage.
- Compare implemented pages with matching reference states and record remaining field-level unknowns.
  Neither settings surface is complete until its supported controls and scope behavior are verified.

## P13 — Statistics and optional AI integrations

Coverage: F35, F37. These are separate slices; AI is never required for normal Git use.

Completion — **2026-10-01**: [P13 handoff](reviews/p13-statistics-ai.md) supersedes the bounded
checkpoints below. Statistics now aligns with P2-010's nested folder/file tiles and narrow activity
sidebar, with compact calculation options and bounded/paged rendering. Existing independent UTC,
raw-author and Git activity tests pass. AI adds named Claude Code/Codex/Cursor CLI adapters and local
Ollama alongside OpenAI; custom commit/review requests, versioned saved public choices, disabled
restart, and root/first-parent amend generation complete the specified Linux workflows. Preview/Send,
editable draft guards, owner cancellation, private keys and inert results are retained. Shutdown drains
agent cleanup. Current vendor contracts and locally installed Codex/Claude help were checked; actual
provider calls were replaced by deterministic HTTP/process stand-ins during testing.

Verified: `npm run check` (693 passing tests, 6 existing skips; type/lint/format pass), `npm run build`
via `test:e2e`, and all four focused Electron scenarios (F35, F37, P13 and desktop isolation/preload/
commit/hooks). Light/dark/narrow captures were compared with original P2-010, P0-013/P0-030 and public
Commit preferences evidence. No user repository, live provider credentials, private bundle or app
reference assets were changed. Live provider/version/model compatibility, Windows/macOS execution,
native frame/scaling/accessibility and P14 large-history budgets remain explicitly unverified release
gates; no exact undocumented Fork AI/aggregation parity is claimed.

F35 bounded slice verified 2026-09-22: Repository Statistics and Treemap, UTC date filtering,
monthly chart/contributor table/donut, weighted selectable file/folder activity and Commits/Authors
details. Main owns validated, cached, cancellable HEAD-history reads; metrics, resource limits and
deliberate window/layout adaptations are specified in the [F35 handoff](reviews/f35-statistics.md).
`npm run check` passed (427 tests, one existing skip), `npm run build` passed through `test:e2e`,
and both F35 Electron workflow and desktop/preload smoke tests passed. Original P2-010 screenshots
were compared with light/dark/narrow Linux captures. No repository data leaves the machine through
this feature. F37 is tracked in the checkpoint below; 100k-history performance and native/scaling/accessibility parity
remain unverified P14 criteria. P13 stays partial.

F35 follow-up: date filtering now precedes detailed activity reads and range limits. Standard/2×/5×/10×
computation budgets have explicit performance warnings and aligned backend/preload deadlines. A disposable
10,005-commit regression fixture covers author-date ordering and selected-only diffs; an opt-in read-only
SillyTavern Electron check confirms 9 commits for September 1–14 and all 11,805 commits at 2×.
Follow-up validation: `npm run check` passed (428 tests, one existing skip), production build passed,
and the F35, opt-in existing-repository and desktop/preload Electron checks passed.

Catalogue anchor: P2-010 for Statistics/Treemap (C05). AI integrations remain public-only and require
their own tool/platform research; no account or provider behavior follows from this bundle.

F37 bounded checkpoint (2026-09-22): File/Preferences → AI Integration supports an explicitly selected
OpenAI API model and native key-file setup, disabled by default and session-only. Local Changes →
Generate Message and Repository → AI Code Review provide backend-owned staged/branch/commit-range
diff previews, one-use Send, cancellation, editable draft replacement and inert findings. Main owns
credentials, fixed-origin HTTP and resource/lifetime limits. Opening a repository or diff sends nothing;
Disable aborts work and forgets the key. The [F37 handoff](reviews/f37-ai.md) records independent
semantics, fresh per-platform public findings, reference comparison and unsupported variants.

Final `npm run check` passes 461 tests with one existing skip, including type, lint and formatting checks.
The production build, desktop isolation/preload/commit/hooks smoke and F37 headless Electron workflow
pass. The latter covers no-repository setup, zero requests before Send, staged-only material, editable
draft use, newer-draft preservation, range review, inert output, cancellation, sanitized authentication
failure, disable and unchanged refs/index/worktree. Light/dark/narrow captures were compared with the
original settings/composer screenshots and public OpenAI preferences screenshot. Unit and contract
checks cover ownership, cancellation, expiry, key isolation, bounds and provider failures. No live
provider account was used. F37/P13 stay partial for Claude/Codex/Cursor CLI adapters, local inference,
custom prompts, amend generation, persistent AI configuration and native-platform matrices.

1. Statistics: cached aggregate activity, contributor/time summaries, and repository treemap.
   Match date-range/month chart/contributor table and donut plus file tiles with Commits/Authors views.
   Bound computation and keep large repositories cancellable. Define metric, date and tile-size semantics
   independently; exact aggregation algorithms are not established by the captured presentation.
2. AI adapters: research each publicly documented tool and platform, then add explicitly configured
   commit-message and branch/range-review requests. Preview the repository material being sent,
   support cancellation, and handle missing tools or authentication.
3. Generated messages are editable drafts. Review output cannot execute commands or mutate a repository
   automatically. Keep provider selection, retention behavior, and local versus remote execution visible.

Acceptance:

- Compare aggregate values with independent fixture calculations; time zone/author alias choices are explicit.
- No code leaves the machine merely by opening a repo or diff. Disabling an integration stops its activity.
- No model/provider credentials enter shared DTOs, screenshots, or logs.

## P14 — Parity audit and Linux distribution

Coverage: every F-item and accumulated platform differences.

1. Revisit the dated catalogue and public research; publish a feature-by-feature verified/partial/unsupported ledger.
   Resolve undocumented assumptions or state them as deliberate differences.
2. Benchmark large/deep histories, many refs, huge diffs, large monorepos, watcher storms, concurrent tabs,
   and worktrees. Profile actual bottlenecks; add workers/caches only where justified.
3. Exercise accessibility, keyboard layouts, IME, fractional scaling, high contrast, multiple displays,
   Wayland/X11, GNOME/KDE, keyrings, SSH/GPG agents, permissions, and package installation on clean Linux hosts.
4. Finalize independent name/icons/app IDs, license attribution, signing, installer metadata, update strategy,
   settings migrations, crash recovery, and rollback. Build/test Windows/macOS separately if release scope includes them.

Acceptance:

- Smoke-test installed AppImage/deb distributions and the supported Linux matrix, with sandbox enabled.
- Every claimed feature links to a captured case/finding or public source and independent implementation
  tests/manual verification; public-only targets, remaining unknowns and deliberate deviations are explicit.
- Agree measured startup, memory, graph/diff latency, and cancellation budgets using recorded hardware/data.
- Release artifacts are reviewable locally. Publishing and signing-identity use are separate release actions.

## Test data and evidence strategy

Maintain a TypeScript fixture catalog, introduced in P01 and expanded by phase:

| Fixture family    | Essential cases                                                                                     |
| ----------------- | --------------------------------------------------------------------------------------------------- |
| Repository shape  | Empty/unborn, normal/bare, detached HEAD, nested path, `.git` file, linked worktrees                |
| History           | Linear, merge/octopus, unrelated roots, renamed paths, empty commits, signatures                    |
| Worktree/index    | Partial stage, conflict stages, untracked/ignored, CRLF, no final newline, modes, symlinks          |
| Paths and content | Spaces, Unicode, newlines, leading dashes, case differences, binary/large/malformed data            |
| Operations        | Interrupted sequencer, dirty checkout, locks, concurrent external edits, cancelled process          |
| Remotes           | Local bare remotes, divergence, rejected lease, missing upstream, controlled auth failure           |
| Scale             | At least 100k commits, 1k refs, many changed files, large diffs; record machine and repository size |

Use parser unit tests for format edge cases, integration tests against real Git for semantics, and Electron
tests for complete workflows. Assert repository state independently of the application's own parser.
Keep live provider tests opt-in; routine tests remain local and deterministic.

Port relevant synthetic scenarios from the catalogue's descriptions into this TypeScript fixture catalog;
do not execute its Windows capture/fixture scripts. Link tests to exact case/finding IDs and distinguish
recorded before/after Git evidence from our independent assertions. Hashes, HWNDs, absolute Windows paths
and screenshot coordinates are provenance, not implementation constants.

## Suggested next request

> Continue the Tauri migration from docs/reviews/tauri-migration.md. Take the first open item of its
> remaining-work list that the current host can verify, and keep the defect list current.

Earlier suggestion, still open:

> Continue P14 from docs/reviews/p14-release-audit.md. Close one of its explicit native desktop,
> accessibility, keyring or live-provider verification gates on an appropriate test host. Preserve the
> feature ledger's unknowns and independent policies. Publishing and signing remain separate actions.

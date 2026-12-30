# Fork catalogue alignment — 2026-09-20

## Request-option persistence correction — 2026-12-29

Deliberate adaptation, from a review of the 2026-10-25 retention policy below; not an observation
of Fork. An option that destroys work or overwrites a remote is no longer remembered between
dialogs: forced branch, worktree and submodule removal, deleting the upstream branch with a
branch, deleting a tag on remotes, force push, and discarding local changes on checkout. Each
starts off in every dialog. Discard holds only for the dialog in which it was chosen, and a
`discard` left in storage by an earlier version is ignored. An option whose default is the menu
action that opened the dialog (Apply against Pop for a stash, Push against Force Push) is not
remembered either. Keep and Stash for local changes, and the other request options, are retained
as before. The registry is `src/frontend/react/hooks/use-request-preference.ts`. Confidence in the
captured merge-option retention is unchanged; whether Fork remembers these destructive options
was not captured and stays unknown.

## Tauri migration — 2026-12-29

The move from Electron to a Tauri shell and a Rust backend changes no captured or public Fork
behaviour on purpose and adds no parity claim. Platform differences that a user can meet are in
the [defect and difference list](../reviews/tauri-migration-defects.md): among them, a custom
command with "wait for exit" off now starts detached and reports "Started.", and quitting waits
for a hosting token renewal that is under way. Linux follows the Windows 2.22.0.0 reference as
before; the web view is now WebKitGTK, so pixel comparisons made with the Chromium build should be
repeated before the next styling change. Windows and macOS builds of the new shell do not exist yet.

## Request-option persistence — 2026-10-25

The [source record](fork-public-surface.md) separates the user's global retention policy from the
Windows 2.22.0.0 observations captured on 2026-09-19 and catalogued on 2026-09-20. The original
`P1-006-squash-subcase:F1` and `P1-006-no-commit-subcase:F1` cases, screens 0252/0241 and linked
before/after Git manifests, status and graphs establish the sampled cross-repository merge choices
with high confidence. `P1-001-create-rename-delete-subcase:F1`,
`P1-003-clean-reapply-subcase:F1` and `P1-027-hard-reset-subcase:F1` supply branch/checkout/Reset
context. Their capture limits remain; no universal Fork retention behavior is inferred.

The [typed registry](../../src/frontend/react/hooks/use-request-preference.ts) gives reusable
workflow options application-profile scope, including after Cancel and restart. Branch/tag/checkout,
network, merge/rebase/history editing, stash/patch, initialization/hosted-clone protocol, worktree/submodule/Git-flow,
signing/LFS, recovery, AI comparison and statistics controls use the last explicit choice. The
checkout local-changes policy is shared across create-and-checkout, local/remote branch checkout
and detached checkout. Context-dependent initial defaults remain until a user explicitly chooses.
Reset mode has no persisted key and starts at Mixed. Target identities, text and transaction
acknowledgements remain tied to the current operation; remembered defaults grant no operation approval.

Existing versioned renderer storage supplies validation and same-window/cross-window preference
events. No Git settings, generic capabilities or security boundaries change. Inapplicable stored
options are masked by the existing capability/target checks, and force push still requires its fresh
lease review. No layout/style changes require a new visual correction; existing Linux adaptations,
native Windows/macOS verification gaps and phase/parity status remain. The private bundle is unchanged.

Verification: `npm run check` passes 767 tests (13 capability/benchmark skips), production build
passes, and all 55 selected headless Electron scenarios pass across the verification runs. Four new
cases cover global retention, restart, Reset safety, invalid saved values and cross-window Push
target visibility. Initial test-readiness and old-default assumptions and their corrections are
retained in the [progress ledger](../implementation-plan.md#progress-ledger). Independently captured
[remembered Create Branch](../../test-results/request-preferences/request-preferences-reques-092d7--windows-and-a-full-restart/remembered-create-branch.png)
and [Mixed Reset](../../test-results/request-preferences/request-preferences-networ-46821--Reset-always-reopens-Mixed/reset-default-mixed.png)
were checked against the original branch/checkout/Reset screenshots. Existing composition and
independent artwork are retained; selected options reflect the requested policy.

## Toolbar and Activity correction — 2026-10-25

The [source record](fork-public-surface.md) distinguishes the user's correction from the bounded
`P0-003-baseline-subcase`, `P0-009-toolbar-hover-subcase` and `P1-011-delayed-local-cancel-subcase`
observations. `Toolbar.tsx` now gives both sides equal space so the repository control is centered
against the window; Branch/Git-flow remain beside it and the trailing controls remain right aligned.
The center shrinks and long workspace names truncate at compact widths. `App.tsx` no longer opens
Activity when starting stash, LFS, network, merge/rebase, interactive rebase or history operations.
The Activity button still opens details; operation progress and errors retain their existing surfaces.

Compared original screen-0013 with Linux before/after captures in `test-results/toolbar-before/`
and `test-results/toolbar-after/`; workflow captures are in `test-results/toolbar-activity/`
and final toolbar captures in `test-results/toolbar-final/`.
The toolbar regression checks centering, command bounds, accessible names and settings entry at
720, 780, 1024, 1080, 1081, 1280 and 1920 pixels with a long workspace name. Existing operation tests
now explicitly open Activity to inspect details and assert that success/refusal leaves it hidden.
Responsive dimensions and extra commands remain independent adaptations; no private assets changed
or case-level unknowns were promoted. Native Windows/macOS verification remains outstanding.

## Performance follow-up — 2026-10-25

The [optimization record](../reviews/performance-optimization.md) retains F05 graph projection and
F09 selected-diff behavior while removing measured redundant computation and Git output. Reviewed
`P0-026:F1` and `P2-017:F1`, their original cases, rename/graph screenshots and Git manifests;
the public-surface update records date, confidence and platform limits. No layout/style changes
require a new before/after visual correction. No captured case, Fork speed claim or feature-completion
status is promoted. The private bundle is unchanged; Linux measurements do not establish native
Windows/macOS performance or Fork's unknown collapse algorithm. P14 remains partial.

## Branch-use correction — 2026-10-15

Scope: F12/P05 sidebar selection, upstream warning and checkout; F15/F17/P06 saved-change recovery;
P14 branch-operation work. Research references and confidence are recorded in
[the public-surface update](fork-public-surface.md). The private bundle is unchanged.

Before editing presentation, compared the original `P1-003:F1` conflict screenshot
`20260919T155618_564846Z_continuous04-dirty-autostash-conflict_de1cbb`, the delete confirmation from
`P1-001-create-rename-delete-subcase:F2` (`20260919T202059_551877Z_branch-delete-confirm_3ac564`),
their case JSON/Git evidence, and the public 1.48 branch-status/multiple-selection images. The
application baseline is `test-results/branch-baseline/branch-usage-sidebar-warns-cd0a0-Ctrl-Shift-branch-selection/branches-before-selection.png`.
It displayed a trailing "gone" label and supported only one sidebar selection.

The correction uses an independently drawn small yellow triangle over the branch/check glyph and
a row tooltip naming the missing upstream. Ctrl/Cmd toggles branches, Shift extends a visible range,
right-click retains selected branches, and Delete/the counted menu opens the existing bounded review.
Current/occupied branches remain protected, force remains explicit, and remote refs are retained.
The grey selection rows and corner warning were compared again against the original/public images
using `test-results/branch-complete/branch-usage-sidebar-warns-cd0a0-Ctrl-Shift-branch-selection/`.

`P1-003:F1` establishes a switched destination and retained stash with conflict resolution available.
The application now closes the checkout dialog and opens Local Changes for recovery. The durable
journal records the source branch/tip and destination identity; Abort offers returning to the unchanged,
unoccupied source branch, or staying on the destination. The return option is a deliberate extension
requested by the user; the original captured Abort stayed on the destination. Comparison of
`test-results/branch-complete/branch-usage-checkout-keep-d6b71-and-can-return-after-reload/checkout-abort.png`
retains the compact confirmation and top recovery banner. Clean reapply removes only its automatic
stash; conflicted/manual/index-fallback paths retain it. Private staged/untracked variants remain
unknown; independent repository tests establish this implementation's behavior.

The process-count and delayed-refresh tests establish bounded performance improvements, not native
Windows timings or full Fork speed parity. P14 remains partial. No broader catalogue topic is promoted.

## Earlier corrections

Compact toolbar correction — **2026-10-09**: [the CI record](../reviews/ci-releases-electron.md#compact-toolbar-correction--2026-10-09)
links W3C/Playwright naming contracts and independent F31/F34 regression evidence, with high confidence
for the locally reproduced failure. Hosted desktop sizes exposed the shared responsive breakpoint;
final native/package checks pass on all three OSes. No layout/style or private evidence changes, and no additional Fork
behavior, visual comparison or case completion is inferred.
The hosted follow-up confirms native macOS package checks and adds independent F02 coverage-state
notification evidence using Node's documented fs.watch caveats; the final hosted watcher tests pass.

Release validation correction — **2026-10-08**: [watcher and package-test evidence](../reviews/ci-releases-electron.md#first-hosted-run-correction--2026-10-08)
concerns independent F02/F03 resource lifetime and F32/F33/F37 test portability. The responsive editor
already fits smaller desktops; only its test assertion changes. Catalogue observations, screenshots,
private assets and case-level unknowns remain untouched. Local checks do not establish the next
hosted matrix or publication outcome.

Fifth CI follow-up — **2026-10-08**: [the history-menu correction](../reviews/cross-platform-portability.md#fifth-ci-failure-follow-up--2026-10-08)
adds independent F19/P08 reference-readiness and dismissal/replacement evidence. The original commit
target and backend guards remain authoritative. This adds no Fork finding, layout/style change,
private asset or visual-parity claim; the latest local correction still needs hosted confirmation.

Fourth CI follow-up — **2026-10-08**: [the hunk-refresh and harness record](../reviews/cross-platform-portability.md#fourth-ci-failure-follow-up--2026-10-08)
adds controlled implementation evidence for preserving a hunk action through an unchanged refresh
and refusing changed file contents. These are independent F10/P04/P14 corrections; no layout/style,
private asset or catalogue finding changes. Hosted Windows results at `eb0702b` remain separate from
the latest local corrections and their outstanding native rerun.

Third CI follow-up — **2026-10-08**: [the correction record](../reviews/cross-platform-portability.md#third-ci-failure-follow-up--2026-10-08)
records F12/F16/F31 reference readiness and native sandbox-test scope. Confidence is high for the
controlled implementation regressions; hosted macOS and Linux package results are recorded separately
from the latest unverified native corrections. No layout, styles, private assets, catalogue IDs or
case-level unknowns change.

CI follow-up — **2026-10-08**: [runner evidence and corrections](../reviews/cross-platform-portability.md#second-ci-failure-follow-up--2026-10-08)
cover credential/GPG socket paths, sandbox startup and test synchronization. These are independent
F13/F24/F28/F29/F31/P14 implementation changes, with high confidence for exercised Linux regressions
and native Windows/macOS reruns outstanding. No layout/styles or private assets change; all original
case/finding IDs, visual comparisons and unknowns retain their existing scope.

CI portability correction — **2026-10-07**: see the
[failure follow-up](../reviews/cross-platform-portability.md#ci-failure-follow-up--2026-10-07) for F13/F24/F37
implementation changes and primary platform contracts. Local regression confidence is high; native
Windows/macOS and hosted sandbox outcomes require CI verification. No visual changes or new Fork
observations are claimed, and all original case-level unknowns and private evidence remain unchanged.

Portability implementation review — **2026-10-06**: the
[cross-platform correction record](../reviews/cross-platform-portability.md) maps F01/F03/F13/F17/F31/F34
to Windows regressions, synthetic macOS event/shortcut coverage and primary runtime documentation
(accessed 2026-10-06). High confidence applies to exercised implementation cases; native macOS remains
unverified. No new Fork observation, layout comparison or case completion is inferred. The linked
private catalogue remains absent and unchanged; all existing finding IDs and unknowns are retained.

Windows implementation correction — **2026-10-01**: the
[compatibility follow-up](../reviews/windows-compatibility.md) supersedes F32/F33/F37's Windows
exclusions and the initial failing-suite status below. F07/F08/F09/F21/F23/F27 also receive native path,
diff, background-refresh or test-harness corrections. Evidence concerns this implementation, with high confidence for
the exercised fixtures; P2-013/P2-015 and other original case/finding unknowns remain unchanged.
No private capture or asset was altered, and no layout/screenshot equivalence is inferred.

Windows portability follow-up — **2026-10-01**: see the [Windows audit](../reviews/windows-portability-audit.md).
The earlier P2-013 sizing and P2-015 restart anchors retain their original confidence and unknowns.
Native window controls, programmatic bounds, CRLF commits and profile restart now have independent
Windows 11 implementation evidence; no new Fork behavior or visual equivalence is inferred. The linked
private catalogue is absent here, so this pass changes no layout/styles or private references.
F22 native path normalization and the watcher correction are backend portability fixes. That initial
checkpoint retained F32/F37 exclusions and failing tests, superseded by the implementation correction above.

P14 audit — **2026-10-01**: the [audit ledger and deviations](../reviews/p14-release-audit.md) connect
F01–F38 to catalogue/public evidence and independent tests. Original P2-012:F1 light/dark Local Changes
and P2-017:F1 graph screenshots were compared before/after contrast corrections. P0-012 focus trials,
P2-013 sizing, P2-014's unknown 125% DPI and P2-015 restart limits remain. Windows 2.22.0.0 capture
confidence stays high only for sampled states. Linux adaptations improve contrast, modal/input-method
ownership, tab Delete and renderer recovery; they do not reproduce trapped focus or claim native DPI
equivalence. Private images and capture status are unchanged. P2-011 F1–F4 still anchors LFS cards/Save As;
installed-tool refetch probing and operation-scoped credential rejection are independent corrections
backed by real 3.4.1/3.8.0 tests and public sources. The 226-image public index was restored. Native
desktop/AT/keyring/live-service and release-identity/budget gates keep P14 partial.

The P0-031 cancel/submit subcases (F1 each, 2026-09-19, high confidence for sampled Amend behavior)
remain the composer reference. P14 also fixes an independently reproduced watcher/completion race that
left Amend disabled after a successful commit. A held Git process verifies restoration without extra
commits or index/worktree changes; this adds Linux timing evidence, not a new Fork observation.

Ollama model selection — **2026-10-25**: the user-requested
[discovery follow-up](../reviews/p13-statistics-ai.md#ollama-model-discovery--2026-10-25)
uses explicit connection to populate installed-model choices. Official
[Ollama list-models documentation](https://docs.ollama.com/api/tags), accessed 2026-10-25, supplies
the HTTP contract (high confidence for documented behavior). F37 still has no private AI case.
`P0-013-general-git-subcase:F1–F4` (Windows 2.22.0.0, 2026-09-19) and the existing
[TrackerWin 2808 screenshot](https://github.com/fork-dev/TrackerWin/issues/2808) (Windows/light,
2026-06-22, version unstated) establish surrounding preferences only. Original case/screenshot and
linked unchanged-Git evidence were reviewed. The selector, connection/refresh actions, error/empty
states and verification of remembered choices are deliberate independent behavior. Linux retains
the compact tabbed modal. Post-change light/dark/720×680 captures were compared with those original
settings references; selector and actions remain visible. Check/build and four focused Electron
scenarios pass; live/native compatibility and unobserved Fork AI variants remain unknown.

P13 alignment — **2026-10-01**: [implementation and verification record](../reviews/p13-statistics-ai.md).
`P2-010:F1` (2026-09-19, Windows 2.22.0.0, 96 DPI, high confidence for the sampled state) now maps to
compact range/options controls, nested neutral treemap groups with independent file icons, selected
blue borders and a narrow Commits/Authors sidebar with contribution bars. The orange chart and
contributor table/donut remain. Original case, screens 0515–0517 and linked Git manifests/graphs were
reviewed before edits and compared with Linux light/dark/narrow captures afterward. Explicit dates,
UTC/raw-author metrics, total monthly series, Unicode paths, bounded/paged rendering and a shared modal
remain deliberate adaptations. Aggregation and tile algorithms are still unknown in Fork.

F37 has no private AI case. `P0-013-general-git-subcase:F1–F4` and `P0-030:F1` retain their original
2026-09-19 settings/composer/Git scope. The restored Windows/light
[TrackerWin 2808 image](https://github.com/fork-dev/TrackerWin/issues/2808) (2026-06-22, version unstated)
supports the additional Preferences → Commit entry point. [Windows](https://fork.dev/releasenoteswin)
and [Mac](https://fork.dev/releasenotes) release claims and current vendor CLI/API sources, accessed
2026-10-01, are linked in the handoff. Claude Windows/Mac, Codex Mac and Cursor Mac messages remain
distinct documented inventories, not inferred cross-platform behavior.

The new provider/default-request pages, remembered public choices, session activation, explicit preview
and Send, root/first-parent amend and local Ollama are independently specified. Fresh captures cover
light/dark and 720-pixel layouts; request actions remain visible while content scrolls. All AI output
is inert, credentials remain outside DTOs, and controlled tests preserve Git refs/index/worktree.
Live providers and native frame/scaling/accessibility matrices remain unverified. No private artifact,
case coverage status or reference image was changed; no capture alone is counted as implementation.

P12 alignment — **2026-10-01**: [implementation and retention record](../reviews/p12-productivity-workspaces.md).
`P0-008-toolbar-dropdown-subcase:F3` and `P0-005-tab-sidebar-subcase:F1` guide the workspace dropdown
and named additive repository list; separate window ownership, saved layouts and tab colors have an
explicit independent Linux specification. `P0-013-general-git-subcase:F1–F4` guides compact tabs,
source folders, the diff preview and General/Git controls. Preferences now embeds the tool and custom
command editors from `P2-009-configuration-subcase:F1` and `P2-008-create-execute-remove-subcase:F1–F5`.
`P2-009-custom-viewer-subcase:F2` supplies the historical Ctrl+D route. Original cases, full screenshots,
UIA and no-mutation comparisons were consulted; capture dates are 2026-09-19/20, Windows 2.22.0.0,
96 DPI, high confidence within each trial. Unchecked command options and workspace configuration
outcomes remain uncaptured; new behavior is not relabeled as observed Fork behavior.

The restored public Windows Commit screenshot from [TrackerWin #2808](https://github.com/fork-dev/TrackerWin/issues/2808)
(2026-06-22, light, unspecified version; accessed 2026-10-01) supplements guide/spelling controls.
The [Windows notes](https://fork.dev/releasenoteswin), [Quick Launch article](https://fork.dev/blog/posts/quick-launch/)
and [Lean Branching proposal](https://github.com/fork-dev/TrackerWin/issues/1432) provide public-only
context. The newer 2.23 release does not replace the catalogue baseline. No new screenshot was added
to the public manifest; all 226 existing references remain local and unbundled.

The explicit retention matrix follows P0-028/P0-032 and P2-015: ordinary restart selects HEAD/Commit;
drafts/recovery and useful pane dimensions persist independently. The first desktop run exposed the
new workspace button overflowing at 880 pixels; the compact toolbar threshold was corrected while
retaining the original zero-overflow assertion. Native Wayland frame/physical monitor checks remain
unclaimed. Reference coverage statuses and case-level unknowns are unchanged.

P11 review correction — **2026-09-30**: the
[correction record](../reviews/p11-hosting.md#review-correction--2026-09-30) retains the omitted F16
failure and its controlled reproduction. Rechecked `P1-006-noff-subcase:F1–F2`, its original case,
`screen-0246` and after refs/graph (Windows 2.22.0.0, 2026-09-19; high confidence within the recorded
trial). Refreshing an initially incomplete menu while preserving cancellation is independently
specified Linux behavior; no Fork timing behavior is inferred. Existing P0-013/P1-012 and public
Accounts/notification comparisons remain applicable; no styling, assets or capture status changed.

The fresh [Bitbucket workspace endpoint](https://developer.atlassian.com/cloud/bitbucket/rest/api-group-workspaces/#api-user-workspaces-get)
and [API-token scope reference](https://developer.atlassian.com/cloud/bitbucket/rest/intro/#forge-app-and-api-token-scopes),
accessed 2026-09-30, require the distinct workspace-read scope. High confidence applies to provider
protocols, not an authenticated Fork capture. Guidance and denied-access errors now name that scope.
Preference-error credential continuity, retained polling deadlines and isolated browsing cursors have
synthetic regression coverage. The follow-up passes 660 unit tests and all 78 routine Electron scenarios;
the handoff retains the earlier saved F16 failure and controlled pre-fix failures instead of treating
successful reruns as their resolution.

P11 completion — **2026-09-30**: the [hosting handoff](../reviews/p11-hosting.md) supersedes the
bounded F29/F30 checkpoints within its researched Linux matrix. Rechecked the P0-013 preferences
dossier, original case/screen-0123 and Git invariance, plus P1-012's local-clone case/screen-0295 and
clone-after manifest. These retain high confidence only for Windows 2.22.0.0's sampled local states
(2026-09-19); authenticated account/activity workflows remain uncaptured.

Public gap references, restored/reviewed 2026-09-30: Windows dark Accounts from
[TrackerWin #2826](https://github.com/fork-dev/TrackerWin/issues/2826) (2026-07-31, version unstated),
the undated macOS light inbox on [Fork's product page](https://fork.dev/), and the macOS dark
[Tracker #2562](https://github.com/fork-dev/Tracker/issues/2562) (2026-02-25, version unstated).
Medium confidence applies to visible controls/card composition. Account actions and Enable Notifications
now align with detail values; the compact bell opens two-line repository/time/title cards. Before/after
light/dark and narrow captures are linked in the handoff. The full routine suite passes after correcting
the new toolbar's 880px overflow; the original tolerance is unchanged and an independent 780px check passes.

Seven account forms, current Bitbucket API-token/workspace paging, Enterprise activity, persistent title
queries, opt-in shared notification schedules, expiring device-token renewal and registered-server PR
handoffs have independent fixture verification. The [fresh source matrix](fork-public-surface.md#p11-hosting-source-refresh--2026-09-30)
distinguishes provider protocols from observed Fork behavior. Linux toolbar placement, no remote avatars,
explicit encrypted storage, browser revocation, conventional SSH ports and non-GitHub browser activity
are deliberate adaptations. Live authorization/native keyrings, alternate OAuth providers, exact polling/
tray behavior and in-app review editing remain unclaimed. No bundle files/assets/capture status changed.

P07 focus correction — **2026-09-29**: [runtime evidence and regressions](../reviews/p07-focus-stability.md)
close the application shortcut-targeting defect against `P1-023-plan-execution-subcase:F1–F3`.
The original Windows 2.22.0.0 case (2026-09-19), `screen-0367` and linked message/file results were
rechecked, with high confidence for the captured sequence. New tests control Linux frame timing and
verify that later focus keeps ownership of the next shortcut. That interleaving is independent
implementation evidence; the captured editor layout, action/message rules and unknowns are unchanged.

P10 alignment — **2026-09-29**: [implementation and verification](../reviews/p10-rich-diffs-lfs-signing.md)
maps `P0-026:F1`, `P2-003:F1`, and `P2-011-initialize-download-subcase:F1–F4` to binary/rich image
viewers and exact historical payload retrieval. Original JSON, screens 0156/0455–0458/0518–0525 and
linked Git/hash records were inspected (Windows 2.22.0.0, 2026-09-19; high confidence within each
trial). Both selected before/after manifests retain all 13 command hashes. Before/after Linux captures
prompted removal of the duplicate LFS filename header and restoration of the framed extension card,
badge/state caption and inline size dropdown. Bottom image mode controls and old/new framing remain.

The public [Windows 1.48 Lock/Unlock screenshot](https://fork.dev/blog/posts/forkwin-1.48/), dated
2020-05-05 and checked 2026-09-29, anchors LFS file-menu access. Management/review dialogs, verified
ownership, no force unlock, and root tracking edits are independent Linux policies. The existing
public image library was refreshed (226 cached images); no new screenshot or private asset was added.
[Mac release notes](https://git-fork.com/releasenotes), checked 2026-09-29, establish richer image
format availability separately from the Windows captures. Restricted SVG, GIF first-frame, zoom/pan,
cached LFS comparisons and decoded 8-bit Pixel semantics retain explicit parity limits. Signing remains
public-only; the compact retained composer/tag forms do not prove exact Fork settings/pinentry behavior.
Native platform/graphical pinentry and provider matrices remain P14; case-level unknowns are not promoted.

P09 test follow-up — **2026-09-29**: [the stability correction](../reviews/p09-test-stability.md)
keeps P2-017:F1's scrolling/selection distinction through unchanged repository refreshes. Runtime
evidence identified replacement of retained pages and an unintended second selection reveal.
Both expanded and collapsed/zoomed tests retain their original pixel tolerance and Git invariants.
Displayed-patch copying during refresh and waiting for a terminal merge job are independently specified
and verified with controlled Git gates; P2-005 export and P1-006 No-FF evidence remains unchanged.
No screenshot layout, private assets, capture status or platform-parity claim is altered.

P09 alignment — **2026-09-29**: [the phase handoff](../reviews/p09-topology.md) supersedes the earlier
bounded worktree/submodule/Git-flow implementation limits within P09. The original P2-001 create/remove
F1–F3 and open F1 cases, P2-002 view F1, dirty-watcher F1–F4 and missing-update F1–F3 cases were read
with their PNGs and Git evidence (Windows 2.22.0.0, 2026-09-19–20; high confidence for sampled states).
Linux comparison covers the 590px worktree form, directory-based linked identity and parent grouping,
current/occupied action availability, compact old/new revision metadata and child graph, dirty count,
and child tabs. Local successful init, nested mutation, missing-object recovery, cancellation/restart,
and ignored/dirty removal are independently verified behavior, not additional Fork observations.

The restored public [Windows 1.17 post](https://fork.dev/blog/posts/forkwin-1.17/) (2018-06-11;
accessed 2026-09-29) supplies initialization fields, Version Tag Prefix and context entry points.
Its historical light Windows layout informs the compact Git-flow form; current exact defaults remain
unknown. The existing image metadata now states the post's version and git-flow topic. Native Git
semantics and source URLs/dates/confidence are recorded in the [public research](fork-public-surface.md).
The phase fixes feature finish touching production and adds saved finish progress/Continue/Stop;
these and the toolbar shortcut, force/lock/recursive reviews, localized dates and bounded graph are
explicit adaptations. Light/dark/small-window and full-restart captures are listed in the handoff.
The private bundle, capture statuses and unobserved-case qualifications are unchanged. No frame/window
manager behavior or F38 Lean Branching implementation is changed by P09.

P08 Bisect follow-up — **2026-09-26**: [the correction record](../reviews/p08-bisect-refresh.md)
maps the existing `P2-006:F1`/skip-subcase F1–F3 manual workflow to stable control availability during
background reads. A real unchanged-snapshot refresh was disabling controls and discarding a click.
Held-read pointer tests and independent Git assertions verify the correction and retained stale-state
refusal. Windows 2.22.0.0 capture confidence stays high for the observed workflow; the new timing tests
are independent Linux verification. No visual assets, layout, captures or native-platform claims change.

P03 viewport verification follow-up — **2026-09-26**: [runtime evidence](../reviews/p03-viewport.md)
shows the inherited 914-pixel failure measured an offscreen row before Playwright scrolled the paging
button into view. The application correctly preserved the row visible when paging began. Tests now
synchronize selection reveal, require a visible anchor and exercise repeated/virtualized/collapsed
paging at normal and 125% Electron zoom. `P2-017:F1`'s Windows 2.22.0.0 scrolling/selection evidence
(2026-09-19, high confidence) is unchanged; neither layout nor native DPI/Fork coverage is promoted.

P08 implementation checkpoint — **2026-09-26**: the
[phase handoff](../reviews/p08-investigation.md) supersedes the dated F20/F21/F26/F36 implementation
limits within Linux P08. `P1-030-file-history-subcase:F1`, `P1-030-rename-follow-subcase:F1–F3`,
`P1-031:F1` and `P1-033-blame-history-navigation-subcase:F1–F4` anchor compact History revision cards,
the full-width timeline, aligned Blame groups, revision/Back/Forward state and original-file commit
links. Original screens 0415–0417 and 0426–0430 were compared with light/dark/760×600 application
captures. Blame now includes the selected revision's added/deleted lines. Icons and styling remain
independently authored; the ordinal, keyboard-accessible timeline is a deliberate adaptation.

`P1-029:F1` search fields/scopes/highlights and `P1-028:F1` reflog graph/Exit remain. Read cancellation,
explicit named branch/tag recovery and unavailable expired-object handling are independently verified.
`P2-005-mixed-patch-preflight-subcase:F1–F4` and export/import F1 still define applicability/Cancel and
staged mixed-patch semantics; the mailbox summary and parent selector extend the same compact forms.
`P2-006:F1`/skip-subcase F1–F3 retain top-banner manual Bisect with independently verified outcomes.
Original case JSON and linked Git records were inspected, including continuous15/16 verification.

Public-only directory/code-history/Save As routes use the
[Windows release notes](https://fork.dev/releasenoteswin), checked 2026-09-26 (1.52, 2.14 and 1.81),
plus [Git log](https://git-scm.com/docs/git-log), [blame](https://git-scm.com/docs/git-blame) and
[apply](https://git-scm.com/docs/git-apply). Confidence is high for those documented capabilities and
separately tested project semantics. Mailboxes stage their net change without commits; conflicts in a
mailbox require separate application. Traversal/absolute/symlink/submodule patch refusals, raw-file
versus UTF-8 clipboard limits, resource bounds and native platform unknowns are documented adaptations.
No original evidence, private images, capture statuses or case-level unknowns were changed.

P07 implementation checkpoint — **2026-09-26**: the
[phase handoff](../reviews/p07-interactive-rebase.md) supersedes the initial bounded F18 implementation
limits. `P1-023-dialog-subcase:F1`, `P1-023-plan-execution-subcase:F1–F3` and
`P1-023-edit-amend-continue-subcase:F1–F3` establish the compact newest-first editor, lower revision
inspection, action keys, inline message confirmation, combined messages and Edit/amend/continue.
Original Windows 2.22.0.0 screenshots `screen-0359`, `screen-0367`, `screen-0352` and `screen-0355`
were compared with the old implementation and the new light/dark/small-window captures. Git fixtures
verify final trees, parents, messages, authors, dependent refs and restart/cancel/Abort recovery.

The visible dependent/backup checkboxes were unchecked in the captured execution. Their implemented
effects and fixed-topology merge policy are **independent Linux decisions**, supported by the
[Git rebase 2.43.0 manual](https://git-scm.com/docs/git-rebase/2.43.0), checked 2026-09-26. The public
reference index and [2018-11-10 Fork post](https://fork.dev/blog/posts/forkwin-1.23/) were also checked.
No private images or assets were modified, copied or committed. Confidence is high for the mapped
captured states and separately tested Linux outcomes. Capture coverage/unknowns stay unchanged;
Electron's tested 125% zoom is not proof of native Fork DPI behavior. The handoff records deliberate
modal/recovery/merge restrictions and the separate P14 platform limits.

This audit makes the supplied Windows capture catalogue the primary behavioral and visual reference
for the existing Linux application. It refines the [feature surface](fork-public-surface.md) and
[implementation plan](../implementation-plan.md); it does not implement or complete a product phase.

Subsequent implementation: the user requested a single F01–F16 correction pass. Its
[implementation/verification record](../reviews/f01-f16-catalogue-corrections.md) now supersedes the
planned status and current-code descriptions in this historical audit for those completed corrections.
The original observations, topic coverage, unknowns and crosswalk remain unchanged.

P06 implementation (2026-09-24): the [merge/recovery handoff](../reviews/p06-merge-recovery.md)
closes the Linux phase requirements. The original P1-006 mode cases, P1-013–020 stash/conflict cases,
P1-021/P1-022 ordinary-rebase cases and P1-025–027 history-operation cases anchor the implementation.
Windows 2.22.0.0, 2026-09-19–20, 96 DPI; high confidence within each captured trial. The handoff lists
the exact PNG/Git paths and before/after Linux captures. Compact action forms, an operation banner above
the workspace, paired side cards, incoming-left/current-right sources, a 1020×720 preferred resolver,
source highlights, resolution count, editable result and later Commit/Continue follow those observations.
Unmerged files no longer appear in Staged before resolution.

The Linux helper remains an owned modal with independent assets and real editable markers. Multi-region
Both order, non-text/gitlink choices, explicit Skip, stash journals/Abort, hunk/line selection and
ignored/untracked reset protections are tested project specifications, not newly observed Fork behavior.
File-limited stashes now exclude unrelated staged entries through a temporary index; Stage new files
retains the captured two-parent/index-parent shape. Conflict resolution has an owned Activity lifetime
and is separate from history completion. External native sequencers survive restart; marker-free external
stash provenance stays generic. Public supplements are the official
[Windows 1.48 article](https://git-fork.com/blog/posts/forkwin-1.48/) (2020-05-05) and Git's
[stash](https://git-scm.com/docs/git-stash), [cherry-pick](https://git-scm.com/docs/git-cherry-pick),
[revert](https://git-scm.com/docs/git-revert) and [reset](https://git-scm.com/docs/git-reset) manuals,
accessed 2026-09-24; confidence is high for documented Git capabilities. The public image index was
restored, the private bundle is unchanged, and no reference asset is shipped. Full-suite P03/P12 baseline
failures and the Bisect retry outcome remain explicit in the handoff. P07/P14 scope is not promoted.

P05 implementation (2026-09-23): the [reference/network handoff](../reviews/p05-network.md) closes
the Linux phase requirements and acceptance, retaining broader provider/platform and public reference
organization limits. `P1-001-create-rename-delete-subcase:F1–F2`, `P1-004-create-delete-tag-subcase:F1–F2`,
`P1-004-empty-message-tag-subcase:F1–F3`, `P1-007:F1`, `P1-008-stale-fetch-subcase:F1–F4`,
`P1-009-pull-rebase-subcase:F1–F3`, `P1-010-upstream-subcase:F1–F2`,
`P1-011-delayed-local-cancel-subcase:F1–F5` and `P1-012-local-clone-subcase:F1–F3` anchor original
case/PNG/Git comparison. Windows 2.22.0.0, 2026-09-19–20, 96 DPI; high confidence for sampled states.
Compact 490/500/520/570/590/630/650 px form widths, icon column, field alignment, rename selection,
tracking checkbox, all-tag wording, remote deletion and green connection feedback now have Linux
before/after and light/dark/880×600 implementation captures. Safe checkout/Recovery semantics persist.

Explicit-ID force review, branch-folder suggestions, a separate multi-reference/stale review dialog,
optional push URL, FF-only/prune/tag Options, Signing disclosure and retained Recovery copies are
independent adaptations. The [Git push manual](https://git-scm.com/docs/git-push),
[credential manual](https://git-scm.com/docs/gitcredentials) and Fork
[Windows](https://git-fork.com/releasenoteswin)/[Mac](https://git-fork.com/releasenotes) release notes
were consulted on 2026-09-23 for public gaps (high confidence for documented capabilities).
The 226-image public cache was restored and browsed; no private bundle/image was changed or bundled.
Accepting-remote cancellation, authenticated loopback TLS/SSH and encrypted-key askpass/agent tests
establish this implementation separately. They do not resolve Fork's unobserved authenticated variants.

P04 implementation (2026-09-23): the [working-changes handoff](../reviews/p04-working-changes.md)
closes the Linux phase requirements and acceptance. `P0-014:F1–F2`, `P0-022:F1–F2`,
`P0-023-hunk-subcase:F1`, `P0-025-untracked-toggle-subcase:F1–F3`, `P0-026:F1`,
`P0-027-whitespace-context-wrap-subcase:F1`, `P0-028-scroll-persistence-subcase:F1–F4`,
`P0-030:F1`, `P0-031-submit-subcase:F1` and `P0-032-scroll-focus-staging-subcase:F1–F3`
anchor original case/PNG/Git inspection (Windows 2.22.0.0, 2026-09-19–20, 96 DPI; high confidence
for those states). Before/after light/dark and 880×600 Linux captures now show syntax colors, dual
line numbers, hover/focus line controls, one-line context steps, bounded panes and the compact composer.
Text dragging reaches the insertion-only index state and inverse. Tests also exposed and corrected
reverse replacement/new-file patch failures, accidental mode staging, staged-rename source targeting
and the ignored-visible/untracked-hidden combination; these are independent Git findings.

Public supplements: [Windows 1.38](https://fork.dev/blog/posts/forkwin-1.38/) (2019-08-27) and
[Windows 2.20 notes](https://fork.dev/releasenoteswin) (2026-06-05), accessed 2026-09-23, support
search/split and token-oriented highlighting descriptions. The independently authored lexical colorizer
does not claim Fork's grammar coverage or exact palette. Labelled diff controls, keyboard checkboxes,
280 px initial file column, bounded sizing, Signing/Generate Message in Commit options, and exact discard
previews/Recovery are deliberate adaptations. Untracked deletion, Combined List, restart anchors,
native platform and broader codec/signing/assistance variants stay unclaimed. The private bundle and
its case-level unknowns are unchanged; reference images remain outside application assets.

P03 implementation (2026-09-23): the [history handoff](../reviews/p03-history.md) closes the Linux
history/graph/revision phase. `P0-003-baseline-subcase:F1–F2`, `P0-006:F1`, `P0-007:F1–F3`,
`P1-029:F1` and `P2-017:F1` anchor the original case/PNG/Git comparisons (Windows 2.22.0.0,
2026-09-19–20, 96 DPI; high confidence for those states). Before/after light/dark/narrow Linux
captures verify the compact details, full-width separators, disclosures/Expand All, separate search
results and graph highlights, retained selection and current-branch distinction. Original image paths,
implementation/test mapping and performance budgets are in the handoff.

The [public graph article](https://fork.dev/blog/posts/collapsible-graph/) (2020-08-03, Mac/Windows),
[Windows 1.21 inline-change image/article](https://fork.dev/blog/posts/forkwin-1.21/) (2018-09-25),
and [Mac 2.9 recent-query notes](https://fork.dev/releasenotes) (2021-06-25) were revisited 2026-09-23
to supplement catalogue gaps. Public assets were already in the restored reference library; none was
added to the product. Selected-commit retention during collapse, session-only recent queries, SHA
prefix search, directory pagination and 300px inline diff viewports are explicit project choices.
No exact Fork font/color, graph-layout alternative, general Back/Forward or restart-query policy is
inferred. P03 browser scale gates now pass on 100k commits/1,003 refs; P08/P12/P14 extensions and
the existing Quick Launch chooser race remain separately recorded.

P02 implementation (2026-09-23): the [repository-session handoff](../reviews/p02-repository-sessions.md)
closes repository sessions/persistence/manager requirements for Linux. Its before/after comparison uses
`P0-004-close-restore-subcase:F1`, `P0-004-reorder-subcase:F1–F2`,
`P0-005-tab-sidebar-subcase:F1`, `P2-015-layout-selection-restart-subcase:F1–F4`,
`P2-016:F1` and `P1-012-local-clone-subcase:F1–F3`, with original screenshots/cases/Git evidence.
Confidence is high for those observed Windows 2.22.0.0 states; no watcher mechanism or latency is inferred.
P0-002's pristine-manager gap remains. Existing public images
[Summary](https://fork.dev/images/carousel/carousel_repomanagerWin1.jpg) and
[Statistics](https://fork.dev/images/carousel/carousel_repomanagerWin2.jpg) supplement its tree/title/path/
Open/metadata/branch/tag composition (Windows, light, version/date unstated, accessed 2026-09-23).
The [1.0.79 article](https://git-fork.com/blog/posts/fork-1.0.79/) (2019-06-12, Mac) documents source
hierarchy/rescan/default outcomes. Logical metadata folders/aliases, default-source context action,
scan jobs/limits, filesystem invalidation, missing/corrupt recovery and the single Workspace heading
are explicit project choices; Statistics retains its F35 inspector. Normal close/reopen now resets
selection to HEAD/Commit, while switching retains per-repository presentation and durable drafts.
Manager light/dark/880×600 captures are compared in the handoff; private evidence remains unchanged.
P12 named workspaces/multiple windows and P14 native-platform/scaling gates are not promoted.

P01 implementation (2026-09-22): the [infrastructure handoff](../reviews/p01-infrastructure.md) closes
the phase's Git discovery/capabilities, runner, operation registry, cancellation, common-directory queues,
trust policy and fixture requirements for the Linux baseline. Activity was compared before/after with
`P1-011:F1` (`screen-0291/0292`) and `P1-011-delayed-local-cancel-subcase:F1–F5`
(`screen-0288/0290`, original case and Git verification). High-confidence Windows 2.22.0.0 observations
support the two-pane composition, scopes, timestamps and command/output presentation. Independent Linux
adaptations retain truthful terminal states, keyboard navigation, bounded geometry and conflict recovery.
Repository trust prompts have no captured Fork equivalent. Native Windows/macOS and live provider
verification remain P14/P05 work; accepting-remote cancellation remains unknown. No private evidence was
modified or copied into the application. The handoff also records three unrelated Electron failures
reproduced against unchanged baseline `27e403c`.

Subsequent implementation: the bounded F17 text conflict slice is recorded in the
[conflict-helper handoff](../reviews/f17-conflict-helper.md). It maps P1-015–020 and P1-022 findings to
the current IPC, conflict service, Local Changes helper and disposable-repository tests. This updates
Git Workbench implementation coverage only; the catalogue's Fork capture status and case-level unknowns
remain unchanged.

Subsequent implementation: the bounded F18 interactive-rebase slice is recorded in the
[interactive-rebase handoff](../reviews/f18-interactive-rebase.md). It maps P1-023/P1-024 plan,
message and Edit/amend/continue findings to the typed plan IPC, controlled sequence-editor service,
history menu, plan dialog, Commit/Recovery state and disposable-repository/Electron tests. Merge
preservation, dependent-reference updates and captured option effects remain explicit limits; the
catalogue's Fork capture status and case-level unknowns remain unchanged.

Subsequent implementation: the bounded F19 history-operation slice is recorded in the
[history-operations handoff](../reviews/f19-history-operations.md), and the bounded F20 reflog/lost-commit
slice is recorded in the [reflog recovery handoff](../reviews/f20-reflog-recovery.md). F20 maps P1-028's
reflog mode, dimmed lost rows, Exit state, and Mixed Reset recovery to the typed history mode, bounded
Git service, existing operation/CAS reset path, and Electron verification. Reflog expiry and named
branch/tag recovery variants remain explicit limits; the catalogue's Fork capture status and case-level
unknowns remain unchanged.

Subsequent implementation: the bounded F21 file-history/Blame slice is recorded in the
[file-history and Blame handoff](../reviews/f21-file-history-blame.md). It maps P1-030's separate
timeline, revision cards and rename traversal, P1-031's blame groups and linked commit details, and
P1-033's Blame revision navigation to named committed-read IPC, separate owned inspector windows, and
disposable-repository/Electron verification. Directory/selected-code history, copies, restart persistence,
and general main-graph Back/Forward remain explicit limits; the catalogue's Fork capture status and
case-level unknowns remain unchanged.

Subsequent implementation: the bounded F22 worktree slice is recorded in the
[worktree handoff](../reviews/f22-worktrees.md). It maps `P2-001-create-remove-subcase:F1–F2` and
`P2-001-open-subcase:F1` to typed worktree topology reads, common-directory-serialized create/open/remove/
prune operations, occupied/current/dirty/locked guards, the Worktrees sidebar and linked tabs. Dirty and
locked presentation was not captured by Fork; the explicit force policy is a Linux-safe project adaptation.
Detached creation, lock/unlock, nested worktrees, and the broader P09 family remain explicit limits.

Subsequent implementation: the bounded F23 submodule slice is recorded in the
[submodule handoff](../reviews/f23-submodules.md). It maps `P2-002-clean-dirty-watcher-subcase:F1–F4`,
`P2-002-view-subcase:F1`, and `P2-002-missing-update-subcase:F1–F3` to typed recursive submodule reads,
parent HEAD/index/child revision comparison, dirty-child state, operation-backed lifecycle actions,
backend-resolved child tabs, and disposable/Electron verification. Successful local initialization is
an independent Linux result; Fork's captured local-transport failure remains unchanged. Nested mutation,
missing-object, interrupted-update/cancellation, conflict continuation, and broader tool/provider routes
remain explicit limits.

Subsequent implementation: the public-only F25 native Git-flow slice is recorded in the
[Git-flow handoff](../reviews/f25-git-flow.md). It maps the vendor's Git-flow feature-family claim and
the public feature/release/hotfix workflow specification to conventional `gitflow.*` config reads,
typed capability checks, ordinary-Git initialize/start/finish operations, annotated version tags, and
the Git-flow toolbar/menu/dialogs. Disposable Git and headless Electron tests complete one feature,
release, and hotfix lifecycle. Exact Fork defaults, private UI, remote publish/track/delete, topic rebase,
automatic stash/reapply, linked topic worktrees, and specialized conflict continuation remain public
gaps or deliberate bounded-slice limits; F38 Lean Branching remains separate from F25.

## Baseline, provenance and review limits

F33 implementation (2026-09-22): [external-tool handoff](../reviews/f33-external-tools.md) maps
`P2-009-custom-viewer-subcase:F1–F4` and `P2-009-configuration-subcase:F1` (Windows 2.22.0.0,
2026-09-19, high confidence within the trial) to named tool configuration/Browse/removal and exact
historical blob handoff. Original cases, Git manifests/comparison and screens 0507/0509/0511/0512/0514
were compared with independent Linux light/dark/narrow captures before and after implementation.
Grouped lists and Name/Path/Arguments follow the evidence; JSON argv, explicit Save/launch review,
temporary merge drafts and the dedicated File → External Tools entry are independent adaptations.
[JuxtaCode](https://juxtacode.app/integrations/fork/) and
[xdg-terminal-exec](https://github.com/Vladimir-csp/xdg-terminal-exec), accessed 2026-09-22, supplement
macOS argument conventions and Linux desktop selection respectively; neither proves Windows merge
outcomes. Binary/missing-stage conflicts, arbitrary daemon lifetimes, Ctrl+D/default selection and
the native platform/tool matrix remain open. The private bundle is unchanged; full F34 Preferences
and P12 retention/workspace acceptance remain partial.

F31 implementation (2026-09-22): [Quick Launch handoff](../reviews/f31-quick-launch.md)
maps `P1-032:F1` (Windows 2.22.0.0, 2026-09-19, high-confidence captured UI) to grouped
commands/recent repositories, branch/tag selection, existing Rebase review and outside-click
dismissal. The public [2019-10-23 Quick Launch article](https://fork.dev/blog/posts/quick-launch/)
(retrieved 2026-09-22) supports Ctrl/Cmd+P, branch checkout and fuzzy file-history lookup.
Linux light/dark screenshots were compared with the original four case images. Accessible
HTML dialog, back/close buttons, shortcut/disabled hints, bounded HEAD-file enumeration and
the Unicode substring/subsequence ranking are independent adaptations. Exact Fork ranking,
empty-result behavior and other command outcomes remain catalogue unknowns; custom commands
remain F33. The private bundle is unchanged.

- Source: the user's private [bundle](fork-reference-new/START_HERE.md), especially the
  [implementation handoff](fork-reference-new/reference/catalogue/START_HERE.md),
  [design guide](fork-reference-new/reference/catalogue/DESIGN_GUIDE.md), original cases and linked PNG,
  public UI Automation (UIA), and ordinary Git snapshots.
- Baseline: Fork **Windows 2.22.0.0**, Windows 11 build 26200, captures on **2026-09-19–20**, predominantly
  **96 DPI**; catalogue prepared **2026-09-20**. Existing configured profiles were used. Current settings
  are not proven factory defaults, and Windows observations do not establish macOS or Linux behavior.
- Coverage: **82 topics, 147 cases, 275 findings, 541 unique case-linked screenshots**; **70 observed,
  11 partial, one blocked** topics. “Observed” means bounded research coverage, not complete feature
  behavior or Git Workbench implementation.
- Integrity rechecked on **2026-09-20**: all **7,295** entries in
  [BUNDLE_MANIFEST.json](fork-reference-new/BUNDLE_MANIFEST.json) matched SHA-256 and byte size
  (**212,007,834 bytes**). The catalogue's earlier seal counts **7,106** evidence files; that is a
  different inventory from the portable bundle manifest, which also includes the handoff/catalogue.
  Hash agreement verifies the supplied bundle's integrity, not independent reproduction of every trial.
- Review: all topic summaries, recorded findings and case unknowns; representative original screenshots
  at full resolution for shell, tabs, Appearance, Local Changes, menus, tags, resolver, rebase, diff popup,
  search, file history and images; selected original case/Git records; and relevant current source/tests.
  This is not an exhaustive visual inspection of all 541 images or a fresh run of Fork or Git Workbench.
- Keep the bundle unchanged and private/local. Its scripts, Windows paths, fixture recipes, process
  identifiers and input coordinates are historical capture material. Author implementation fixtures
  independently in TypeScript; do not replay the Windows harness, ship screenshots, or extract artwork.

For a claim, prefer the original case and its matching evidence over derived catalogue summaries.
Later successful subcases can resolve an early capture failure; they do not prove every variant.
Use **B-UI** for directly captured presentation and **B-Git** for a result supported by recorded repository
state. Retain **D/O** for public documentation/images and **I/U** for project decisions/unknowns.
A visible menu option establishes an entry point, not its successful effect. Preserve source conflicts.

## Corrections to existing assumptions

The finding IDs below identify the exact trial; linked dossiers expose original records and artifacts.
All changes in the last column are planned unless explicitly identified as existing behavior.

| Concern                   | Captured evidence                                                                                                                                                                                                                                                                                                                        | Current implementation or old assumption                                                                                                                                 | Required decision / owner                                                                                                                                                                                                                                 |
| ------------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Repository navigation     | [P0-005](fork-reference-new/reference/catalogue/features/P0-005.md), `P0-005-tab-sidebar-subcase:F1`, `P0-005-shell-search-subcase:F1–F2`: optional Work-grouped repository list coexists with horizontal tabs. Appearance's Horizontal/Vertical labels belong to **Commit List Layout**.                                                | `App.tsx` renders mutually exclusive tab orientations; `RepositoryTabs.tsx` and the tab store encode that choice.                                                        | C01: additive repository list with shared selection/order; separate commit-layout preference. The alternate commit-layout outcome is still untested. Migrate existing settings without losing tabs; exclusive tabs, if retained, are a project extension. |
| Shortcuts and focus       | [P0-012](fork-reference-new/reference/catalogue/features/P0-012.md), `P0-012:F1`: Ctrl+0 HEAD, Ctrl+1 Local Changes, Ctrl+2 graph, Ctrl+Shift+D details. [P0-010](fork-reference-new/reference/catalogue/features/P0-010.md) displays Ctrl+Shift+G for New Tag; the later tag case uses that route.                                      | `App.tsx` uses Mod+1–9 for tabs and Mod+0 for zoom reset; New Tag has no binding.                                                                                        | C01: one command/shortcut map with tested precedence and Linux bindings. Preserve keyboard escape from the diff; the captured Tab trap is not an accessibility requirement.                                                                               |
| Local Changes state       | [P0-015](fork-reference-new/reference/catalogue/features/P0-015.md) and [P0-016](fork-reference-new/reference/catalogue/features/P0-016.md) distinguish unstaged/staged selection; [P0-025](fork-reference-new/reference/catalogue/features/P0-025.md) changes the visible count and header when hiding untracked/showing ignored files. | Separate lists and visibility controls exist. Full captured selection/count transition coverage is not recorded.                                                         | C02: verify selected side, count definition, empty states, active/inactive selection and action availability together. Do not replace status truth with the filtered visible count.                                                                       |
| Diff controls and popup   | [P0-027](fork-reference-new/reference/catalogue/features/P0-027.md): context 3→4→3, entire file, whitespace, wrap disabled in split; popup Down changes underlying file and Space closes. [P2-004](fork-reference-new/reference/catalogue/features/P2-004.md): explicit Load Diff.                                                       | `DiffViewer.tsx` has unified/split/search/whitespace; oversized results are messages. It has no equivalent context/full-file/wrap/popup/load workflow.                   | C02: add explicit bounded capabilities where needed and reusable diff presentation; popup layout can differ from main diff. Do not infer a universal large-file threshold from 60,000 lines.                                                              |
| Partial staging           | [P0-022](fork-reference-new/reference/catalogue/features/P0-022.md), `P0-022:F1`: staging only an addition leaves both old and new lines in the index. [P0-032](fork-reference-new/reference/catalogue/features/P0-032.md): hunk Stage preserves viewport and moves focus to the file row.                                               | Backend line selection and a repeated-selection regression already exist in `staging-service.ts` / `staging-service.test.ts`. Exact focus/viewport parity is unverified. | C02: keep the backend model; assert the intermediate index blob and inverse, plus UI selection/focus/scroll transitions. This is not evidence to rewrite working staging wholesale.                                                                       |
| Amend                     | [P0-031](fork-reference-new/reference/catalogue/features/P0-031.md): preview/cancel leaves Git unchanged; message-only merge amend preserves both parents and tree.                                                                                                                                                                      | Read-only amend preview is implemented.                                                                                                                                  | C02: map existing tests to the captured cases and add only missing behavior; retain hook/stale-state safeguards.                                                                                                                                          |
| Tags                      | [P1-004](fork-reference-new/reference/catalogue/features/P1-004.md), `P1-004-empty-message-tag-subcase:F3`: blank Message creates an annotated tag object.                                                                                                                                                                               | `contracts.ts` explicitly defines blank as lightweight; `reference-service.ts` and `ReferenceDialogs.tsx` implement it.                                                  | C03: correct blank-message creation across contract, backend, UI and tests. Existing lightweight tags remain readable; any explicit lightweight creation is a labeled extension, not an inferred Fork route.                                              |
| Checkout                  | [P1-002](fork-reference-new/reference/catalogue/features/P1-002.md): clean checkout has no intervening dialog. [P1-003](fork-reference-new/reference/catalogue/features/P1-003.md): dirty choice, refusal, reapply conflict/success and tracked discard.                                                                                 | The stabilization supplies explicit policies and recovery copies, including broader untracked scope.                                                                     | C03: reconcile trigger/selected-state behavior; retain exact scope preview and recovery as deliberate product protections. Captured initial choices vary; untracked/staged discard and index-restoration parity are unknown.                              |
| Merge                     | [P1-006](fork-reference-new/reference/catalogue/features/P1-006.md): FF, No-FF, Squash, Don't Commit; selected mode retained across sampled repositories.                                                                                                                                                                                | `MergeRebaseDialog.tsx` offers source/destination/autostash, without the four merge modes.                                                                               | C04: backend-owned merge-mode enum, preflight and separate ancestry/index/pending/message/finish tests. Do not conflate squash with a completed merge commit.                                                                                             |
| Stash new files           | [P1-013](fork-reference-new/reference/catalogue/features/P1-013.md), `P1-013-stage-new-files-subcase:F1`: initially unchecked **Stage new files** produces a two-parent stash with the new file in its index parent; ignored file stays out.                                                                                             | `StashDialogs.tsx` starts include-untracked checked; `repository-service.ts` constructs `stash push --include-untracked`.                                                | C03: align the option's meaning and resulting stash state, or explicitly retain a distinct include-untracked extension. Test preexisting index state; its restoration is not established by this Fork trial.                                              |
| Conflict helper           | [P1-016–019](fork-reference-new/reference/catalogue/features/P1-017.md): side cards, two source panes above an editable result, 0/1→1/1, disabled→enabled Resolve, stage then complete.                                                                                                                                                  | Recovery supports external editing and continuation; no full helper. Original plan could be read as requiring three visible source panes plus result.                    | C04: keep base/ours/theirs as backend data; target two visible inputs plus result, with operation-specific labels and separate Resolve/Continue transitions.                                                                                              |
| Interactive rebase        | [P1-023](fork-reference-new/reference/catalogue/features/P1-023.md): newest-first plan, connectors/drop styling, combined messages; Edit pauses detached and automatically enters Amend before Continue.                                                                                                                                 | P07 only had broad action coverage.                                                                                                                                      | C04/P07: specify plan order, message composition, pause/edit/amend/continue and exact final graph. Backup/dependent-branch checkboxes were visible but not exercised.                                                                                     |
| Activity and cancellation | [P1-011](fork-reference-new/reference/catalogue/features/P1-011.md) reports canceled while still canceling; [P1-022](fork-reference-new/reference/catalogue/features/P1-022.md) reports succeeded alongside a Git conflict.                                                                                                              | Queryable jobs and process-group cancellation are already project behavior.                                                                                              | C03/C04: represent requested cancellation, terminal process outcome and unfinished Git operation separately. Do not reproduce misleading success labels or infer accepting-remote cancellation from a rejecting hook.                                     |
| Search and navigation     | [P1-029](fork-reference-new/reference/catalogue/features/P1-029.md): separate results and graph match highlights; Message/Author/Path/Diff Content with Repository/Current Branch scope. [P1-033](fork-reference-new/reference/catalogue/features/P1-033.md): Back/Forward is verified in Blame only.                                    | Message sidebar search exists; remaining scopes and inspector windows are absent. General graph history was unresolved.                                                  | C05: implement explicit query scope, graph highlighting, rename-aware History/Blame and bounded inspector navigation. Hash search/general graph history remain independent extensions unless separately sourced.                                          |
| Patch import              | [P2-005](fork-reference-new/reference/catalogue/features/P2-005.md): location/applicability dialog, no content preview in this route; mixed patch applies exactly to index and worktree, Cancel changes nothing.                                                                                                                         | P08's “preview” could imply an observed patch-content browser.                                                                                                           | C05: require applicability preflight and exact apply/Cancel/error behavior. Any content preview is an enhancement.                                                                                                                                        |
| Restart                   | [P2-015](fork-reference-new/reference/catalogue/features/P2-015.md): tabs/order/active repo/window/sidebar persist; selected commit/detail view/horizontal divider reset in the measured trial.                                                                                                                                          | Plan promises general pane/tab restoration; profile-local pane persistence already exists.                                                                               | C01: adopt an explicit per-state policy; durable drafts/recovery remain project requirements. Preserve useful pane persistence as a documented deviation, not a Fork claim.                                                                               |
| Missing surface family    | [P0-008](fork-reference-new/reference/catalogue/features/P0-008.md), `P0-008-toolbar-dropdown-subcase:F1`: Lean Branching Start/Sync/Finish entry points.                                                                                                                                                                                | No dedicated feature family; Git-flow alone is not equivalent.                                                                                                           | Add F38, with P06/P12 ownership. Visible inventory is captured; outcomes require further evidence or an explicitly independent specification before parity claims.                                                                                        |

## Design methodology inferred from the captures

These are **I** implementation principles derived from **B-UI** states, not claims about Fork's private
design process, internal widgets or architecture.

1. **Keep repository context stable.** Title/menu row, compact icon-over-label toolbar, central
   repository/branch/activity region and horizontal tabs form the shell. The optional repository list
   sits outside the repository navigation tree. Local Changes and All Commits replace the content region
   while retaining navigation. Use [P0-003](fork-reference-new/reference/catalogue/features/P0-003.md),
   [P0-005](fork-reference-new/reference/catalogue/features/P0-005.md) and
   [P0-014](fork-reference-new/reference/catalogue/features/P0-014.md) as distinct states.
2. **Make selection determine the next action.** List side, selected hunk/lines, current branch, root
   commit and unfinished operation determine labels and availability. Active blue selection, inactive
   gray selection, hover, text selection and validation states require separate comparisons. Share
   command availability across menus, toolbar, shortcuts and Quick Launch; test the repository outcome.
3. **Use compact action dialogs and larger inspection windows.** Observed action forms use a heading,
   short explanation, target summary, aligned fields/options, inline feedback and affirmative/Cancel
   actions. Tag is 590×315; Merge 560×225; Checkout 500×219 in sampled 96-DPI trials. Resolver, interactive
   rebase and History/Blame use approximately 1020×720 workspaces; diff popup has its own large viewport.
   These are comparative measurements, not fixed CSS sizes or responsive rules.
4. **Keep controls close to their content.** Thin file/diff toolbars, inline hunk/line actions, paired
   source/result cards and a composer beneath the diff avoid separating the action from its target.
   Reuse diff and commit-detail presentation across history, changes, popup, file history and rebase,
   while giving each view its own selection and layout state.
5. **Model workflow transitions explicitly.** Preview, disabled action, validation, running, cancellation
   requested, failure, conflict, staged resolution and final completion are different states. A Resolve
   action changes index/worktree; a subsequent Commit/Continue changes history. Captured Activity labels
   are not authoritative proof of either.
6. **Treat persistence as a state table.** In-session file/view/repository/layout switching retains the
   sampled diff location; restart is a separate contract. Theme, pane position, selected file, focused
   control, selected commit, draft and pending Git operation should not share one blanket retention rule.
7. **Extract proportions and states before tokens.** The catalogue has 14 structured measurements plus
   prose/UIA dimensions. A 40px toolbar and 23px menu rows are sampled 96-DPI measurements. Exact font
   family, palette, graph columns and fractional-scale behavior remain incomplete. Use independently
   authored tokens and icons, and compare matching theme, viewport and focus. Never derive a global
   minimum from the smallest tested window or treat invisible Windows frame margins as client pixels.

## Deliberate Linux/product adaptations

- Preserve isolated Electron/preload/main boundaries, validated capabilities and repository ownership.
  A separate inspector requires a bounded owner/target identity and exact teardown, not a generic window
  or command executor. Repository text stays inert; image/LFS work needs a safe asset path.
- Keep recovery copies, stale-state checks, explicit destructive scope and lease-checked force push.
  Their safety policy is independently specified even where Fork's captured route uses fewer prompts.
- Keep rebase Skip as an explicit Git Workbench recovery capability if useful; it is not verified Fork UI.
  Do not mislabel a conflict as success, a pending cancellation as terminated, or a bisect result as failure.
- Make small windows and keyboard focus usable. Do not reproduce severe clipping or the captured diff
  focus trap. Windows frame behavior, executable paths, shell defaults and protocol restrictions are
  not Linux requirements. Native Wayland frame verification remains separate from headless UI checks.
- Preserve useful current pane persistence and durable drafts/recovery. Match the captured restart
  selection of HEAD/Commit unless a documented project preference says otherwise; never discard a draft
  merely to match a clean capture. Defaults not established by the bundle must be labeled project defaults.
- Retain public-only targets: manager automation, graph-collapse details, Git-flow, signing, hosted
  accounts/PRs/notifications, LFS locks/authenticated transfers, richer custom commands and AI adapters.
  They remain planned and individually sourced; the catalogue neither proves nor removes them.

## Settings scope clarification — 2026-09-22

F34/P12 explicitly requires **global application settings** and **repository settings**. Their bounded
implementation is recorded below; the full field inventory remains partial. P0-013 covers the captured global Preferences inventory;
it must not be treated as evidence for a repository settings dialog or completion of either surface.

Evidence: `P0-013-general-git-subcase:F1–F4` (Windows 2.22.0.0, 2026-09-19; high confidence for the
visible tabs/global-user fields and no-edit Git invariance). The
[Windows 1.30 release notes](https://git-fork.com/releasenoteswin) (2019-03-22) establish Repository
Settings; [Mac 1.0.75 notes](https://git-fork.com/releasenotes) (2019-03-14) establish repository
bugtracker configuration. Public sources checked 2026-09-22; high confidence for those bounded claims,
not the Windows 2.22 repository field inventory. No new catalogue capture topic is invented.

The [surface record](fork-public-surface.md#application-and-repository-settings) retains unknowns.
The [P12 settings deliverables](../implementation-plan.md#f34-application-settings-and-repository-settings)
specify Linux scope/inheritance, persistence, validation, configuration isolation and worktree tests
as independent requirements. Save/cancel behavior, exact repository fields and pristine defaults need
further evidence or an explicit product decision. No entire phase or feature family is marked complete.

### F34 implementation checkpoint — 2026-09-22

The original `P0-013-general-git-subcase:F1–F4` case, General/Git screenshots and batch02 Git invariance
record guided compact labelled Preferences pages. Compared before/after with the independently generated
light/dark/narrow screenshots. Global/local identity and value origins, atomic Save/Cancel, linked-worktree
scope, diff/commit presentation, automatic fetch and next-startup Git selection now work. Existing tools,
accounts and command managers are linked; Repository Settings has explicit identity inheritance and one
issue-link rule. Evidence confidence stays high only for the captured inventory/no-edit trial; save scope,
literal-prefix issue rules and executable restart semantics are independent product decisions.

Public gap review restored the existing reference cache without changing the private bundle. Windows
[1.38 issue hyperlinks](https://fork.dev/blog/posts/forkwin-1.38/) (2019-08-27) and Mac
[1.0.79 issue settings](https://fork.dev/blog/posts/fork-1.0.79/) (2019-06-12) were visually compared.
The public Mac regex/multiple/shared-rule surface is broader than our single prefix/HTTPS implementation;
neither it nor its file format is claimed as Windows 2.22 parity. Sources reviewed 2026-09-22.

The [F34 handoff](../reviews/f34-settings.md) records actual tests and remaining criteria. Four headless
Electron workflows pass, including startup isolation and catalogue foundation/changes regressions.
Full Updates/syntax/avatar/shortcut inventory, workspaces, retention/display/leak matrix and native Wayland
frame checks remain open. No capture-coverage status changes and no full F34/P12 completion is asserted.

## Complete topic-to-implementation crosswalk

Capture IDs `P0-…/P1-…/P2-…` are **research topics**, distinct from project phases `P00–P14`.
`F01–F38` are feature families; `C01–C06` are the plan's correction sequence within those phases.
The Capture column below is copied from the catalogue and is never project completion status.
Existing implemented slices remain partial; new corrections require their own verification record.

| Topic                                                               | Capture  | Feature family | Phase / correction  | Reconciliation requirement                                                                                                                                                                                                         |
| ------------------------------------------------------------------- | -------- | -------------- | ------------------- | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| [P0-001](fork-reference-new/reference/catalogue/features/P0-001.md) | partial  | F34            | P12 / C01           | Version baseline only; first launch and installation provenance remain unknown.                                                                                                                                                    |
| [P0-002](fork-reference-new/reference/catalogue/features/P0-002.md) | partial  | F01, F02       | P02 / C01           | Opening is captured; pristine empty-manager behavior remains a separate requirement.                                                                                                                                               |
| [P0-003](fork-reference-new/reference/catalogue/features/P0-003.md) | partial  | F04, F07, F34  | P03 / C01           | Match shell composition and measured viewport; do not invent exact graph columns.                                                                                                                                                  |
| [P0-004](fork-reference-new/reference/catalogue/features/P0-004.md) | observed | F03            | P02 / C01           | Open/switch/close/reopen and actual reorder; restored tab selects HEAD in the trial.                                                                                                                                               |
| [P0-005](fork-reference-new/reference/catalogue/features/P0-005.md) | partial  | F03, F34       | P02, P12 / C01      | Additive repository list; distinguish Commit List Layout from repository navigation.                                                                                                                                               |
| [P0-006](fork-reference-new/reference/catalogue/features/P0-006.md) | observed | F12, F34       | P03 / C01           | Slash hierarchy and selection navigate without checkout.                                                                                                                                                                           |
| [P0-007](fork-reference-new/reference/catalogue/features/P0-007.md) | observed | F07            | P03 / C01           | Parent links, selected revision and Changed Files; second-parent variants still need tests.                                                                                                                                        |
| [P0-008](fork-reference-new/reference/catalogue/features/P0-008.md) | partial  | F34, F38       | P12 / C01           | State-specific menu inventory, workspace and Lean Branching entries; effects partly unknown.                                                                                                                                       |
| [P0-009](fork-reference-new/reference/catalogue/features/P0-009.md) | observed | F13, F14, F34  | P12 / C01           | Hover and tooltip states; quick-operation modifier effects are not exercised.                                                                                                                                                      |
| [P0-010](fork-reference-new/reference/catalogue/features/P0-010.md) | partial  | F12, F18, F34  | P03, P12 / C01      | Root/current/noncurrent/file/tab menus and disabled states; no universal enablement rule.                                                                                                                                          |
| [P0-011](fork-reference-new/reference/catalogue/features/P0-011.md) | observed | F34            | P03, P12 / C01      | Splitter constraints and content scrolling; bounds are specific to the capture.                                                                                                                                                    |
| [P0-012](fork-reference-new/reference/catalogue/features/P0-012.md) | partial  | F34            | P12 / C01           | Resolve view/tab/zoom shortcut collisions; accessible focus with documented deviations.                                                                                                                                            |
| [P0-013](fork-reference-new/reference/catalogue/features/P0-013.md) | partial  | F33, F34       | P12 / C01           | Preference inventory and current settings; no pristine-default claim.                                                                                                                                                              |
| [P0-014](fork-reference-new/reference/catalogue/features/P0-014.md) | observed | F08            | P04 / C02           | Navigation plus stacked file lists, diff and composer.                                                                                                                                                                             |
| [P0-015](fork-reference-new/reference/catalogue/features/P0-015.md) | observed | F08, F09       | P04 / C02           | Unstaged selection controls diff and Stage/Unstage availability.                                                                                                                                                                   |
| [P0-016](fork-reference-new/reference/catalogue/features/P0-016.md) | observed | F08, F09       | P04 / C02           | Staged selection controls diff and Stage/Unstage availability.                                                                                                                                                                     |
| [P0-017](fork-reference-new/reference/catalogue/features/P0-017.md) | observed | F08, F10       | P04 / C02           | One partially staged path appears in both lists with separate diffs.                                                                                                                                                               |
| [P0-018](fork-reference-new/reference/catalogue/features/P0-018.md) | observed | F10            | P04 / C02           | Whole-file Stage changes only chosen index entry and advances file selection.                                                                                                                                                      |
| [P0-019](fork-reference-new/reference/catalogue/features/P0-019.md) | observed | F10            | P04 / C02           | Whole-file Unstage preserves worktree and unrelated index entries.                                                                                                                                                                 |
| [P0-020](fork-reference-new/reference/catalogue/features/P0-020.md) | observed | F10            | P04 / C02           | Hunk Stage retains preexisting staged edits and other unstaged hunks.                                                                                                                                                              |
| [P0-021](fork-reference-new/reference/catalogue/features/P0-021.md) | observed | F10            | P04 / C02           | Inverse hunk Unstage restores prior index state.                                                                                                                                                                                   |
| [P0-022](fork-reference-new/reference/catalogue/features/P0-022.md) | observed | F10            | P04 / C02           | Insertion-only selection differs from a replacement; test index bytes and inverse.                                                                                                                                                 |
| [P0-023](fork-reference-new/reference/catalogue/features/P0-023.md) | observed | F10            | P04 / C02           | File/hunk discard confirmation, Cancel, retained unrelated edits and next selection.                                                                                                                                               |
| [P0-024](fork-reference-new/reference/catalogue/features/P0-024.md) | observed | F10            | P04 / C02           | Select-all file staging; subset selection remains a project test requirement.                                                                                                                                                      |
| [P0-025](fork-reference-new/reference/catalogue/features/P0-025.md) | observed | F08            | P04 / C02           | Visibility options change list, header annotation and visible count without Git mutation.                                                                                                                                          |
| [P0-026](fork-reference-new/reference/catalogue/features/P0-026.md) | observed | F09, F27       | P04, P10 / C02      | Rename-only blank diff, deletion and paired binary metadata cards.                                                                                                                                                                 |
| [P0-027](fork-reference-new/reference/catalogue/features/P0-027.md) | observed | F09            | P04 / C02           | Context, entire file, whitespace, wrap, split and selection-linked popup.                                                                                                                                                          |
| [P0-028](fork-reference-new/reference/catalogue/features/P0-028.md) | observed | F09, F34       | P04 / C02           | Fixed gutter, linked scrolling and bounded in-session position retention.                                                                                                                                                          |
| [P0-029](fork-reference-new/reference/catalogue/features/P0-029.md) | observed | F11            | P04 / C02           | Empty staging/message disables Commit; clean-state variants need local tests.                                                                                                                                                      |
| [P0-030](fork-reference-new/reference/catalogue/features/P0-030.md) | observed | F11            | P04 / C02           | Commit enablement, file count, clearing and exact remaining unstaged state.                                                                                                                                                        |
| [P0-031](fork-reference-new/reference/catalogue/features/P0-031.md) | observed | F11            | P04 / C02           | Amend preview/cancel is read-only; message-only merge amend preserves tree and parents.                                                                                                                                            |
| [P0-032](fork-reference-new/reference/catalogue/features/P0-032.md) | observed | F10, F34       | P04 / C02           | Partial-hunk action retains viewport, clears highlight and moves focus to file row.                                                                                                                                                |
| [P1-001](fork-reference-new/reference/catalogue/features/P1-001.md) | observed | F12            | P05 / C03           | Create/rename/delete forms and validation; sampled checkout option is unchecked.                                                                                                                                                   |
| [P1-002](fork-reference-new/reference/catalogue/features/P1-002.md) | observed | F12            | P05 / C03           | Clean branch checkout acts immediately; separate it from dirty-checkout preflight.                                                                                                                                                 |
| [P1-003](fork-reference-new/reference/catalogue/features/P1-003.md) | observed | F12, F16       | P05, P06 / C03      | Dirty refusal, reapply conflict/success and tracked discard; unknown untracked scope.                                                                                                                                              |
| [P1-004](fork-reference-new/reference/catalogue/features/P1-004.md) | partial  | F12            | P05 / C03           | Empty annotation still creates annotated tag; details/delete; lightweight route unknown.                                                                                                                                           |
| [P1-005](fork-reference-new/reference/catalogue/features/P1-005.md) | observed | F12            | P05 / C03           | Detached warning, graph emphasis and return to branch.                                                                                                                                                                             |
| [P1-006](fork-reference-new/reference/catalogue/features/P1-006.md) | observed | F16            | P06 / C04           | FF, No-FF, Squash and Don't Commit have different parent/index/pending outcomes.                                                                                                                                                   |
| [P1-007](fork-reference-new/reference/catalogue/features/P1-007.md) | observed | F13            | P05 / C03           | Edit Remote and Test Connection; add/rename/delete effects need independent tests.                                                                                                                                                 |
| [P1-008](fork-reference-new/reference/catalogue/features/P1-008.md) | observed | F13, F14       | P05 / C03           | Stale-ref fetch and badges; automatic-fetch interval remains public-only evidence.                                                                                                                                                 |
| [P1-009](fork-reference-new/reference/catalogue/features/P1-009.md) | observed | F13, F16       | P05, P06 / C03      | Merge/rebase Pull; dirty and conflict variants remain explicit test scope.                                                                                                                                                         |
| [P1-010](fork-reference-new/reference/catalogue/features/P1-010.md) | observed | F13            | P05 / C03           | Push/upstream setup/rejection; force option presence does not prove lease semantics.                                                                                                                                               |
| [P1-011](fork-reference-new/reference/catalogue/features/P1-011.md) | observed | F14            | P01, P05 / C03      | Cancel-requested versus terminal state; delayed rejecting receiver is a bounded trial.                                                                                                                                             |
| [P1-012](fork-reference-new/reference/catalogue/features/P1-012.md) | observed | F01, F13       | P02, P05 / C03      | Local Clone form, Test Connection, progress and opening; authentication unobserved.                                                                                                                                                |
| [P1-013](fork-reference-new/reference/catalogue/features/P1-013.md) | observed | F15            | P06 / C03           | Stage new files changes stash index-parent shape; audit current include-untracked policy.                                                                                                                                          |
| [P1-014](fork-reference-new/reference/catalogue/features/P1-014.md) | observed | F15            | P06 / C03           | Inspect/apply with optional deletion and confirmation; rename outcome unobserved.                                                                                                                                                  |
| [P1-015](fork-reference-new/reference/catalogue/features/P1-015.md) | observed | F15, F17       | P06 / C04           | Conflicted pop retains stash; side choice stages result without advancing HEAD.                                                                                                                                                    |
| [P1-016](fork-reference-new/reference/catalogue/features/P1-016.md) | observed | F17, F34       | P06 / C04           | Operation banner, file conflict cards and prepared message.                                                                                                                                                                        |
| [P1-017](fork-reference-new/reference/catalogue/features/P1-017.md) | observed | F17            | P06 / C04           | Two source panes over editable result, resolution count and disabled Resolve.                                                                                                                                                      |
| [P1-018](fork-reference-new/reference/catalogue/features/P1-018.md) | observed | F17            | P06 / C04           | Choose side enables Resolve; writing/staging clears unmerged entries.                                                                                                                                                              |
| [P1-019](fork-reference-new/reference/catalogue/features/P1-019.md) | observed | F16, F17       | P06 / C04           | Commit resolved merge with two expected parents and cleared banner.                                                                                                                                                                |
| [P1-020](fork-reference-new/reference/catalogue/features/P1-020.md) | observed | F16, F17       | P06 / C04           | Abort confirmation/Cancel and verified restoration; unrelated-edit variant remains.                                                                                                                                                |
| [P1-021](fork-reference-new/reference/catalogue/features/P1-021.md) | observed | F16            | P06 / C04           | Ordinary rebase target, resulting ancestry and content.                                                                                                                                                                            |
| [P1-022](fork-reference-new/reference/catalogue/features/P1-022.md) | partial  | F16, F17       | P06 / C04           | Continue/Abort and empty-result continuation; explicit GUI Skip remains unknown.                                                                                                                                                   |
| [P1-023](fork-reference-new/reference/catalogue/features/P1-023.md) | observed | F18            | P07 / C04           | Newest-first plan, actions, combined messages, Edit/amend/continue.                                                                                                                                                                |
| [P1-024](fork-reference-new/reference/catalogue/features/P1-024.md) | observed | F18            | P07 / C04           | Later plan-execution case resolves earlier input failure; verify rewritten messages/graph.                                                                                                                                         |
| [P1-025](fork-reference-new/reference/catalogue/features/P1-025.md) | observed | F19, F17       | P06 / C04           | Cherry-pick success/conflict/abort with author/message and parent checks; bounded implementation is traced in the [F19 handoff](../reviews/f19-history-operations.md).                                                             |
| [P1-026](fork-reference-new/reference/catalogue/features/P1-026.md) | observed | F19, F17       | P06 / C04           | Revert success/conflict/abort; use operation-specific side labels; bounded implementation is traced in the [F19 handoff](../reviews/f19-history-operations.md).                                                                    |
| [P1-027](fork-reference-new/reference/catalogue/features/P1-027.md) | observed | F19            | P06 / C04           | Soft/Mixed/Hard reset with exact HEAD/index/worktree assertions; retain project safeguards; bounded implementation is traced in the [F19 handoff](../reviews/f19-history-operations.md).                                           |
| [P1-028](fork-reference-new/reference/catalogue/features/P1-028.md) | observed | F20            | P08 / C05           | Lost-commit graph mode and recovery, including Exit.                                                                                                                                                                               |
| [P1-029](fork-reference-new/reference/catalogue/features/P1-029.md) | observed | F06            | P03, P08 / C05      | Search scopes, separate result list and graph highlights; other matching rules unknown.                                                                                                                                            |
| [P1-030](fork-reference-new/reference/catalogue/features/P1-030.md) | observed | F21            | P08 / C05           | Separate history timeline, revision cards and rename traversal.                                                                                                                                                                    |
| [P1-031](fork-reference-new/reference/catalogue/features/P1-031.md) | observed | F21            | P08 / C05           | Blame groups and separate historical commit details.                                                                                                                                                                               |
| [P1-032](fork-reference-new/reference/catalogue/features/P1-032.md) | observed | F31            | P12 / C05           | Quick Launch command to parameter chooser to existing action dialog.                                                                                                                                                               |
| [P1-033](fork-reference-new/reference/catalogue/features/P1-033.md) | partial  | F07, F21       | P03, P08 / C05      | Parent/HEAD navigation and Blame Back/Forward; no general graph history claim.                                                                                                                                                     |
| [P2-001](fork-reference-new/reference/catalogue/features/P2-001.md) | observed | F22            | P09 / C05           | Worktree create/open/remove, occupied/current action states and linked identity; P09 completion and independent lock/detached/removal policies are traced in the [P09 handoff](../reviews/p09-topology.md).                        |
| [P2-002](fork-reference-new/reference/catalogue/features/P2-002.md) | observed | F23            | P09 / C05           | Compact revision rows/child graph, dirty child and tab; captured Update failure remains scoped. Independently verified nested/missing/interrupted/conflict/removal workflows are in the [P09 handoff](../reviews/p09-topology.md). |
| [P2-003](fork-reference-new/reference/catalogue/features/P2-003.md) | observed | F27            | P10 / C05           | Side-by-side, swipe and onion skin; pixel comparison stays public-only.                                                                                                                                                            |
| [P2-004](fork-reference-new/reference/catalogue/features/P2-004.md) | observed | F09, F27       | P04 / C02           | Explicit Load Diff for large text; threshold and timing remain unknown.                                                                                                                                                            |
| [P2-005](fork-reference-new/reference/catalogue/features/P2-005.md) | observed | F15, F36       | P08 / C05           | Export and applicability preflight; Cancel and exact staged add/edit/rename result.                                                                                                                                                |
| [P2-006](fork-reference-new/reference/catalogue/features/P2-006.md) | observed | F26            | P08 / C05           | Bisect good/bad/skip/abort; report first-bad result as success despite captured error dialog.                                                                                                                                      |
| [P2-007](fork-reference-new/reference/catalogue/features/P2-007.md) | observed | F09, F34       | P04, P14 / C02, C06 | Unicode/CRLF/long-line presentation; platform limits and normalization stay explicit.                                                                                                                                              |
| [P2-008](fork-reference-new/reference/catalogue/features/P2-008.md) | observed | F32            | P12 / C05           | Contextual command editor and bounded output; variables/forms/errors need local tests.                                                                                                                                             |
| [P2-009](fork-reference-new/reference/catalogue/features/P2-009.md) | observed | F33            | P12 / C05           | External tool configuration and historical blob handoff; full merge invocation unverified.                                                                                                                                         |
| [P2-010](fork-reference-new/reference/catalogue/features/P2-010.md) | observed | F35            | P13 / C05           | Statistics and treemap composition; define metric/date/tile rules independently.                                                                                                                                                   |
| [P2-011](fork-reference-new/reference/catalogue/features/P2-011.md) | observed | F24            | P10 / C05           | Local initialization and historical Save As; exact pointer/hash preservation is in the [F24 handoff](../reviews/f24-lfs.md); remote/auth/locks/push remain open.                                                                   |
| [P2-012](fork-reference-new/reference/catalogue/features/P2-012.md) | observed | F34            | P12 / C01           | Light/dark switch preserves sampled layout and selection.                                                                                                                                                                          |
| [P2-013](fork-reference-new/reference/catalogue/features/P2-013.md) | observed | F34            | P12, P14 / C01, C06 | Resize constraints and clipping evidence; provide usable Linux minimum/overflow.                                                                                                                                                   |
| [P2-014](fork-reference-new/reference/catalogue/features/P2-014.md) | blocked  | F34            | P14 / C06           | 125% Fork capture blocked; independently test Linux scaling.                                                                                                                                                                       |
| [P2-015](fork-reference-new/reference/catalogue/features/P2-015.md) | observed | F03, F34       | P02, P12 / C01      | Explicit restart policy; tabs/window/sidebar persist, commit/detail/divider reset.                                                                                                                                                 |
| [P2-016](fork-reference-new/reference/catalogue/features/P2-016.md) | observed | F08, F14       | P01, P02 / C02      | External file changes refresh; no watcher mechanism or latency inferred.                                                                                                                                                           |
| [P2-017](fork-reference-new/reference/catalogue/features/P2-017.md) | observed | F04            | P03, P14 / C01, C06 | Home/End and scroll on 351 commits; retain larger independent performance gate.                                                                                                                                                    |

## F27 alignment checkpoint — 2026-09-22

Implemented the bounded static PNG/JPEG image workflow against `P0-026:F1` and `P2-003:F1`
(Windows 2.22.0.0, captures 2026-09-19, high confidence for sampled binary/160×120 PNG states).
Original JSON, screenshots 0156/0455–0458 and linked Git manifests were reviewed before implementation;
the generated light/dark Linux screenshots were compared afterward. Old/new columns, dimensions,
byte counts, top-centered previews, centered overlays and bottom mode controls follow those captures.
Contrast was adjusted after comparison. No private image or bundled asset was copied into the app.

The [Windows 1.38 announcement](https://fork.dev/blog/posts/forkwin-1.38/) (2019-08-27) corroborates
Side-by-Side/Swipe/Onion Skin. [Mac release notes](https://git-fork.com/releasenotes) 2.42 (2024-04-19)
establish Pixel; 2.68 (2026-06-19) mentions 16-bit RGBA. Checked 2026-09-22, high confidence for
Mac feature availability only. Pixel remains public-only relative to the Windows capture baseline.

Deliberate adaptations: keyboard/range controls, bounded PNG/JPEG-only decode, inert SVG, explicit
fallback messages, checkerboard alpha, top-left alignment of unequal sizes and magenta decoded-RGBA
changes. Captured zoom/alpha/dimension unknowns remain unknown. More codecs, SVG rasterization,
animation, zoom/pan, LFS previews and exact 16-bit/color-managed comparison remain outside the verified
slice. Headless tests do not establish native Wayland frame behavior, fractional scaling or screen-reader
parity. The [F27 handoff](../reviews/f27-image-diffs.md) records tests and local screenshot artifacts;
P10 remains partial.

## Verification and remaining research

### F38 alignment checkpoint — 2026-09-22

`P0-008-toolbar-dropdown-subcase:F1` establishes the Branch dropdown heading,
Start/Sync entries and disabled Finish on main (Windows 2.22.0.0, light, 96 DPI,
2026-09-20; high confidence for that state only). Original JSON, screen-0038 and
both Git manifests were inspected. The matched menu remains available on dirty
main; execution dialogs require committing/stashing first as an independent policy.

The maintainer's [public proposal](https://github.com/fork-dev/TrackerWin/issues/1432)
(2022-01-20, checked 2026-09-22) supplements the execution gap but does not convert
unexercised private-case outcomes into observations. The
[F38 handoff](../reviews/f38-lean-branching.md) records the independent local policy
and tests. Start/Sync/Finish use the backend reference and P06 services; fetched
upstream targets join the snapshot, and unfinished replay remains in Recovery.

Deliberate adaptations: explicit base selection/review, clean-state checks, retained
topic branches, separate fetch/push, no automatic remote-ref restoration or resets,
and session-only base choices. Existing New Tag/Checkout menu extensions remain;
the captured Start/Sync/Finish order and muted heading are preserved. The captured
help glyph is represented by an explanatory heading tooltip. Linux light/dark and
narrow dialog captures are independently generated; no private image is bundled.
Exact Fork dialogs/outcomes, automatic remote restoration, persisted base selection,
merge-preserving replay and native scaling remain unverified. F38/P12 parity stays partial.

### F37 alignment checkpoint — 2026-09-22

F37 remains public-only. The original P0-013-general-git-subcase:F1–F4 settings and P0-030:F1 composer
records/screenshots/Git evidence were reviewed as surrounding context, alongside the restored public
TrackerWin 2808 OpenAI preferences/login screenshot dated 2026-06-22 (version unstated). They establish
no private AI invocation, prompt or result behavior. Source URLs, dates, platform support and confidence
are recorded in the [F37 handoff](../reviews/f37-ai.md) and public-surface checkpoint.

The implementation adds session-only OpenAI API setup, exact staged/range diff previews, explicit Send,
editable message drafts and inert review output. Native key-file selection, model entry, retention
disclosure, bounded preview, one-use tokens and the merge-base/endpoint distinction are independent
product adaptations. Windows/Linux settings use the existing compact dialog presentation; previews
expand to 760 px and scroll on narrow windows. Before/after light/dark/narrow comparison retains the
catalogue's composer and existing Git behavior. No reference asset is shipped or modified.

Claude (Windows/macOS), Codex (documented macOS), Cursor messages (documented macOS), custom agent
prompts, local inference and full platform parity remain unimplemented/unverified; the API adapter must
not be labeled as those external tools. F37/P13 remain partial. See the handoff for bounded acceptance
coverage and current verification rather than treating the public inventory as completion.

### F36 alignment checkpoint — 2026-09-22

`P2-005-mixed-patch-preflight-subcase:F1–F4` (2026-09-20, Windows 2.22.0.0, high-confidence UI/Git)
maps to `PatchDialogs`, `PatchPreviews`, the typed bridge and queued repository application. Original
case, preflight/export screenshots and mixed-patch Git verification were inspected; clean/Cancel and
exact staged outcomes are tested using independent fixtures. `P2-005-import-subcase:F1` and
`P2-005-export-subcase:F1` retain their warning/malformed/export boundaries. The [F36 handoff](../reviews/f36-patches.md)
records before/after image paths and verification. The private bundle is unchanged.

[Windows 2.17/1.85 release notes](https://fork.dev/releasenoteswin) and
[Mac 2.64 notes](https://fork.dev/releasenotes), accessed 2026-09-22, document clipboard routes
(high confidence D, not new B observations). Linux keeps Windows button order with independent dialog
chrome, clipboard controls and diagnostic expansion. Malformed/unsafe input disables Apply; conflicts
remain real failed jobs. No content-browser preview, mailbox/merge-parent export, symlink/submodule
application or binary-conflict parity is claimed. Broader P08 remains partial.

F35 checkpoint (2026-09-22): `P2-010:F1` (Windows 2.22.0.0, 2026-09-19) maps to the independently
implemented Statistics/Treemap workflow. Confidence is high for the sampled composition only. Original
case, screens 0515–0517, manifests and graphs were inspected before styling and compared with Linux
light/dark/narrow captures afterward. The chart/table/donut, neutral tiles, blue selection and
Commits/Authors detail sidebar are retained. An inherited narrow-dialog width was corrected after review.
One modal with two views, explicit date inputs, exact Unicode paths, accessible tables, folder drill-down,
HEAD-only UTC/raw-author aggregation and weighted tile sizing are deliberate adaptations. Metric/date/
tile algorithms remain unknown in Fork; the capture's recovery-spanning Git snapshots are not isolation
proof. [Git log](https://git-scm.com/docs/git-log), accessed 2026-09-22, supports the independent backend
semantics. See the [F35 handoff](../reviews/f35-statistics.md) for bounds and test evidence. Large-history
performance and native/scaling/accessibility coverage remain P14 work; F37 remains separate.

F35 range-limit correction (2026-09-22): SillyTavern exposed the pre-filter scan cap. Date filtering now
precedes range caps and detailed diff reads. Standard/2×/5×/10× controls and their explicit performance
warning are independent additions. The existing P2-010 chart/table/treemap structure remains; new
headless captures of the 9-commit range and full 11,805-commit result were inspected. The regression
check compares refs/index/status unchanged; this is additional Linux evidence, not a new Fork claim.

F32 checkpoint (2026-09-22): `P2-008-create-execute-remove-subcase:F1–F5` and
`P2-008-menu-subcase:F1` now map to a verified Linux editor/menu/run/output/remove workflow. The
repository Bash route preserves refs/index/status in temporary Git fixtures. Five target resolvers,
optional forms, direct process and HTTP(S) actions, disabled imports and versioned export are independently
specified and tested; they are not retroactively claimed as captured outcomes.

The original editor/Bash/output screenshots were inspected before styling and compared with local
`f32-editor-light.png`, `f32-editor-dark.png`, `f32-editor-narrow.png` and `f32-output-light.png`.
The captured list/editor/help structure, target/name/action controls and Details output remain; a
dedicated File-menu manager, inline editor/form controls, explicit enable/review, environment-based Bash
variables and responsive scrolling are deliberate Linux/product adaptations. The public Windows dark
action editor (TrackerWin 2807, 2026-06-22) and macOS UI controls editor (Tracker 2629, 2026-05-12),
both version-unstated, supplement the original Windows 2.22.0.0 evidence. Sources were checked 2026-09-22;
high confidence covers visible controls and release-note feature existence, not underlying semantics.
See the [source record](fork-public-surface.md#f32-contextual-custom-commands--2026-09-22) and
[F32 handoff](../reviews/f32-custom-commands.md) for tests, bounds and remaining asynchronous/format/platform gaps.

Before implementing a slice, choose its original case(s), inspect the exact screenshots, record the
preconditions and expected transitions, and link the implementation and tests to finding IDs. Compare
Git Workbench before/after captures using independently generated repositories. Assert Git content,
index stages, refs/parents and sequencer state independently of application DTOs. Verify Cancel and
unrelated-state preservation, not just the successful screenshot.

Keep a row per accepted correction: **case/finding → component/service → implemented states → test/manual
evidence → deviation/unknown**. The correction table above seeds ownership, not completion. F17's row is
the [dated handoff](../reviews/f17-conflict-helper.md), including the independent multi-region and
non-text tests and the retained stash/delete/rename/submodule limits. F18's row is the
[interactive-rebase handoff](../reviews/f18-interactive-rebase.md), including plan/action/message,
Edit/amend/continue, root, empty-commit, conflict-abort and local-recovery tests with merge-preservation
and dependent-reference limits retained.
For the remaining record see [GAPS.md](fork-reference-new/reference/catalogue/GAPS.md): first launch,
pristine empty manager, graph columns, exclusive vertical tabs, full menu/focus/default matrices,
lightweight-tag creation, explicit GUI rebase Skip, general graph Back/Forward and 125% DPI remain
partial/blocked. Observed topics also retain limits: manual/multi-region conflict editing, dirty
worktree removal, submodule initialization success, authenticated LFS/locks, force-push semantics,
network cancellation and metric definitions are not established by their simpler trials.

A 351-commit navigation capture is not a performance benchmark. The project's 100,000-commit/1,000-ref
baseline and Linux accessibility/scaling/restart/error tests remain acceptance gates. No runtime tests
were rerun for this documentation audit; earlier implementation verification records retain their dates.

Documentation validation (2026-09-20): all 82 topics appear exactly once in the crosswalk with their
catalogue status; the surface contains 38 unique F-items; cited finding IDs, local links/anchors and
reference-style links were checked after the F25 handoff update. Prettier and `git diff --check` pass.
F24's bounded local slice updates P10 to Partial and the public-only F25 bounded slice updates the
verified implementation record for P09; the phases remain partial. The supplied
bundle and preexisting `.gitignore` edits were preserved.

## F26 alignment checkpoint — 2026-09-22

Implemented `P2-006:F1` and `P2-006-skip-subcase:F1–F3` with high confidence for the recorded
Windows 2.22.0.0 workflow (capture 2026-09-19): Repository > Bisect, initially disabled Good,
checkout of a known-good revision, midpoint, Skip and immediate Abort restoring the original branch.
Compared original `screen-0482` with Linux midpoint/result screenshots. The banner occupies the strip
below repository tabs and exposes Bad/Good/Skip/Abort. Linux adds an explicit range row and links,
keeps neutral independently authored reference chips, and reports first-bad as a successful outcome.
Repeated-skip ambiguity and restart restoration are independent verified additions; captured
ambiguity remains unknown. [Git documentation](https://git-scm.com/docs/git-bisect), accessed
2026-09-22, supports their semantics. See the [F26 handoff](../reviews/f26-bisect.md) for tests and limits.

## F28 alignment checkpoint — 2026-09-22

F28 remains public-only signing scope. High-confidence captured anchors `P0-030:F1` and
`P1-004-empty-message-tag-subcase:F1–F3` (Windows 2.22.0.0, 2026-09-19/20) establish the existing
composer and annotated-tag form, including an empty annotation. Screens 0185 and 0232 and their
original cases/Git verification records were compared with the new Linux composer and tag screenshots.
The signing selector, repository key dialog and explicit verification row are independent additions;
the comparison does not turn them into observed Fork behavior.

[Fork Mac release notes](https://git-fork.com/releasenotes), accessed 2026-09-22, document GPG commit
signing in 1.0.58 (2017-10-23) and signed tags in 1.0.82 (2019-07-22). Confidence is high for these
Mac features, while exact Windows signing configuration and native prompts remain unknown.
[Git verification](https://git-scm.com/docs/git-verify-commit) and
[configuration](https://git-scm.com/docs/git-config) support the independent backend semantics.
The public image index was refreshed and consulted; no signing screenshot supplies stronger layout
evidence. No reference images were added to application assets. See the [F28 handoff](../reviews/f28-signing.md).

## F30 alignment checkpoint — 2026-09-22

Authenticated issue/PR lists and notifications have no original case/finding ID in the Windows
2.22.0.0 bundle. Consult the public evidence rather than inventing a captured state. The
[Windows release notes](https://fork.dev/releasenoteswin), accessed 2026-09-22, establish notifications
in 1.61 (2021-04-09), and author/assignee filters plus recent searches in 1.62 (2021-05-07), high
confidence for availability. Current exact UI behavior remains unknown.

Refreshed the public library (226 present) and inspected `site-imagenotifications.jpg` from the
[product page](https://fork.dev/) before styling. It is undated macOS/light imagery, unstated version,
medium confidence for repository/title/time grouping. Compared generated Linux light notification
and light/dark PR screenshots after implementation. Accounts navigation, explicit refresh/paging,
text-only entries, bounded session search history and filter forms are independently authored
adaptations, not observed Windows parity. There is no matching private screenshot for this state.
The implementation preserves the existing repository clone/browser workflows and copies no assets.

The [GitHub API sources and implementation record](fork-public-surface.md#f30-github-lists-and-notifications--2026-09-22)
define provider behavior and limitations. The [F30 handoff](../reviews/f30-hosting-activity.md) records
mock, Electron and live read-only verification. Automatic notifications, remote read-state actions,
other providers and persistent history remain separate scope; P11 remains partial.

## F29 alignment checkpoint — 2026-09-22

Account location, token acquisition and Git transport are superseded by the correction below.

No authenticated hosting workflow is captured in the supplied catalogue. The relevant original
`P1-012-local-clone-subcase` JSON, screen-0295 (`clone-ready_e769d0`) and Git after-manifest were read
before implementation. Findings F1–F3 have high confidence for Windows 2.22.0.0 local clone only.
The existing URL/Parent Folder/Name/Test Connection/Clone form remains the final destination review;
the independently authored hosting browser supplies a credential-free URL and name.

For the public gap, `npm run research:references` restored/checked the 226-image index. The existing
`win-2026-07-31-trackerwin2826-1-preferences-dark.png` shows the account sidebar and separate
Account/Repositories tabs. Its source is [TrackerWin #2826](https://github.com/fork-dev/TrackerWin/issues/2826),
accessed 2026-09-22, Windows version unstated, medium confidence for layout. The new Linux account and
repository screens use that organization with independent styling and no copied icons or avatars.
Token-file import, storage choices and explicit Git-helper text are deliberate Linux adaptations;
the public screenshot does not establish them. No inaccurate green Online indicator or F30 notification
placeholder is reproduced. New screenshot comparisons are recorded in the [F29 handoff](../reviews/f29-hosting.md).

[Windows](https://git-fork.com/releasenoteswin) and [Mac](https://git-fork.com/releasenotes) release notes
(accessed 2026-09-22) provide the provider-specific availability evidence summarized in the
[public research](fork-public-surface.md#f29-github-account-and-repository-browser--2026-09-22).
GitHub REST and Electron safeStorage documentation supply independent implementation semantics.
OAuth, non-GitHub account setup and self-hosted servers remain explicit unknown/unimplemented scope;
neither this comparison nor the earlier PR browser handoff completes F29/P11.

## Accounts and Preferences correction — 2026-09-23

Evidence rechecked: `P0-013-general-git-subcase:F1–F4`, its original case, screen-0123/screen-0124
and Git invariance report (Windows 2.22.0.0, 2026-09-19; high confidence for visible composition only).
Public gap: the indexed Windows dark Accounts image from
[TrackerWin #2826](https://github.com/fork-dev/TrackerWin/issues/2826), 2026-07-31/version unstated,
reviewed 2026-09-23; medium confidence for visible account layout. The reference cache was refreshed;
no new images, private-bundle changes or application artwork copies were made.

- Compact preference tabs, grouped controls, account sidebar, identity header, underlined account tabs
  and aligned label/value rows follow these references. The global Git page now collapses detailed
  origins while preserving the editable identity and destination. Linux light/dark and narrow account
  screenshots were reviewed after implementation; section dimensions are independently responsive.
- Accounts inside Preferences is explicitly requested by the user, not an observed Windows tab.
  Clipboard PAT login is a deliberate adaptation to keep tokens outside renderer/shared code; the
  native file picker is removed from login and updates. No OAuth or simulated online status is shown.
- Account tokens now reach ordinary Git HTTPS operations through a temporary, exact-host helper.
  Public usernames select accounts; SSH uses native keys. These are independent semantics verified
  with disposable authenticated Git repositories, not inferred Fork internals.

Sources, confidence and platform differences are in the
[public correction record](fork-public-surface.md#github-accounts-and-preferences-correction--2026-09-23).
The [handoff](../reviews/github-accounts-correction.md) records checks and limitations. OAuth, other
providers, self-hosting, native secure-keyring/platform coverage and full Preferences inventory remain
partial. Capture coverage and phase-completion status are unchanged.

## Provider account authentication correction — 2026-09-24

The [provider accounts handoff](../reviews/provider-accounts.md) supersedes the clipboard-only entry and
provider limitations of the 2026-09-23 correction above. The requested five-provider inventory, direct
token fields and bottom +/− controls come from the user's 2026-09-24 specification; they are requirements,
not new captured case outcomes.

Rechecked `P0-013-general-git-subcase:F1–F4`, original JSON/screen-0123 and Git invariance report
(Windows 2.22.0.0, 2026-09-19; high confidence for sampled preferences only), plus the P1-012 dossier's
explicit authentication unknown. Refreshed the public reference index and inspected
`win-2026-07-31-trackerwin2826-1-preferences-dark.png` from
[TrackerWin #2826](https://github.com/fork-dev/TrackerWin/issues/2826) (Windows/version unstated/dark,
2026-07-31; medium confidence for visible account composition). Compared the resulting Linux light/dark
provider forms, multi-account layout and 780×600 state with these originals. Independent text avatars,
Accounts within Preferences, removal confirmation, storage choices and GitHub device authorization are
deliberate adaptations. The public protocol URLs, access dates and confidence are in the
[research record](fork-public-surface.md#provider-account-forms-and-authentication--2026-09-24).

The stable login capability now accepts a transient, write-only token from a masked input, an explicit
user-directed exception to the previous credential acquisition policy. Validation/storage/HTTP/Git stay
in main; new OAuth start/poll channels retain all sender/frame/inspector checks. API and Git credentials
are scoped to the selected server and installation path. Fixture tests and headless Electron establish
our implementation, not observed Fork token internals. Live OAuth requires the application's registered
client ID; live provider/native-keyring/platform and automatic-renewal limits keep F29/P11 partial.
P05's previously verified Linux phase scope is unchanged. The private bundle and case-level unknowns
are preserved; no reference images or application assets were copied.

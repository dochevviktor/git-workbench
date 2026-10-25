# Performance optimization run — 2026-10-25

Scope: existing application performance and CI work, within P14's measured-performance criteria.
This is an optimization of implemented behavior, not a new feature phase or a declaration that every
workload is optimal. P14's native-platform, accessibility, live-service and agreed-budget gates remain
partial.

## Review and changes

The review covered Git process/output handling, working-file reads and snapshots, history queries and
graph projection, diff processing, virtualized lists, repository refresh/watchers, statistics, Electron
startup/IPC and CI build/package orchestration. Existing output limits, cancellation, shared reads,
watcher coalescing, bounded statistics caches and virtualized rows remain useful protections. The
changes target measured redundant work; no additional worker infrastructure or persistent cache is
introduced.

- Working-file diff validation requests the visibility needed by its area. Tracked staged/unstaged
  reads avoid enumerating unrelated untracked and ignored trees. The complete tracked set preserves
  rename detection and snapshot metadata. The same read now receives the diff's cancellation signal.
- Collapse projection reuses first-parent ancestry traversal within each merge instead of restarting
  it for every secondary-branch commit. Retained selections, decorated tips, expanded overlapping
  merges, partial pages and graph boundaries retain their existing meaning.
- Diff syntax checks the existing size limit before tokenizing. Oversized patches retain their
  existing plain-text fallback without allocating tokens that would immediately be discarded.
- CI checks types once and bundles once per OS. Packaging consumes the already built output;
  ordinary `npm run build` and `npm run package` still perform their prerequisites. Failed validation
  continues to block installer upload and release. Step summaries expose elapsed time, and an optional
  workflow-dispatch performance input runs the scale cases on Linux with serial unit-test workers.

No main/preload capability, IPC schema/channel, renderer privilege, repository trust, mutation barrier,
sandbox, context isolation or CSP changes. No layout or styling changes.

## Measurement method

Linux x64, Fedora kernel 7.1.8-200.fc44, AMD Ryzen 9 7900X, 12 exposed CPUs, 23.39 GiB RAM,
Node 24.13.0, Git 2.55.0 and the committed npm dependencies. Browser tests use the normal sandboxed
Ozone headless route. No bridge/IDE services were changed. Tests use disposable repositories and
profiles; none mutate the working repository. Filesystem caches are warm; no forced GC or disk-cache
eviction is used. Local timings are samples, not cross-platform percentiles.

Before changes, both browser scale scenarios and all three backend scale scenarios passed their
existing budgets. The browser baseline records first/warm 100k-commit display at 977/432 ms, selection
at 42 ms, oldest navigation at 833 ms, SHA search at 843 ms, six-tab restoration at 670 ms, and a
60,000-line diff display/scroll at 229/147 ms. These broad workloads did not exercise the long parallel
branches or large unrelated ignored-file set exposed by the focused audit.

Baseline browser output is under `release/performance-baseline/`. Final measurements and verification
are recorded below. Generated measurement artifacts remain ignored.

## Targeted measurements

| Workload                                                                                                       |        Before |     After | Evidence                                                                    |
| -------------------------------------------------------------------------------------------------------------- | ------------: | --------: | --------------------------------------------------------------------------- |
| Collapse 100k commits, including 10k main and 10k topic commits with 79,999 shared ancestors                   |     16,955 ms |    137 ms | Pure projection, one sample each; existing 2,000 ms collapse budget         |
| Syntax fallback on a 60k-line, 4,117,800-byte TypeScript patch                                                 |       53.2 ms |   0.96 ms | Pure syntax pass; patch parsing and browser paint excluded                  |
| Select one tracked modification among 10,001 tracked, 10k untracked and 10k ignored files in 1,002 directories |      106.1 ms |   54.6 ms | Seven-read medians; final submodule correction included                     |
| Git status output for each of those tracked-file reads                                                         | 755,719 bytes | 139 bytes | Same selected file and snapshot                                             |
| CI typecheck passes / bundle builds, per OS                                                                    |         3 / 2 |     1 / 1 | Command graph and subprocess dispatch tests; hosted timing not yet measured |

The ordinary regression tests count ancestry/text visits rather than asserting fragile timing ratios.
Independent ancestry sets cover nested and octopus merges, partial pages, decorations, retained
selection and overlapping expanded branches. Real Git fixtures verify staged/unstaged rename snapshots,
untracked/ignored diffs and cancellation. The broader scale suites retain their previous budgets.

Independent review also caught an initially missed Git behavior: `--untracked-files=no` suppresses a
submodule whose only change is an untracked child file, and changes the worktree status included in a
staged gitlink snapshot. Missing unstaged targets and selected gitlinks therefore repeat the bounded,
cancellable status read with untracked visibility before the existing exact-target check. Selected
submodules can use two scans; successful ordinary tracked-file reads still use one. Regressions cover
untracked-only/mixed/renamed child states, staged gitlink snapshots, stale paths and fallback cancellation.

Reproduce the opt-in service/projection workloads:

```sh
DIFF_BENCHMARK=1 HISTORY_BENCHMARK=1 P14_BENCHMARK=1 RENDERER_BENCHMARK=1 npx vitest run tests/unit/diff-performance.test.ts tests/unit/history-performance.test.ts tests/unit/p14-performance.test.ts tests/unit/renderer-performance.test.ts
P03_BENCHMARK=1 P14_BENCHMARK=1 npm run test:e2e -- tests/e2e/p03-history.test.ts tests/e2e/p14-performance.test.ts -g budgets
```

The GitHub Actions manual-run `performance` checkbox enables those cases in the existing Linux unit
and desktop suites, without duplicating them in a separate job. Normal push/PR verification and the
Windows/macOS jobs keep their existing test scope. The workflow archives scale JSON, test reports
and elapsed step times for comparison across hosted runs. Hosted performance budgets remain
unverified for this revision.

## Verification

`npm run check` passes **767 tests with 13 capability/benchmark skips**, including type, lint and
format checks. `npm run build` passes. Git LFS is unavailable on this host; its capability-gated tests
are not claimed as executed. The five explicit backend/projection scale tests pass with one worker.
Final independent samples reproduce long-branch collapse at 136 ms and syntax preflight at 0.91 ms;
the seven-read diff median is 45.0 ms with the same 139-byte status output. The comparison table
retains the earlier, slower after-change sample rather than selecting this faster run as the headline.

The first full desktop run with scale tests enabled records **103 passes, four explicit skips and
one failure**. Both browser scale cases pass. The failure is the unchanged custom-command export
test reading `shared.json` before asynchronous export finishes: its poll rejects with ENOENT after
0.461 ms instead of retrying. The corrected poll treats only ENOENT as not ready, preserves its
exported-format assertion and rethrows other I/O errors. No production custom-command behavior changes.
The original failure trace is retained in `release/performance-validation/desktop/`.

After the polling correction, the final complete routine desktop run passes **102 scenarios with six
explicit skips**, without automatic retries. Its output is under
`release/performance-validation/desktop-final/`. The six skips are the two separately verified browser
benchmarks, packaged-only verification, the optional existing-repository statistics case, Git LFS and
native Windows. The corrected test also passes Node typechecking and focused lint/format checks.

The actual CI package route (`CI_REPORT_DIR=release/performance-validation/ci npm run ci:step -- package`)
produces the AppImage from the existing build in 7.345 seconds locally. `npm run test:package` passes
**20 packaged scenarios with one Windows-only skip**, including the corrected export test, sandbox,
preload, stale-state refusal and packaged attribution checks. The workflow passes `actionlint`.
No hosted run, publication or signing identity is used.

The completed browser scale run records the following; these remain budget checks, not evidence of
a broad speedup on every interaction:

| Measurement                                |                   Observed |            Existing budget |
| ------------------------------------------ | -------------------------: | -------------------------: |
| 100k-commit first / warm display           |               924 / 449 ms |           5,000 / 2,500 ms |
| Keyboard selection / oldest navigation     |                27 / 816 ms |             250 / 3,000 ms |
| Startup / six-tab restoration              |               295 / 773 ms |           5,000 / 5,000 ms |
| 60k-line diff display / scroll             |               260 / 171 ms |             3,000 / 750 ms |
| Diff rows / renderer heap / process growth | 600 / 52.3 MiB / 207.7 MiB | <700 / <192 MiB / <512 MiB |
| 100k-commit statistics cold / warm         |             1,179 / 637 ms |          15,000 / 3,000 ms |

The backend monorepo/watcher test records 58 ms for eight concurrent reads, 40 ms for status,
44 ms for the large diff, 3.8 ms for process-tree cancellation and an 18 ms maximum event-loop delay.
Native watches return from 2,018 to zero after disposal. Full 100k graph/projection and sampled memory
budgets pass. Raw final JSON lives in `release/p14/*-scale.json` and browser reports under
`release/performance-validation/desktop/`; history diagnostics are emitted by its verbose test command.

Native Windows/macOS execution, hosted CI savings, slower hardware, sustained-session memory,
live providers and P14's remaining desktop/AT/keyring/signing/budget-agreement gates remain unverified.
Existing bundle-size and third-party annotation warnings remain; the measured startup stays within
its current budget. Status cancellation is improved; existing filesystem snapshot hashing is still
noncancellable. P14 remains partial.

## Reference scope

Read the supplied catalogue's START_HERE, the P0-026 and P2-017 dossiers and original cases, their
linked rename/graph screenshots and Git manifests on 2026-10-25. `P0-026:F1` establishes staged rename,
deletion and binary presentations; its changed-content rename variants remain unknown. `P2-017:F1`
establishes navigation/selection on a 351-commit Windows 2.22.0.0 fixture and explicitly supplies no
performance benchmark. Confidence is high for those captured states, not for Fork's internal
algorithms or speed. The optimization measurements are independent Git Workbench evidence on Linux.
No new Fork finding, screenshot parity, Windows/macOS timing or private implementation is inferred;
the private bundle and case-level unknowns remain unchanged.

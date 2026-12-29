import { useEffect, useState } from 'react';
import type { RepositoryRecoveryRequest, RepositoryRecoveryState } from '../../../common/ipc/contracts';
import { unwrapResult } from '../../../common/ipc/result';
import { waitForOperation } from '../lib/operations';
import { WarningIcon } from './Icons';
import { DialogShell } from './DialogShell';
import type { Platform } from '../lib/platform';
import { useRequestPreference } from '../hooks/use-request-preference';

export function RecoveryPanel({
  repositoryId,
  refreshSignal,
  busy,
  onRecovered,
  onResolve,
  onRecoverHistory,
  platform,
}: {
  readonly repositoryId: string;
  readonly refreshSignal: number;
  readonly busy: boolean;
  readonly onRecovered: () => void;
  readonly onResolve: () => void;
  readonly onRecoverHistory: (commitId: string) => void;
  readonly platform: Platform;
}) {
  const [state, setState] = useState<RepositoryRecoveryState>();
  const [error, setError] = useState<string>();
  const [running, setRunning] = useState(false);
  const [confirmAbort, setConfirmAbort] = useState<string>();
  const [returnToBranch, setReturnToBranch] = useRequestPreference('recovery.returnToBranch');
  useEffect(() => {
    let active = true;
    const read = async () => {
      try {
        const result = await window.desktop?.repository.getRecovery({ id: repositoryId });
        if (result && active) {
          setState(unwrapResult(result));
          setError(undefined);
        }
      } catch (reason) {
        if (active) setError(reason instanceof Error ? reason.message : 'Recovery could not be read.');
      }
    };
    void read();
    const timer = window.setInterval(() => void read(), 5000);
    return () => {
      active = false;
      window.clearInterval(timer);
    };
  }, [refreshSignal, repositoryId]);

  const run = async (
    action: RepositoryRecoveryRequest['action'],
    copyId?: string,
    expectedSnapshot?: string,
  ) => {
    const api = window.desktop;
    if (!api || !state || running || busy) return;
    setRunning(true);
    setError(undefined);
    try {
      const operation = await waitForOperation(
        api,
        unwrapResult(
          await api.repository.recover({
            id: repositoryId,
            action,
            copyId,
            snapshot: expectedSnapshot ?? state.snapshot,
          }),
        ),
      );
      if (operation.status !== 'succeeded') throw new Error(operation.message);
      setConfirmAbort(undefined);
      setState(unwrapResult(await api.repository.getRecovery({ id: repositoryId })));
      onRecovered();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : 'Recovery failed.');
    } finally {
      setRunning(false);
    }
  };
  if (
    !error &&
    !state?.pendingOperation &&
    !state?.copies.length &&
    !state?.rebaseBackups?.length &&
    !state?.keptEdits?.length &&
    !state?.conflictedCount
  )
    return null;
  const disabled = running || busy;
  return (
    <div className="recovery-panel" data-testid="recovery-panel">
      <div className="recovery-content">
        {error && <p role="alert">{error}</p>}
        {state?.keptEdits?.map((folder) => (
          <p role="status" className="operation-banner" key={folder} data-testid="kept-edits">
            Edits that were kept safe during a Git operation were not put back. They are in '{folder}'.
            Compare them with your files, then delete that folder.
          </p>
        ))}
        {state?.pendingOperation && (
          <div className="operation-banner" role="status">
            <WarningIcon size={14} />
            <p>
              <span>{state.operationLabel ?? `${state.pendingOperation} in progress`}. </span>
              {state.pendingOperation === 'rebase' && state.rebaseEdit === 'needs-amend'
                ? 'Paused for Edit. Amend the current commit, then continue.'
                : state.rebaseEdit === 'ready-to-continue'
                  ? 'Amendment saved. Continue the rebase.'
                  : state.pendingOperation === 'squash'
                    ? 'Review the staged changes, then choose Squash.'
                    : state.conflictedCount
                      ? `Fix ${state.conflictedCount} conflict${state.conflictedCount === 1 ? '' : 's'} and then continue.`
                      : 'All conflicts fixed.'}
            </p>
            {(Boolean(state.conflictedCount) || state.rebaseEdit === 'needs-amend') && (
              <button className="button button-small" disabled={disabled} onClick={onResolve}>
                {state.rebaseEdit === 'needs-amend' ? 'Amend in Local Changes' : 'Resolve'}
              </button>
            )}
            <button
              className="button button-small"
              disabled={disabled || Boolean(state.conflictedCount) || state.rebaseEdit === 'needs-amend'}
              onClick={() => void run('continue')}
            >
              {state.pendingOperation === 'squash'
                ? 'Squash with generated message'
                : `Continue ${state.pendingOperation}`}
            </button>
            {state.rebaseEdit === 'none' &&
              ['rebase', 'cherry-pick', 'revert'].includes(state.pendingOperation) && (
                <button className="button button-small" disabled={disabled} onClick={() => void run('skip')}>
                  Skip {state.pendingOperation} commit
                </button>
              )}
            <button
              className="button button-small"
              disabled={disabled}
              onClick={() => setConfirmAbort(state.snapshot)}
            >
              Abort {state.pendingOperation}…
            </button>
            {confirmAbort && (
              <DialogShell
                title={`Abort ${state.pendingOperation}?`}
                subtitle={
                  state.pendingOperation === 'rebase'
                    ? 'Undo this rebase and return to the original branch? Current resolution work will be discarded.'
                    : state.pendingOperation === 'squash'
                      ? 'Discard the staged squash result. Unrelated unstaged changes are retained when Git can preserve them.'
                      : state.pendingOperation === 'stash'
                        ? 'Discard the applied stash changes. The stash and unrelated files are retained.'
                        : `Abort this ${state.pendingOperation} and discard its resolution work?`
                }
                icon={<WarningIcon size={24} />}
                platform={platform}
                warning={error ?? null}
                submitLabel="Confirm Abort"
                submitDisabled={disabled}
                danger
                busy={running}
                className="p05-dialog p06-dialog"
                onSubmit={() =>
                  void run(
                    state.checkoutReturnBranch && returnToBranch ? 'abort-checkout' : 'abort',
                    undefined,
                    confirmAbort,
                  )
                }
                onClose={() => setConfirmAbort(undefined)}
              >
                {state.checkoutReturnBranch && (
                  <>
                    <dt />
                    <dd>
                      <label className="reference-checkbox">
                        <input
                          type="checkbox"
                          checked={returnToBranch}
                          onChange={(event) => setReturnToBranch(event.target.checked)}
                        />
                        Return to '{state.checkoutReturnBranch}' and restore my changes
                      </label>
                      <p className="dialog-inline-note">
                        The saved stash is kept. Current conflict resolution edits will be discarded.
                      </p>
                    </dd>
                  </>
                )}
              </DialogShell>
            )}
          </div>
        )}
        {!state?.pendingOperation && Boolean(state?.conflictedCount) && (
          <p role="status" className="operation-banner">
            Resolve and stage {state?.conflictedCount} unmerged file{state?.conflictedCount === 1 ? '' : 's'}{' '}
            in Local Changes. Any stash whose application failed remains in the stash list.
            <button className="button button-small" disabled={disabled} onClick={onResolve}>
              Resolve
            </button>
          </p>
        )}
        {Boolean(state?.copies.length) && (
          <details className="recovery-copies" open={state?.copies.some((copy) => copy.pending)}>
            <summary>
              Recovery — {state?.copies.length} saved {state?.copies.length === 1 ? 'copy' : 'copies'}
            </summary>
            {state?.copies.map((copy) => (
              <div className="recovery-copy" key={copy.id}>
                <span>
                  {copy.title}
                  {copy.pending ? ' — saved changes need attention' : ' — recovery copy kept'}
                </span>
                <button
                  className="button button-small"
                  disabled={disabled || Boolean(state.pendingOperation) || !copy.commitId}
                  onClick={() => void run('apply', copy.id)}
                >
                  Apply to clean working tree
                </button>
                {copy.pending ? (
                  <button
                    className="button button-small"
                    disabled={disabled || Boolean(state.pendingOperation)}
                    onClick={() => void run('finish', copy.id)}
                  >
                    Mark saved changes resolved
                  </button>
                ) : (
                  <button
                    className="button button-small"
                    title="Dismiss this recovery entry; existing Git stashes are retained"
                    disabled={disabled}
                    onClick={() => void run('drop', copy.id)}
                  >
                    Dismiss entry
                  </button>
                )}
              </div>
            ))}
            {Boolean(state?.copies.length) && (
              <p className="muted">
                Recovery copies preserve staged, unstaged, and untracked changes. Dismissing an entry never
                deletes an existing Git stash.
              </p>
            )}
          </details>
        )}
        {Boolean(state?.rebaseBackups?.length) && (
          <details className="recovery-copies" data-testid="rebase-backups">
            <summary>
              Recovery — {state?.rebaseBackups?.length} rebase history backup
              {state?.rebaseBackups?.length === 1 ? '' : 's'}
            </summary>
            {state?.rebaseBackups?.map((backup) => (
              <div className="recovery-copy" key={backup.id}>
                <span>
                  Before rebasing {backup.branchName} · {backup.commitId.slice(0, 7)}
                  {backup.backupBranch ? ' · ' + backup.backupBranch : ''}
                </span>
                <button
                  className="button button-small"
                  disabled={disabled}
                  onClick={() => {
                    void window.desktop?.repository
                      .openCommitDetails({
                        id: repositoryId,
                        commitId: backup.commitId,
                        tab: 'commit',
                        theme: 'system',
                      })
                      .then((result) => {
                        if (!result.ok) setError(result.error.message);
                      })
                      .catch(() => setError('The backup could not be opened.'));
                  }}
                >
                  Inspect original history
                </button>
                <button
                  className="button button-small"
                  disabled={disabled || Boolean(state.pendingOperation)}
                  onClick={() => onRecoverHistory(backup.commitId)}
                >
                  Recover as branch…
                </button>
                <button
                  className="button button-small"
                  disabled={disabled || Boolean(state.pendingOperation)}
                  title="Remove the internal backup after checking the result. A temporary branch, if requested, is kept."
                  onClick={() => void run('dismiss-rebase-backup', backup.id)}
                >
                  Confirm result and dismiss backup
                </button>
              </div>
            ))}
          </details>
        )}
      </div>
    </div>
  );
}

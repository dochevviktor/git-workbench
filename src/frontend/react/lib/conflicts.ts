import type { DesktopApi } from '../../../common/ipc/api';
import type {
  RepositoryConflictFile,
  RepositoryConflictState,
  RepositoryOperation,
  RepositoryResolveConflictRequest,
} from '../../../common/ipc/contracts';
import type { ExternalMergeDraft } from '../../../common/ipc/external-tools';
import { unwrapResult } from '../../../common/ipc/result';
import { waitForOperation } from './operations';

export async function stageConflictResolution(api: DesktopApi, request: RepositoryResolveConflictRequest) {
  const operation = await waitForOperation(
    api,
    unwrapResult(await api.repository.startConflictResolution(request)),
  );
  if (operation.status !== 'succeeded') throw new Error(operation.message);
  return unwrapResult(await api.repository.getConflicts({ id: request.id }));
}

const conflictChoices = ['ours', 'theirs', 'delete', 'working'] as const;

/** Whether a conflict can be edited as text; otherwise one of the four choices settles it. */
export function isTextConflict(file: RepositoryConflictFile): boolean {
  return file.kind === 'text' && file.result.state === 'text';
}

/** Why choices are not possible, each reason once. A text conflict offers only its two sides. */
export function refusalReasons(file: RepositoryConflictFile): string[] {
  const sides = ['ours', 'theirs'] as const;
  // Why the working file cannot be taken only matters while there is another choice.
  const others = [...sides, 'delete'] as const;
  const offered = isTextConflict(file)
    ? sides
    : others.every((choice) => file.refusals?.[choice])
      ? others
      : conflictChoices;
  return [...new Set(offered.flatMap((choice) => file.refusals?.[choice] ?? []))];
}

/** Why nothing in the application can resolve the conflict; undefined when something can. */
export function unresolvableReason(file: RepositoryConflictFile): string | undefined {
  if (isTextConflict(file) || conflictChoices.some((choice) => !file.refusals?.[choice])) return undefined;
  return refusalReasons(file).join(' ');
}

export interface SavedMerge {
  readonly operationId: string;
  /** The name of the tool it was saved in. */
  readonly tool: string;
  readonly draft: ExternalMergeDraft;
}

/** Merges of files that were staged since. A later conflict in the same file does not offer them again. */
const settledMerges = new Set<string>();

/**
 * The newest merge a tool saved for the file. The tool may have closed long after its dialog or the conflict
 * editor was closed; its operation keeps the merge until the window closes.
 */
export function savedMerge(
  operations: readonly RepositoryOperation[],
  repositoryId: string,
  path: string,
): SavedMerge | undefined {
  let newest: { readonly finishedAt: string; readonly merge: SavedMerge } | undefined;
  for (const { id, command, finishedAt, result, repositoryId: owner } of operations) {
    if (owner !== repositoryId || result?.kind !== 'external-merge' || !finishedAt) continue;
    if (result.value.path !== path || settledMerges.has(id)) continue;
    if (!newest || newest.finishedAt < finishedAt)
      newest = { finishedAt, merge: { operationId: id, tool: command, draft: result.value } };
  }
  return newest?.merge;
}

/** When a tool of the repository last ended; undefined when none has. */
export function lastToolFinish(
  operations: readonly RepositoryOperation[],
  repositoryId: string,
): string | undefined {
  let last: string | undefined;
  for (const { kind, finishedAt, repositoryId: owner } of operations)
    if (owner === repositoryId && kind === 'external-tool' && finishedAt && (!last || last < finishedAt))
      last = finishedAt;
  return last;
}

/** The file was staged: the merges saved for it have served their purpose. */
export function settleMerges(
  operations: readonly RepositoryOperation[],
  repositoryId: string,
  path: string,
): void {
  for (const { id, result, repositoryId: owner } of operations)
    if (owner === repositoryId && result?.kind === 'external-merge' && result.value.path === path)
      settledMerges.add(id);
}

/** Where a merge is that the conflict editor cannot show. */
export function keptMerge(draft: ExternalMergeDraft): string {
  return draft.keptPath ? ` Until this window closes the merge you saved is ${draft.keptPath}.` : '';
}

/** What the user has to know before staging a merge that was made from another state of the conflict. */
export function mergeNotice(draft: ExternalMergeDraft, state: RepositoryConflictState): string | undefined {
  return draft.snapshot === state.snapshot
    ? undefined
    : 'The conflicts of this repository changed after the tool was started. Compare this merge with both sides before you stage it; Reset choices shows the file as it is now.';
}

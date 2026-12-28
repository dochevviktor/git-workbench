import type { StatisticsLimitScale } from '../../../common/ipc/statistics';
import { statisticsLimitScaleSchema } from '../../../common/ipc/statistics';
import { useCallback, useState } from 'react';
import { isOneOf, usePersistentState } from './use-persistent-state';

interface Preference<Value> {
  readonly fallback: Value;
  readonly accept: (value: unknown) => value is Value;
}

const boolean = (fallback: boolean): Preference<boolean> => ({
  fallback,
  accept: (value): value is boolean => typeof value === 'boolean',
});
const optionalBoolean: Preference<boolean | null> = {
  fallback: null,
  accept: (value): value is boolean | null => value === null || typeof value === 'boolean',
};
const choice = <Value extends string>(fallback: Value, values: readonly Value[]): Preference<Value> => ({
  fallback,
  accept: isOneOf(values),
});

/**
 * Form defaults shared by every repository/workspace in this application profile.
 *
 * An option that destroys work or overwrites a remote has no key here: forced branch, worktree and
 * submodule removal, deleting an upstream branch or a tag on remotes, force push, and discarding
 * local changes on checkout start off in every dialog. So does an option whose default is the menu
 * action that opened the dialog (Apply versus Pop a stash, Push versus Force Push).
 */
export const requestPreferences = {
  'branch.checkout': boolean(false),
  'branch.track': boolean(true),
  // `discard` is offered by the dialogs but never stored: see useLocalChangesPolicy.
  'checkout.localChanges': choice('keep', ['keep', 'stash']),
  'tag.push': boolean(false),
  'tag.signing': choice('inherit', ['inherit', 'gpg', 'unsigned']),
  'commit.signing': choice('inherit', ['inherit', 'gpg', 'unsigned']),
  'pull.rebase': boolean(false),
  'pull.ffOnly': boolean(false),
  'pull.autostash': boolean(false),
  'fetch.all': boolean(false),
  'fetch.prune': boolean(true),
  // Null keeps the existing settings/entry-route default until the user chooses explicitly.
  'fetch.tags': optionalBoolean,
  'push.tags': boolean(false),
  'push.track': boolean(true),
  'push.multiple': boolean(false),
  'merge.mode': choice('default', ['default', 'no-ff', 'squash', 'no-commit']),
  'merge.autostash': boolean(false),
  'rebase.autostash': boolean(false),
  'stash.stageNewFiles': boolean(false),
  'cherry-pick.commitChanges': boolean(true),
  'cherry-pick.appendOrigin': boolean(false),
  'cherry-pick.autostash': boolean(false),
  'revert.commitChanges': boolean(true),
  'revert.autostash': boolean(false),
  'patch.destination': choice('file', ['file', 'clipboard']),
  'initialize.bare': boolean(false),
  'clone.protocol': choice('https', ['https', 'ssh']),
  'submodule.addRecursive': boolean(false),
  'submodule.recursive': boolean(false),
  'gitFlow.noFastForward': boolean(true),
  'gitFlow.mergeIntoDevelop': boolean(true),
  'gitFlow.keepBranch': boolean(false),
  'interactiveRebase.autostash': boolean(false),
  'interactiveRebase.updateRefs': boolean(false),
  'interactiveRebase.backupBranch': boolean(false),
  'lfs.refetch': boolean(false),
  'lfs.lockable': boolean(false),
  'recovery.returnToBranch': boolean(true),
  'ai.mergeBase': boolean(true),
  'statistics.limitScale': {
    fallback: 1 as StatisticsLimitScale,
    accept: (value: unknown): value is StatisticsLimitScale =>
      statisticsLimitScaleSchema.safeParse(value).success,
  },
} as const;

type RequestPreferenceKey = keyof typeof requestPreferences;
type RequestPreferenceValue<Key extends RequestPreferenceKey> = (typeof requestPreferences)[Key]['fallback'];

/**
 * Remember explicit choices immediately, including Cancel. Targets, input text and transaction
 * acknowledgements are not preferences. Reset mode deliberately has no key: always start at Mixed.
 * These defaults never execute an operation; normal previews and backend validation still apply.
 */
export function useRequestPreference<Key extends RequestPreferenceKey>(key: Key) {
  const preference = requestPreferences[key] as Preference<RequestPreferenceValue<Key>>;
  return usePersistentState(`request.${key}`, preference.fallback, preference.accept);
}

export type LocalChangesPolicy = 'keep' | 'stash' | 'discard';

/**
 * The local-changes policy of the checkout dialogs. Keep and Stash are remembered like any other
 * request preference. Discard throws uncommitted work away, so it holds only for the dialog in
 * which it was chosen: the next dialog opens on the remembered safe choice again, and a `discard`
 * left in storage by an earlier version is ignored.
 */
export function useLocalChangesPolicy(): readonly [LocalChangesPolicy, (policy: LocalChangesPolicy) => void] {
  const [remembered, setRemembered] = useRequestPreference('checkout.localChanges');
  const [discard, setDiscard] = useState(false);
  const setPolicy = useCallback(
    (policy: LocalChangesPolicy) => {
      setDiscard(policy === 'discard');
      if (policy !== 'discard') setRemembered(policy);
    },
    [setRemembered],
  );
  return [discard ? 'discard' : remembered, setPolicy];
}

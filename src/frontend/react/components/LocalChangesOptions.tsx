import { useId } from 'react';
import type {
  RepositoryLocalChangesPolicy,
  RepositoryLocalChangesPreview,
} from '../../../common/ipc/contracts';

/** Names what a stash or discard does not touch, so that nobody counts on it being saved. */
export function LeftOutNote({ paths }: { readonly paths: readonly string[] | undefined }) {
  if (!paths?.length) return null;
  const more = paths.length - 3;
  return (
    <p className="dialog-inline-note" data-testid="left-out-note">
      Not saved, and left as {paths.length === 1 ? 'it is' : 'they are'}: {paths.slice(0, 3).join(', ')}
      {more > 0 && ` and ${more} more`}. A stash does not hold nested repositories or submodules.
    </p>
  );
}

export function LocalChangesOptions({
  value,
  preview,
  onChange,
}: {
  readonly value: RepositoryLocalChangesPolicy;
  readonly preview: RepositoryLocalChangesPreview | undefined;
  readonly onChange: (value: RepositoryLocalChangesPolicy) => void;
}) {
  const name = useId();
  return (
    <>
      <dt>Local changes:</dt>
      <dd>
        <fieldset className="local-changes-options" aria-label="Local changes">
          {(
            [
              ['stash', 'Stash and reapply'],
              ['keep', "Don't change"],
              ['discard', 'Discard'],
            ] as const
          ).map(([policy, label]) => (
            <label className="reference-checkbox" key={policy}>
              <input
                type="radio"
                name={name}
                value={policy}
                checked={value === policy}
                disabled={policy !== 'keep' && !preview}
                onChange={() => onChange(policy)}
              />
              <span>{label}</span>
            </label>
          ))}
        </fieldset>
        {value === 'discard' && preview && (
          <div className="local-changes-preview" data-testid="discard-preview">
            <p>Remove these changes from the working tree. A recovery copy will be kept.</p>
            <ul>
              {preview.paths.map((path) => (
                <li key={`tracked:${path}`}>{path}</li>
              ))}
              {preview.untrackedPaths.map((path) => (
                <li key={`untracked:${path}`}>{path} (untracked)</li>
              ))}
            </ul>
          </div>
        )}
        {value !== 'keep' && <LeftOutNote paths={preview?.leftOut} />}
      </dd>
    </>
  );
}

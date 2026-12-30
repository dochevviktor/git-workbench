import type { AiProviderId, AiSettings } from '../../../common/ipc/ai';

export interface AiSettingsForm {
  readonly model: string;
  readonly provider: AiProviderId;
  readonly commitPrompt: string;
  readonly reviewPrompt: string;
  readonly remember: boolean;
}

/**
 * The form after the settings changed from `before` to `after`, here or in another window. What the user
 * edited stays; every field that still shows the old settings follows them. When AI was turned off, the form
 * stays as it is, ready to turn it on again. `before` is undefined for a form that shows nothing yet.
 */
export function followAiSettings(
  form: AiSettingsForm,
  before: AiSettings | undefined,
  after: AiSettings,
): AiSettingsForm {
  if (before && !after.enabled) return form;
  const follow = <Value>(mine: Value, was: Value | undefined, now: Value): Value =>
    !before || mine === was ? now : mine;
  // A model belongs to its provider.
  const sameModel = !before || (form.provider === before.provider && form.model === (before.model ?? ''));
  return {
    provider: sameModel ? after.provider : form.provider,
    model: sameModel ? (after.model ?? '') : form.model,
    commitPrompt: follow(form.commitPrompt, before?.commitPrompt, after.commitPrompt),
    reviewPrompt: follow(form.reviewPrompt, before?.reviewPrompt, after.reviewPrompt),
    remember: follow(form.remember, before?.remember, after.remember),
  };
}

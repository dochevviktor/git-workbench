/**
 * The parts of the installed Playwright that the Tauri page layer runs instead of imitating.
 *
 * Selectors have to mean under WebKitGTK exactly what they mean in the Electron run: which element
 * has the role `button`, what its accessible name is, what "visible" and "enabled" are, what text an
 * assertion compares. Playwright decides all of that in one script it injects into the page. This
 * module takes that script from the installed `playwright-core` at run time (nothing of it is copied
 * into the repository) and the page layer runs it in the web view. The selector text for
 * `getByRole` and its relatives is built here the way Playwright's client builds it.
 *
 * None of this is public API, so it is bound to the one version it was verified with. With any
 * other version the suite refuses to start and says what to check.
 */

import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { runInNewContext } from 'node:vm';

/** The `playwright-core` version this module was verified with. */
export const verifiedPlaywrightVersion = '1.63.0';

const fromHere = createRequire(import.meta.url);

function unsupported(detail: string): Error {
  return new Error(
    `tests/e2e/support uses internals of playwright-core ${verifiedPlaywrightVersion}: ${detail}\n` +
      'After changing the Playwright version, check tests/e2e/support/playwright-internals.ts against ' +
      'the new lib/coreBundle.js (the injected script marker, its constructor options and the `iso` ' +
      'exports), run the conformance tests (tests/e2e/driver-conformance.test.ts) on both targets, ' +
      'and then update `verifiedPlaywrightVersion`.',
  );
}

interface ParsedSelector {
  parts: unknown[];
}

/** The helpers of `playwright-core` that client and server share. */
interface Isomorphic {
  parseSelector(selector: string): ParsedSelector;
  asLocator(language: 'javascript', selector: string): string;
  asLocatorDescription(language: 'javascript', selector: string): string | undefined;
  escapeForTextSelector(text: string | RegExp, exact: boolean): string;
  escapeForAttributeSelector(value: string | RegExp, exact: boolean): string;
}

interface Internals {
  readonly iso: Isomorphic;
  readonly injectedScriptSource: string;
}

let loaded: Internals | undefined;

function load(): Internals {
  if (loaded) return loaded;
  const { version } = fromHere('playwright-core/package.json') as { version: string };
  if (version !== verifiedPlaywrightVersion) throw unsupported(`playwright-core ${version} is installed.`);

  const bundle = fromHere('playwright-core/lib/coreBundle') as { iso?: Partial<Isomorphic> };
  const iso = bundle.iso;
  const needed: (keyof Isomorphic)[] = [
    'parseSelector',
    'asLocator',
    'asLocatorDescription',
    'escapeForTextSelector',
    'escapeForAttributeSelector',
  ];
  for (const name of needed)
    if (typeof iso?.[name] !== 'function') throw unsupported(`its bundle does not export iso.${name}.`);

  // The injected script is embedded in the bundle as one string literal, after this comment.
  const text = readFileSync(fromHere.resolve('playwright-core/lib/coreBundle'), 'utf8');
  const marker = '// packages/playwright-core/src/generated/injectedScriptSource.ts';
  const at = text.indexOf(marker);
  if (at < 0 || text.indexOf(marker, at + 1) >= 0)
    throw unsupported('the injected script was not found in its bundle.');
  // The assignment of the literal is one very long line, a few lines below the comment.
  let literal: string | undefined;
  let lineStart = at;
  for (let line = 0; line < 8 && literal === undefined; line += 1) {
    lineStart = text.indexOf('\n', lineStart) + 1;
    if (lineStart <= 0) break;
    const lineEnd = text.indexOf('\n', lineStart);
    literal = /^\s*\w+\s*=\s*('.*');\s*$/su.exec(
      text.slice(lineStart, lineEnd < 0 ? undefined : lineEnd),
    )?.[1];
  }
  if (!literal) throw unsupported('the injected script is not the string literal it used to be.');
  const injectedScriptSource = runInNewContext(literal) as unknown;
  if (typeof injectedScriptSource !== 'string' || !injectedScriptSource.includes('InjectedScript'))
    throw unsupported('the injected script could not be read.');

  loaded = { iso: iso as Isomorphic, injectedScriptSource };
  return loaded;
}

/**
 * The source of Playwright's injected script. Evaluated, it leaves the class in
 * `module.exports.InjectedScript()`.
 */
export function injectedScriptSource(): string {
  return load().injectedScriptSource;
}

/** `locator('...')` as Playwright prints a selector in errors and logs. */
export function describeSelector(selector: string): string {
  return load().iso.asLocator('javascript', selector);
}

/** The custom description of a locator (`describe()`), or how Playwright prints it. */
export function describeLocator(selector: string): string {
  return load().iso.asLocatorDescription('javascript', selector) ?? describeSelector(selector);
}

/** Throws Playwright's own error for a selector that cannot be parsed. */
export function checkSelector(selector: string): void {
  load().iso.parseSelector(selector);
}

export const testIdAttribute = 'data-testid';

export interface ByTextOptions {
  exact?: boolean;
}

export interface ByRoleOptions {
  checked?: boolean;
  disabled?: boolean;
  exact?: boolean;
  expanded?: boolean;
  includeHidden?: boolean;
  level?: number;
  name?: string | RegExp;
  pressed?: boolean;
  selected?: boolean;
}

export interface LocatorFilter {
  hasText?: string | RegExp | undefined;
  hasNotText?: string | RegExp | undefined;
  has?: { readonly selector: string } | undefined;
  hasNot?: { readonly selector: string } | undefined;
  visible?: boolean | undefined;
}

// The selector text below is what Playwright's client builds (packages/isomorphic/locatorUtils.ts
// and the Locator constructor). The injected script gives it its meaning.

function byAttribute(name: string, text: string | RegExp, options?: ByTextOptions): string {
  return `internal:attr=[${name}=${load().iso.escapeForAttributeSelector(text, options?.exact ?? false)}]`;
}

export const selectors = {
  testId: (testId: string | RegExp) =>
    `internal:testid=[${testIdAttribute}=${load().iso.escapeForAttributeSelector(testId, true)}]`,
  label: (text: string | RegExp, options?: ByTextOptions) =>
    `internal:label=${load().iso.escapeForTextSelector(text, !!options?.exact)}`,
  text: (text: string | RegExp, options?: ByTextOptions) =>
    `internal:text=${load().iso.escapeForTextSelector(text, !!options?.exact)}`,
  altText: (text: string | RegExp, options?: ByTextOptions) => byAttribute('alt', text, options),
  title: (text: string | RegExp, options?: ByTextOptions) => byAttribute('title', text, options),
  placeholder: (text: string | RegExp, options?: ByTextOptions) => byAttribute('placeholder', text, options),
  role(role: string, options: ByRoleOptions = {}): string {
    const properties: [string, string][] = [];
    if (options.checked !== undefined) properties.push(['checked', String(options.checked)]);
    if (options.disabled !== undefined) properties.push(['disabled', String(options.disabled)]);
    if (options.selected !== undefined) properties.push(['selected', String(options.selected)]);
    if (options.expanded !== undefined) properties.push(['expanded', String(options.expanded)]);
    if (options.includeHidden !== undefined)
      properties.push(['include-hidden', String(options.includeHidden)]);
    if (options.level !== undefined) properties.push(['level', String(options.level)]);
    if (options.name !== undefined)
      properties.push(['name', load().iso.escapeForAttributeSelector(options.name, !!options.exact)]);
    if (options.pressed !== undefined) properties.push(['pressed', String(options.pressed)]);
    return `internal:role=${role}${properties.map(([name, value]) => `[${name}=${value}]`).join('')}`;
  },
  /** What a filter adds to a selector. */
  filtered(selector: string, filter: LocatorFilter | undefined): string {
    let result = selector;
    if (filter?.hasText !== undefined && filter.hasText !== '')
      result += ` >> internal:has-text=${load().iso.escapeForTextSelector(filter.hasText, false)}`;
    if (filter?.hasNotText !== undefined && filter.hasNotText !== '')
      result += ` >> internal:has-not-text=${load().iso.escapeForTextSelector(filter.hasNotText, false)}`;
    if (filter?.has) result += ` >> internal:has=${JSON.stringify(filter.has.selector)}`;
    if (filter?.hasNot) result += ` >> internal:has-not=${JSON.stringify(filter.hasNot.selector)}`;
    if (filter?.visible !== undefined) result += ` >> visible=${filter.visible ? 'true' : 'false'}`;
    return result;
  },
  chained: (parent: string, child: string) => `${parent} >> ${child}`,
  chainedLocator: (parent: string, child: string) => `${parent} >> internal:chain=${JSON.stringify(child)}`,
  and: (selector: string, other: string) => `${selector} >> internal:and=${JSON.stringify(other)}`,
  or: (selector: string, other: string) => `${selector} >> internal:or=${JSON.stringify(other)}`,
  nth: (selector: string, index: number) => `${selector} >> nth=${index}`,
};

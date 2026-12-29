import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  chooseConflictRegion,
  conflictTextRegions,
  hasConflictMarkers,
} from '../../src/common/conflict-text';
import { compareImagePixels } from '../../src/frontend/react/lib/image-comparison';
import {
  clearRepositorySession,
  repositorySessionMap,
  restoreRepositorySession,
} from '../../src/frontend/react/lib/repository-session';
import { validShortcutOverrides } from '../../src/frontend/react/lib/shortcut-preferences';

afterEach(() => vi.unstubAllGlobals());

describe('conflict markers', () => {
  it('parses CRLF/diff3/custom markers, keeps empty choices empty, and rejects broken markers', () => {
    const source =
      'start\r\n<<<<<<<<< ours\r\n||||||||| base\r\nbase\r\n=========\r\nincoming\r\n>>>>>>>>> theirs\r\nend\r\n';
    const region = conflictTextRegions(source)[0]!;
    expect(region.base).toBe('base\r\n');
    expect(chooseConflictRegion(source, region, 'ours')).toBe('start\r\nend\r\n');
    expect(chooseConflictRegion(source, region, 'both')).toBe('start\r\nincoming\r\nend\r\n');
    expect(hasConflictMarkers('<<<<<<< damaged\nnot closed')).toBe(true);
  });
});

describe('image comparison', () => {
  it('compares alpha and dimension changes without silently stretching either side', () => {
    const before = { width: 1, height: 1, data: new Uint8ClampedArray([20, 30, 40, 255]) };
    expect(compareImagePixels(before, before).changed).toBe(0);
    expect(
      compareImagePixels(before, { ...before, data: new Uint8ClampedArray([20, 30, 40, 128]) }).changed,
    ).toBe(1);
    expect(
      compareImagePixels(before, {
        width: 2,
        height: 1,
        data: new Uint8ClampedArray([20, 30, 40, 255, 0, 0, 0, 0]),
      }).changed,
    ).toBe(1);
    expect(() =>
      compareImagePixels(
        { width: 8192, height: 1, data: new Uint8ClampedArray() },
        { width: 1, height: 8192, data: new Uint8ClampedArray() },
      ),
    ).toThrow('4 megapixels');
  });
});

describe('positions kept for a repository', () => {
  it('clears committed and working diff positions on close and ignores late unmount writes', () => {
    vi.stubGlobal('window', new EventTarget());
    const id = `repo-${'a'.repeat(64)}`;
    const other = `repo-${'b'.repeat(64)}`;
    const positions = repositorySessionMap<number>();
    positions.set(`${id}:working:main`, 80);
    positions.set(`commit:${id}:oid:path`, 120);
    positions.set(`${other}:working`, 40);
    clearRepositorySession(id);
    expect([...positions.values()]).toEqual([40]);
    positions.set(`commit:${id}:oid:path`, 120);
    expect(positions.has(`commit:${id}:oid:path`)).toBe(false);
    restoreRepositorySession(id);
    positions.set(`commit:${id}:oid:path`, 0);
    expect(positions.get(`commit:${id}:oid:path`)).toBe(0);
  });
});

describe('shortcut overrides', () => {
  it('refuses a shortcut that is taken, given twice or left to text entry', () => {
    expect(validShortcutOverrides({ 'Mod+P': 'Mod+Alt+K' })).toBe(true);
    expect(validShortcutOverrides({ 'Mod+P': 'Mod+C' })).toBe(false);
    expect(validShortcutOverrides({ 'Mod+P': 'Mod+Alt+K', 'Mod+O': 'Mod+Alt+K' })).toBe(false);
    expect(validShortcutOverrides({ 'Mod+P': 'Mod+Alt+T' })).toBe(false);
  });
});

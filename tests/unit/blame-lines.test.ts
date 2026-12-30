import { expect, it } from 'vitest';
import {
  blameDisplayLines,
  blameLayout,
  blameLineHeight,
  groupBlameLines,
  visibleBlameGroups,
} from '../../src/frontend/react/lib/blame-lines';

it('keeps complete attribution and aligns replacements and zero-context trailing deletions', () => {
  const source = ['one', 'new', 'three'].map((content, index) => ({
    line: index + 1,
    content,
    commitId: 'a'.repeat(40),
    originalPath: 'old.txt',
    originalLine: index + 1,
  }));
  const result = blameDisplayLines(
    source,
    '@@ -2 +2 @@\n-old\n+new\n@@ -4 +3,0 @@\n-trailing\n',
    'b'.repeat(40),
    'new.txt',
  );
  expect(result.map((line) => [line.content, line.change])).toEqual([
    ['one', 'context'],
    ['old', 'remove'],
    ['new', 'add'],
    ['three', 'context'],
    ['trailing', 'remove'],
  ]);
  expect(result[2]?.originalPath).toBe('old.txt');
  expect(result[1]?.commitId).toBe('b'.repeat(40));
});

function blamed(count: number, commitOf: (line: number) => string) {
  const lines = Array.from({ length: count }, (_, index) => ({
    line: index + 1,
    content: `line ${index + 1}`,
    commitId: commitOf(index + 1),
    originalPath: 'file.txt',
    originalLine: index + 1,
  }));
  return groupBlameLines(blameDisplayLines(lines, '', 'f'.repeat(40), 'file.txt'));
}

it('draws a short blame as a whole', () => {
  const groups = blamed(2_000, (line) => String(line % 2).repeat(40));
  const layout = blameLayout(groups);
  expect(layout.virtual).toBe(false);
  expect(visibleBlameGroups(groups, layout, 0, 600)).toHaveLength(2_000);
});

it('draws the part of a long blame that is visible, wherever that is', () => {
  // One commit for the first half, and one for every line after it.
  const groups = blamed(100_000, (line) => (line <= 50_000 ? '0' : line.toString(16)).padStart(40, '0'));
  const layout = blameLayout(groups);
  expect(layout.virtual).toBe(true);
  expect(layout.tops.at(-1)).toBe(100_000 * blameLineHeight + groups.length);
  const drawn = (top: number) =>
    visibleBlameGroups(groups, layout, top, 600).flatMap(({ index, start, end }) =>
      groups[index]!.lines.slice(start, end).map((line) => line.line),
    );
  for (const [top, first, last] of [
    [0, 1, 30],
    [20_000 * blameLineHeight, 20_001, 20_030],
    [layout.tops[1]! - 300, 49_986, 50_014],
    [layout.tops.at(-1)! - 600, 99_973, 100_000],
  ] as const) {
    const lines = drawn(top);
    expect(lines.length).toBeLessThan(250);
    expect(lines[0]).toBeLessThanOrEqual(first);
    expect(lines.at(-1)).toBeGreaterThanOrEqual(last);
    expect(lines).toEqual(Array.from({ length: lines.length }, (_, index) => lines[0]! + index));
  }
});

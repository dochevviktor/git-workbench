import type { RepositoryBlameLine } from '../../../common/ipc/contracts';
import { parseUnifiedDiff } from './diff';

export interface BlameDisplayLine extends RepositoryBlameLine {
  readonly change: 'context' | 'add' | 'remove';
}

/** Keep every attributed source line, inserting this revision's removed lines at their old/new boundary. */
export function blameDisplayLines(
  lines: readonly RepositoryBlameLine[],
  patch: string,
  commitId: string,
  path: string,
): BlameDisplayLine[] {
  const added = new Set<number>();
  const removed = new Map<number, BlameDisplayLine[]>();
  for (const hunk of parseUnifiedDiff(patch).hunks) {
    const header = /\+(\d+)(?:,(\d+))? @@/u.exec(hunk.header);
    let nextLine = Number(header?.[1] ?? 1);
    if (header?.[2] === '0') nextLine++;
    for (const line of hunk.lines) {
      if (line.kind === 'remove') {
        const group = removed.get(nextLine) ?? [];
        group.push({
          line: line.oldLine ?? 1,
          commitId,
          originalPath: path,
          originalLine: line.oldLine ?? 1,
          content: line.text.replace(/\r$/u, ''),
          change: 'remove',
        });
        removed.set(nextLine, group);
      } else if (line.newLine !== null) {
        if (line.kind === 'add') added.add(line.newLine);
        nextLine = line.newLine + 1;
      }
    }
  }
  const result: BlameDisplayLine[] = [];
  const insertRemoved = (before: number) => {
    for (const line of removed.get(before) ?? []) result.push(line);
  };
  for (const line of lines) {
    insertRemoved(line.line);
    result.push({ ...line, change: added.has(line.line) ? 'add' : 'context' });
  }
  insertRemoved((lines.at(-1)?.line ?? 0) + 1);
  return result;
}

export interface BlameGroup {
  readonly commitId: string;
  readonly lines: BlameDisplayLine[];
}

/** Consecutive lines of the same origin, which share one attribution. */
export function groupBlameLines(lines: readonly BlameDisplayLine[]): BlameGroup[] {
  const groups: BlameGroup[] = [];
  for (const line of lines) {
    const previous = groups.at(-1);
    if (
      previous?.commitId === line.commitId &&
      previous.lines[0]?.originalPath === line.originalPath &&
      previous.lines[0]?.change === line.change
    ) {
      previous.lines.push(line);
    } else {
      groups.push({ commitId: line.commitId, lines: [line] });
    }
  }
  return groups;
}

export const blameLineHeight = 20;
const groupBorder = 1;
/** Longer blames are drawn only around the visible part. */
const drawnWholeLimit = 2_000;
const overscanLines = 80;

export interface BlameLayout {
  readonly virtual: boolean;
  /** Where each group begins, and at the end where the last one ends, in pixels. */
  readonly tops: readonly number[];
  readonly longestLine: number;
}

export function blameLayout(groups: readonly BlameGroup[]): BlameLayout {
  const tops = [0];
  let count = 0;
  let longestLine = 0;
  for (const group of groups) {
    count += group.lines.length;
    tops.push(tops.at(-1)! + group.lines.length * blameLineHeight + groupBorder);
    for (const line of group.lines) longestLine = Math.max(longestLine, line.content.length);
  }
  return { virtual: count > drawnWholeLimit, tops, longestLine };
}

export interface VisibleBlameGroup {
  readonly index: number;
  /** The drawn lines of the group: from `start` up to `end`. */
  readonly start: number;
  readonly end: number;
}

/** The groups, and the lines of each, that are drawn when `height` pixels from `top` on are visible. */
export function visibleBlameGroups(
  groups: readonly BlameGroup[],
  layout: BlameLayout,
  top: number,
  height: number,
): VisibleBlameGroup[] {
  if (!layout.virtual) return groups.map((group, index) => ({ index, start: 0, end: group.lines.length }));
  const from = top - overscanLines * blameLineHeight;
  const to = top + height + overscanLines * blameLineHeight;
  const visible: VisibleBlameGroup[] = [];
  let low = 0;
  let high = groups.length;
  // The first group that ends after the beginning of the drawn part.
  while (low < high) {
    const middle = (low + high) >> 1;
    if (layout.tops[middle + 1]! <= from) low = middle + 1;
    else high = middle;
  }
  for (let index = low; index < groups.length && layout.tops[index]! < to; index += 1) {
    const count = groups[index]!.lines.length;
    const line = (position: number) => (position - layout.tops[index]!) / blameLineHeight;
    visible.push({
      index,
      start: Math.min(count, Math.max(0, Math.floor(line(from)))),
      end: Math.min(count, Math.max(0, Math.ceil(line(to)))),
    });
  }
  return visible;
}

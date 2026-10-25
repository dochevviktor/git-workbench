import { describe, expect, it } from 'vitest';
import { buildCollapsedHistory, getMergeCommitIds } from '../../src/common/history-collapse';
import { buildHistoryGraph } from '../../src/common/history-graph';

interface TestCommit {
  readonly id: string;
  readonly parents: readonly string[];
  readonly decorations?: readonly unknown[];
}

const id = (index: number) => `${index}`.padStart(40, '0');

function commit(index: number, ...parents: number[]): TestCommit {
  return { id: id(index), parents: parents.map(id) };
}

describe('collapsed history projection', () => {
  it('does not repeatedly read first-parent ancestry for each commit in a long side branch', () => {
    let ancestryReads = 0;
    const length = 200;
    const commits: TestCommit[] = [{ id: 'merge', parents: ['main-0', 'topic-0'] }];
    for (const branch of ['main', 'topic']) {
      for (let index = 0; index < length; index += 1) {
        const parents = [index + 1 < length ? `${branch}-${index + 1}` : 'base'];
        commits.push({
          id: `${branch}-${index}`,
          get parents() {
            ancestryReads += 1;
            return parents;
          },
        });
      }
    }
    commits.push({ id: 'base', parents: [] });
    const projection = buildCollapsedHistory(commits, new Set(['merge']));
    expect(projection.hiddenCommitIds).toEqual(
      new Set(Array.from({ length }, (_, index) => `topic-${index}`)),
    );
    expect(projection.graphCommits[0]?.parents).toEqual(['main-0', 'base']);
    // Count data visits rather than using a noisy wall-clock assertion in the ordinary test suite.
    expect(ancestryReads).toBeLessThan(length * 20);
  });

  it('matches complete ancestry sets for nested, octopus, decorated and partially loaded histories', () => {
    for (let seed = 1; seed <= 12; seed += 1) {
      let state = seed;
      const random = () => {
        state = (Math.imul(state, 1_664_525) + 1_013_904_223) >>> 0;
        return state / 2 ** 32;
      };
      const created: TestCommit[] = [];
      for (let index = 1; index <= 80; index += 1) {
        const parents: number[] = [];
        if (index > 1 && random() > 0.1) {
          const count = random() < 0.35 ? 3 : 1;
          for (let parent = 0; parent < count; parent += 1)
            parents.push(1 + Math.floor(random() * (index - 1)));
        }
        created.unshift({ ...commit(index, ...parents), ...(random() < 0.1 ? { decorations: [{}] } : {}) });
      }
      for (const count of [30, 80]) {
        const commits = created.slice(0, count);
        const records = new Map(commits.map((entry) => [entry.id, entry]));
        const ancestry = (start: readonly string[]) => {
          const reached = new Set<string>();
          const pending = [...start];
          while (pending.length) {
            const current = pending.pop()!;
            if (reached.has(current)) continue;
            reached.add(current);
            pending.push(...(records.get(current)?.parents ?? []));
          }
          return reached;
        };
        const merges = commits.filter((entry) => new Set(entry.parents).size > 1);
        for (const allCollapsed of [false, true]) {
          const collapsed = new Set(
            merges.filter((_entry, index) => allCollapsed || index % 2 === 0).map((entry) => entry.id),
          );
          const retained = new Set([commits[5]!.id]);
          const protectedIds = new Set([
            ...retained,
            ...merges.map((entry) => entry.id),
            ...commits.filter((entry) => entry.decorations?.length).map((entry) => entry.id),
          ]);
          const hidden = new Set<string>();
          for (const merge of merges) {
            const main = ancestry([merge.parents[0]!]);
            const secondary = ancestry(merge.parents.slice(1));
            for (const member of secondary) {
              if (main.has(member)) continue;
              if (collapsed.has(merge.id)) hidden.add(member);
              else protectedIds.add(member);
            }
          }
          const expected = new Set(
            commits
              .filter((entry) => hidden.has(entry.id) && !protectedIds.has(entry.id))
              .map((entry) => entry.id),
          );
          const projection = buildCollapsedHistory(commits, collapsed, retained);
          expect(projection.hiddenCommitIds, `seed ${seed}, count ${count}`).toEqual(expected);
          expect(projection.commits).toEqual(commits.filter((entry) => !expected.has(entry.id)));
        }
      }
    }
  });

  it('retains the selected secondary commit and its ancestry across paging and collapse', () => {
    const commits = [
      commit(7, 6, 5),
      commit(6, 2),
      commit(5, 4),
      commit(4, 3),
      commit(3, 2),
      commit(2, 1),
      commit(1),
    ];
    for (const count of [3, 5, 7]) {
      const projection = buildCollapsedHistory(commits.slice(0, count), new Set([id(7)]), new Set([id(5)]));
      expect(projection.commits.some((entry) => entry.id === id(5))).toBe(true);
      expect(projection.hiddenCommitIds.has(id(5))).toBe(false);
      if (count === 7) {
        expect(projection.graphCommits.find((entry) => entry.id === id(5))?.parents).toEqual([id(2)]);
        expect(projection.hiddenCommitIds).toEqual(new Set([id(4), id(3)]));
      }
      expect(
        buildHistoryGraph(projection.graphCommits).find((row) => row.commitId === id(7))?.parentLanes,
      ).toHaveLength(2);
    }
  });
  it('hides unique secondary-parent commits and reconnects the branch at its merge base', () => {
    const commits = [commit(6, 5), commit(5, 4, 3), commit(4, 2), commit(3, 2), commit(2, 1), commit(1)];
    const projection = buildCollapsedHistory(commits, new Set([id(5)]));

    expect(projection.commits.map((candidate) => candidate.id)).toEqual([id(6), id(5), id(4), id(2), id(1)]);
    expect(projection.hiddenCommitIds).toEqual(new Set([id(3)]));
    expect(projection.hiddenByMerge.get(id(3))).toEqual([id(5)]);
    expect(projection.hiddenCounts.get(id(5))).toBe(1);
    expect(projection.graphCommits[1]).toMatchObject({
      id: id(5),
      parents: [id(4), id(2)],
      merge: true,
      collapsed: true,
      collapsedParentCount: 1,
    });
    expect(buildHistoryGraph(projection.graphCommits)[1]).toMatchObject({
      merge: true,
      collapsed: true,
      parentLanes: [0, 1],
    });
  });

  it('keeps merge tips and referenced branch tips available as expansion handles', () => {
    const commits: TestCommit[] = [
      commit(8, 7, 6),
      commit(7, 5),
      commit(6, 5, 4),
      commit(5, 3),
      { ...commit(4, 3), decorations: [{}] },
      commit(3),
    ];
    const projection = buildCollapsedHistory(commits, new Set([id(8), id(6)]));

    expect(projection.commits.map((candidate) => candidate.id)).toEqual([
      id(8),
      id(7),
      id(6),
      id(5),
      id(4),
      id(3),
    ]);
    expect(projection.hiddenCommitIds.size).toBe(0);
    expect(projection.graphCommits.find((candidate) => candidate.id === id(8))).toMatchObject({
      merge: true,
      collapsed: true,
    });
  });

  it('does not hide a branch commit when another merge is expanded', () => {
    const commits = [commit(8, 7, 6), commit(7, 5), commit(6, 5, 4), commit(5, 3), commit(4, 3), commit(3)];
    const projection = buildCollapsedHistory(commits, new Set([id(8)]));

    expect(projection.commits.map((candidate) => candidate.id)).toEqual([
      id(8),
      id(7),
      id(6),
      id(5),
      id(4),
      id(3),
    ]);
    expect(projection.hiddenCommitIds).toEqual(new Set());
  });

  it('filters stale collapse IDs and leaves an expanded projection unchanged', () => {
    const commits = [commit(4, 3, 2), commit(3, 1), commit(2, 1), commit(1)];
    const projection = buildCollapsedHistory(commits, new Set([id(1), 'not-a-commit']));

    expect(getMergeCommitIds(commits)).toEqual([id(4)]);
    expect(projection.collapsedMergeIds).toEqual(new Set());
    expect(projection.commits).toEqual(commits);
    expect(projection.graphCommits.map((candidate) => candidate.parents)).toEqual(
      commits.map((candidate) => candidate.parents),
    );
  });

  it('keeps the leading graph rows stable when a later page supplies the merge base', () => {
    const commits: TestCommit[] = [
      commit(6, 5),
      commit(5, 4, 3),
      commit(4, 2),
      { ...commit(3, 2), decorations: [{}] },
      commit(2, 1),
      commit(1),
    ];
    const collapsed = new Set([id(5)]);
    const prefix = buildCollapsedHistory(commits.slice(0, 4), collapsed);
    const complete = buildCollapsedHistory(commits, collapsed);

    expect(buildHistoryGraph(prefix.graphCommits)).toEqual(
      buildHistoryGraph(complete.graphCommits).slice(0, prefix.commits.length),
    );
  });
});

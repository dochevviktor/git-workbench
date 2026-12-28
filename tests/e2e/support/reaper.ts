/**
 * Stops the processes of one {@link ProcessGroup} when its owner ends without stopping them.
 *
 *   node reaper.ts <owner process id> <file with "<process id> <start time>" lines>
 *
 * The owner removes the file when it stops its processes itself; then there is nothing to do. This
 * process is detached from the owner so that it outlives a killed test worker. It only ever signals
 * the process ids the owner wrote down, and their descendants.
 */

import { existsSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { dirname } from 'node:path';

const [ownerArgument, file] = process.argv.slice(2);
const owner = Number(ownerArgument);

function alive(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch {
    return false;
  }
}

function startTimeOf(pid: number): string {
  try {
    const stat = readFileSync(`/proc/${pid}/stat`, 'utf8');
    return stat.slice(stat.lastIndexOf(')') + 2).split(' ')[19] ?? '';
  } catch {
    return '';
  }
}

function childrenOf(pid: number): number[] {
  try {
    return readdirSync(`/proc/${pid}/task`)
      .flatMap((task) => readFileSync(`/proc/${pid}/task/${task}/children`, 'utf8').trim().split(/\s+/u))
      .filter(Boolean)
      .map(Number);
  } catch {
    return [];
  }
}

function withDescendants(pid: number): number[] {
  return [pid, ...childrenOf(pid).flatMap(withDescendants)];
}

function signal(pids: readonly number[], name: NodeJS.Signals): void {
  for (const pid of pids) {
    try {
      process.kill(pid, name);
    } catch {
      // Already gone.
    }
  }
}

const sleep = (milliseconds: number) => new Promise<void>((done) => setTimeout(done, milliseconds));

if (!Number.isInteger(owner) || owner <= 1 || !file) process.exit(2);
while (alive(owner) && existsSync(file)) await sleep(500);
if (existsSync(file)) {
  // A process id is only signalled while it still names the process that was written down.
  const recorded = readFileSync(file, 'utf8')
    .split('\n')
    .map((line) => line.split(' '))
    .filter(([pid, started]) => Number(pid) > 1 && started && startTimeOf(Number(pid)) === started)
    .map(([pid]) => Number(pid));
  const all = [...new Set(recorded.flatMap(withDescendants))].reverse();
  signal(all, 'SIGTERM');
  for (let waited = 0; waited < 5000 && all.some(alive); waited += 100) await sleep(100);
  signal(all.filter(alive), 'SIGKILL');
  rmSync(dirname(file), { recursive: true, force: true });
}

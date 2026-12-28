import { existsSync, readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { describe, expect, it } from 'vitest';
import type { z } from 'zod';
import * as ai from '../../src/common/ipc/ai';
import * as contracts from '../../src/common/ipc/contracts';
import * as customCommands from '../../src/common/ipc/custom-commands';
import * as externalTools from '../../src/common/ipc/external-tools';
import * as hosting from '../../src/common/ipc/hosting';
import * as lfs from '../../src/common/ipc/lfs';
import * as settings from '../../src/common/ipc/settings';
import * as statistics from '../../src/common/ipc/statistics';
import * as workspaces from '../../src/common/ipc/workspaces';

/**
 * Keeps the Rust backend and the shared zod contract in agreement.
 *
 * The Rust tests record real values when `GW_CONTRACT_SAMPLES` names a directory: a value with the
 * name of the schema it must satisfy, or a routed request with its channel, input and output. Each
 * one is parsed here with the same schema the renderer uses at run time.
 *
 *   GW_CONTRACT_SAMPLES="$PWD/target/contract-samples" cargo test --manifest-path src-tauri/Cargo.toml --workspace
 *   GW_CONTRACT_SAMPLES="$PWD/target/contract-samples" npx vitest run --config vitest.contract.config.ts
 */
const directory = process.env.GW_CONTRACT_SAMPLES;

interface NamedSample {
  readonly schema: string;
  readonly value: unknown;
}
interface RoutedSample {
  readonly channel: string;
  readonly input?: unknown;
  readonly output: unknown;
}
type Sample = NamedSample | RoutedSample;

const schemas = new Map<string, z.ZodType>();
for (const module of [
  contracts,
  ai,
  customCommands,
  externalTools,
  hosting,
  lfs,
  settings,
  statistics,
  workspaces,
]) {
  for (const [name, value] of Object.entries(module)) {
    if (name.endsWith('Schema') && typeof (value as { safeParse?: unknown }).safeParse === 'function') {
      schemas.set(name, value as z.ZodType);
    }
  }
}
const requests = new Map(Object.values(contracts.requests).map((request) => [request.channel, request]));
// Keyed by plain strings: a recorded sample names its channel as text, which may be no event at all.
const events = new Map<string, (typeof contracts.events)[keyof typeof contracts.events]>(
  Object.values(contracts.events).map((event) => [event.channel, event]),
);

function readSamples(): Sample[] {
  if (!directory || !existsSync(directory)) return [];
  return readdirSync(directory)
    .filter((name) => name.endsWith('.jsonl'))
    .flatMap((name) => readFileSync(join(directory, name), 'utf8').split('\n'))
    .filter((line) => line.trim() !== '')
    .map((line) => JSON.parse(line) as Sample);
}

function issues(schema: z.ZodType, value: unknown): string | null {
  const result = schema.safeParse(value);
  if (result.success) return null;
  return result.error.issues
    .slice(0, 5)
    .map((issue) => `${issue.path.join('.') || '<root>'}: ${issue.message}`)
    .join('; ');
}

describe('Rust backend contract samples', () => {
  const samples = readSamples();

  it.skipIf(!directory)('finds recorded samples', () => {
    expect(samples.length).toBeGreaterThan(0);
  });

  it.skipIf(samples.length === 0)('satisfies the schema every sample names', () => {
    const failures: string[] = [];
    for (const sample of samples) {
      if ('schema' in sample) {
        const schema = schemas.get(sample.schema);
        if (!schema) failures.push(`${sample.schema}: no exported schema has this name`);
        else {
          const problem = issues(schema, sample.value);
          if (problem)
            failures.push(`${sample.schema}: ${problem}\n    ${JSON.stringify(sample.value).slice(0, 400)}`);
        }
        continue;
      }
      const event = events.get(sample.channel);
      if (event) {
        const problem = issues(event.payload, sample.output);
        if (problem) failures.push(`${sample.channel} event: ${problem}`);
        continue;
      }
      const request = requests.get(sample.channel);
      if (!request) {
        failures.push(`${sample.channel}: not a contract channel`);
        continue;
      }
      const input = issues(request.input, sample.input);
      if (input)
        failures.push(`${sample.channel} input: ${input}\n    ${JSON.stringify(sample.input).slice(0, 400)}`);
      const output = issues(request.output, sample.output);
      if (output)
        failures.push(
          `${sample.channel} output: ${output}\n    ${JSON.stringify(sample.output).slice(0, 400)}`,
        );
    }
    expect(failures.slice(0, 40)).toEqual([]);
  });

  it('lists the same channels as the Rust router', () => {
    const rust = readFileSync(join(__dirname, '../../src-tauri/crates/core/src/ipc/channels.rs'), 'utf8');
    const declared = [...rust.matchAll(/^pub const (EVENT_)?[A-Z0-9_]+: &str = "([^"]+)";$/gmu)];
    const rustRequests = declared.filter((match) => !match[1]).map((match) => match[2]);
    const rustEvents = declared.filter((match) => match[1]).map((match) => match[2]);
    expect(rustRequests).toEqual([...requests.keys()]);
    expect(rustEvents.sort()).toEqual([...events.keys()].sort());
  });
});

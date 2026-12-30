import { describe, expect, it } from 'vitest';
import type { z } from 'zod';
import { aiConfigureSchema, aiPreviewRequestSchema } from '../../src/common/ipc/ai';
import {
  repositoryCommitDetailsRequestSchema,
  repositoryHistoryRequestSchema,
  repositoryImageSideSchema,
  repositoryLeanActionSchema,
  repositoryManagerActionSchema,
  repositoryPatchApplyRequestSchema,
  repositoryPushPreviewRequestSchema,
  repositoryPushPreviewSchema,
  repositoryRevisionTreeRequestSchema,
  repositorySigningSettingsRequestSchema,
  repositoryVerifySignatureRequestSchema,
  requests,
} from '../../src/common/ipc/contracts';
import { customSaveSchema } from '../../src/common/ipc/custom-commands';
import { externalToolRunSchema } from '../../src/common/ipc/external-tools';
import {
  hostingActivityRequestSchema,
  hostingConnectRequestSchema,
  hostingRepositoriesRequestSchema,
} from '../../src/common/ipc/hosting';
import { issueRuleSchema, saveGitSettingsSchema } from '../../src/common/ipc/settings';
import { statisticsRequestSchema } from '../../src/common/ipc/statistics';

/**
 * The renderer's side of the contract: what it refuses to send, whatever the backend would do.
 * Each check starts from one request that is accepted, so that a refusal can only come from the
 * change that is named; a change to `undefined` leaves the field out.
 */
const id = `repo-${'a'.repeat(64)}`;
const oid = 'a'.repeat(40);
const digest = 'a'.repeat(64);
const uuid = '3f2b8c1e-5d4a-4b6c-9e7f-1a2b3c4d5e6f';

function refuses(schema: z.ZodType, valid: Record<string, unknown>, ...changes: Record<string, unknown>[]) {
  expect(schema.safeParse(valid).error, JSON.stringify(valid)).toBeUndefined();
  for (const change of changes) {
    const request = Object.fromEntries(
      Object.entries({ ...valid, ...change }).filter(([, value]) => value !== undefined),
    );
    expect(schema.safeParse(request).success, JSON.stringify(change)).toBe(false);
  }
}

describe('repository requests', () => {
  it('names commits by object ID and paths inside the repository, never a URL', () => {
    refuses(
      repositoryCommitDetailsRequestSchema,
      { id, commitId: oid, tab: 'changes', path: 'src/file.ts', theme: 'dark' },
      { path: '../secret' },
      { url: 'https://example.invalid' },
      { commitId: 'HEAD~1' },
    );
  });

  it('bounds history searches to known fields and scopes and anchors to object IDs', () => {
    const filter = { kind: 'commit-search', query: 'hello', field: 'author', scope: 'current-branch' };
    const request = { id, offset: 0, limit: 100, filter, anchor: { kind: 'commit', commitId: oid } };
    refuses(
      repositoryHistoryRequestSchema,
      request,
      { filter: { ...filter, field: '--exec' } },
      { filter: { ...filter, scope: '--all' } },
      { filter: { ...filter, query: 'hello\0there' } },
      { anchor: { kind: 'commit', commitId: 'HEAD;touch file' } },
    );
    refuses(repositoryHistoryRequestSchema, { id, offset: 0, limit: 100, mode: 'reflog' }, { mode: 'lost' });
  });

  it('refuses impossible folder offsets, dates and limits', () => {
    refuses(
      repositoryRevisionTreeRequestSchema,
      { id, commitId: oid, path: '', offset: 100 },
      { offset: -1 },
      { offset: 0.5 },
      { offset: 1_000_001 },
    );
    refuses(
      statisticsRequestSchema,
      { id, readId: uuid, from: '2025-02-01', to: '2025-03-01', refresh: false, limitScale: 2 },
      { from: '2025-02-30' },
      { from: '2025-03-01', to: '2025-02-01' },
      { limitScale: 1000 },
    );
  });

  it('carries no Git arguments, patch text or program with an action', () => {
    refuses(
      repositoryLeanActionSchema,
      { id, kind: 'sync', base: 'main', snapshot: digest },
      { args: ['reset', '--hard'] },
      { name: 'bad' },
      { kind: 'start' },
      { base: '--all' },
    );
    refuses(
      repositoryPatchApplyRequestSchema,
      { id, token: uuid },
      { content: 'patch' },
      { args: ['--unsafe-paths'] },
    );
    refuses(
      externalToolRunSchema,
      {
        repositoryId: id,
        tool: { id: uuid, revision: uuid },
        target: { kind: 'working', path: 'file', line: 1 },
      },
      { target: { kind: 'working', path: '../escape', line: 1 } },
      { executable: '/bin/sh' },
    );
    refuses(requests.runCustomCommand.input, { token: uuid }, { script: 'evil' });
    const definition = {
      name: 'Test',
      target: 'repository',
      fields: [],
      action: { kind: 'process', executable: 'git', args: ['status'] },
    };
    refuses(
      customSaveSchema,
      { definition, enabled: true },
      { definition: { ...definition, action: { ...definition.action, args: ['a\0b'] } } },
    );
  });

  it('checks push reviews and signing requests', () => {
    refuses(
      repositoryPushPreviewRequestSchema,
      {
        id,
        remote: 'origin',
        targets: [{ fullName: 'refs/heads/main', remoteBranch: 'main' }],
        tags: false,
      },
      { id: 'repo' },
      { targets: [] },
    );
    expect(repositoryPushPreviewSchema.safeParse({ token: 'fake' }).success).toBe(false);
    refuses(
      repositorySigningSettingsRequestSchema,
      { id, key: oid, snapshot: digest },
      { key: '--exec=bad' },
    );
    refuses(
      repositoryVerifySignatureRequestSchema,
      { id, objectId: oid, kind: 'commit' },
      { objectId: 'HEAD^{commit}' },
    );
  });

  it('takes images only as bounded raster data', () => {
    refuses(
      repositoryImageSideSchema,
      { state: 'ready', mime: 'image/png', width: 1, height: 1, base64: 'AAAA' },
      { mime: 'text/html' },
      { width: 8192, height: 8192 },
      { base64: 'file:///etc/passwd' },
    );
  });
});

describe('application requests', () => {
  it('names saved entries by ID and refuses fields it does not know', () => {
    refuses(
      repositoryManagerActionSchema,
      { kind: 'add-group', name: 'Work', parentId: null },
      { command: 'git init' },
    );
    refuses(repositoryManagerActionSchema, { kind: 'remove-group', id: uuid }, { id: '../../etc' });
    refuses(requests.openWorkspace.input, { id: 'default', newWindow: true }, { id: '../arbitrary' });
    refuses(requests.editWorkspace.input, { kind: 'create', name: 'Work', revision: 0 }, { name: '' });
  });

  it('keeps line breaks out of an identity and issue links on a fixed HTTPS host', () => {
    refuses(
      saveGitSettingsSchema,
      { id, snapshot: digest, name: 'Name', email: 'a@example.test', issueRule: null },
      { name: 'Bad\nName' },
      { email: 'invalid' },
    );
    refuses(
      issueRuleSchema,
      { prefix: 'BUG-', url: 'https://example.test/issues/{id}' },
      { url: 'javascript:alert(1)' },
      { url: 'https://user:secret@example.test/{id}' },
      { url: 'https://{id}.test/' },
      { url: 'https://example.test/' },
    );
  });

  it('sends no credential, prompt or range the AI settings do not have', () => {
    refuses(
      aiConfigureSchema,
      { model: 'test' },
      { apiKey: 'secret' },
      { provider: 'generic-shell' },
      { commitPrompt: 'x'.repeat(3001) },
    );
    const range = { kind: 'range', base: 'refs/heads/main', head: 'refs/heads/topic', mergeBase: false };
    refuses(
      aiPreviewRequestSchema,
      { id, target: range },
      { key: 'secret' },
      { target: { ...range, base: '--help' } },
    );
  });

  it('connects an account only with the fields and the kind of address its provider has', () => {
    const token = 'synthetic_token_value';
    refuses(
      hostingConnectRequestSchema,
      { provider: 'github', token, remember: false },
      { provider: undefined },
      { path: '/etc/passwd' },
      { origin: 'https://evil.example' },
      { serverUrl: 'https://other.example' },
    );
    refuses(
      hostingConnectRequestSchema,
      { provider: 'gitlab', token, remember: false },
      { token: 'private\nvalue' },
    );
    refuses(
      hostingConnectRequestSchema,
      { provider: 'bitbucket', token, username: 'email@example.test', remember: false },
      { username: undefined },
    );
    refuses(
      hostingConnectRequestSchema,
      { provider: 'gitea', serverUrl: 'https://git.example', token, remember: false },
      { serverUrl: undefined },
      { serverUrl: 'http://git.example' },
      { serverUrl: 'https://user:secret@git.example' },
      { serverUrl: 'https://git.example?token=private' },
      { serverUrl: 'https://git.example/#fragment' },
      { serverUrl: 'https://git.example/../other' },
      { serverUrl: 'file:///etc/passwd' },
    );
    refuses(hostingRepositoriesRequestSchema, { accountId: 'github-42', page: 1 }, { page: -1 });
    refuses(
      hostingActivityRequestSchema,
      {
        accountId: 'x',
        repositoryId: '12',
        kind: 'issues',
        page: 10,
        state: 'all',
        author: '',
        assignee: '',
        text: '',
      },
      { page: 11 },
    );
  });
});

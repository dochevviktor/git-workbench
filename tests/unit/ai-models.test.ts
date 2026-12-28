import { afterEach, describe, expect, it, vi } from 'vitest';
import { AiService } from '../../src/backend/ai/ai-service';
import { OllamaProvider } from '../../src/backend/ai/ollama-provider';
import { canInvokeInspector } from '../../src/backend/electron/commit-inspector-policy';
import { createDesktopApi } from '../../src/frontend/react/bridge/create-desktop-api';
import { aiModelsLimit } from '../../src/common/ipc/ai';
import { requests } from '../../src/common/ipc/contracts';

afterEach(() => {
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

const request = { provider: 'ollama' as const };
const signal = () => new AbortController().signal;

describe('Ollama model discovery', () => {
  it('uses only the fixed loopback catalogue and returns sorted distinct local names', async () => {
    const transport = vi.fn<typeof fetch>().mockResolvedValue(
      Response.json({
        models: [
          { name: 'zeta:latest', model: 'zeta:latest', details: { family: 'llama' } },
          { name: 'alpha:7b' },
          { name: 'zeta:latest' },
          { name: 'remote-cloud:latest' },
          { name: 'remote:cloud' },
          { name: 'remote:CLOUD:latest' },
          { name: 'alias', model: 'remote-cloud:latest' },
          { name: 'alias-with-host', remote_host: 'https://remote.example' },
          { name: 'alias-with-model', remote_model: 'remote' },
        ],
      }),
    );
    const abort = signal();
    expect(await new OllamaProvider(transport).listModels(abort)).toEqual(['alpha:7b', 'zeta:latest']);
    expect(transport).toHaveBeenCalledExactlyOnceWith('http://127.0.0.1:11434/api/tags', {
      method: 'GET',
      redirect: 'error',
      signal: abort,
    });
  });

  it('accepts a reachable server with no installed models', async () => {
    const transport = vi.fn<typeof fetch>().mockResolvedValue(Response.json({ models: [] }));
    expect(await new OllamaProvider(transport).listModels(signal())).toEqual([]);
  });

  it.each([
    {},
    { models: null },
    { models: [{ model: 'missing-name' }] },
    { models: [{ name: 'invalid name' }] },
    { models: [{ name: 'a'.repeat(129) }] },
    { models: [{ name: 'local', remote_host: true }] },
    { models: Array.from({ length: aiModelsLimit + 1 }, () => ({ name: 'local' })) },
  ])('rejects malformed and excessive catalogues without exposing response data', async (body) => {
    const transport = vi.fn<typeof fetch>().mockResolvedValue(Response.json(body));
    await expect(new OllamaProvider(transport).listModels(signal())).rejects.toThrow(
      'Ollama models could not be loaded. Start the local server on port 11434 and try again.',
    );
  });

  it('bounds streamed response bytes and cancels the reader on overflow', async () => {
    const cancel = vi.fn();
    const transport = vi.fn<typeof fetch>().mockResolvedValue(
      new Response(
        new ReadableStream<Uint8Array>({
          start(controller) {
            controller.enqueue(new Uint8Array(512 * 1024 + 1));
          },
          cancel,
        }),
      ),
    );
    await expect(new OllamaProvider(transport).listModels(signal())).rejects.toThrow(
      'Ollama models could not be loaded',
    );
    expect(cancel).toHaveBeenCalledOnce();
  });

  it.each([302, 404, 500])('discards an unsuccessful HTTP %s response', async (status) => {
    const response = new Response('private server diagnostics', { status });
    const cancel = vi.spyOn(response.body!, 'cancel');
    const transport = vi.fn<typeof fetch>().mockResolvedValue(response);
    await expect(new OllamaProvider(transport).listModels(signal())).rejects.toThrow(
      'Ollama models could not be loaded',
    );
    expect(cancel).toHaveBeenCalledOnce();
  });

  it('sanitizes malformed JSON and transport errors', async () => {
    const transport = vi
      .fn<typeof fetch>()
      .mockResolvedValueOnce(new Response('private malformed JSON'))
      .mockRejectedValueOnce(new Error('private network details'));
    const provider = new OllamaProvider(transport);
    for (let attempt = 0; attempt < 2; attempt++)
      await expect(provider.listModels(signal())).rejects.toThrow(
        'Ollama models could not be loaded. Start the local server on port 11434 and try again.',
      );
  });
});

describe('AI discovery lifecycle and IPC boundary', () => {
  it('discovers before activation and preserves current configuration and enabled state', async () => {
    const local = { generate: vi.fn(), listModels: vi.fn(async () => ['local:latest']) };
    const service = new AiService(undefined, { local });
    const initial = service.settings();
    expect(await service.listModels(1, request)).toEqual({ models: ['local:latest'] });
    expect(service.settings()).toEqual(initial);
    await service.configure(1, { provider: 'ollama', model: 'saved:7b' }, async () => null);
    const configured = service.settings();
    await service.listModels(1, request);
    expect(service.settings()).toEqual(configured);
    expect(local.generate).not.toHaveBeenCalled();
    service.disable();
  });

  it('does not fall back to live transport for injected generation-only providers', async () => {
    const fetch = vi.fn();
    vi.stubGlobal('fetch', fetch);
    const service = new AiService(undefined, { local: { generate: vi.fn() } });
    await expect(service.listModels(1, request)).rejects.toThrow('cannot list models');
    expect(fetch).not.toHaveBeenCalled();
  });

  it('rejects an unsupported provider or privileged input before invoking discovery', async () => {
    const local = { generate: vi.fn(), listModels: vi.fn() };
    const service = new AiService(undefined, { local });
    await expect(service.listModels(1, { provider: 'openai' } as never)).rejects.toThrow();
    await expect(
      service.listModels(1, { ...request, url: 'https://remote.example' } as never),
    ).rejects.toThrow();
    expect(local.listModels).not.toHaveBeenCalled();
  });

  it.each(['owner', 'disable'] as const)(
    'cancels on %s and waits for request cleanup on shutdown',
    async (kind) => {
      let finish!: (value: string[]) => void;
      let activeSignal!: AbortSignal;
      const local = {
        generate: vi.fn(),
        listModels: vi.fn(
          (abort: AbortSignal) =>
            new Promise<string[]>((resolve) => {
              activeSignal = abort;
              finish = resolve;
            }),
        ),
      };
      const service = new AiService(undefined, { local });
      const discovery = expect(service.listModels(1, request)).rejects.toThrow('cancelled');
      service.cancel(2);
      service.cancel(1, 'unrelated-repository');
      expect(activeSignal.aborted).toBe(false);
      if (kind === 'owner') service.cancel(1);
      else service.disable();
      expect(activeSignal.aborted).toBe(true);
      const settled = vi.fn();
      const draining = service.settled().then(settled);
      await Promise.resolve();
      expect(settled).not.toHaveBeenCalled();
      finish(['late-result']);
      await discovery;
      await draining;
      expect(settled).toHaveBeenCalledOnce();
    },
  );

  it('times out a stalled catalogue request after ten seconds', async () => {
    vi.useFakeTimers();
    const transport = vi.fn<typeof fetch>(
      (_url, init) =>
        new Promise((_resolve, reject) => {
          init?.signal?.addEventListener('abort', () => reject(new Error('private abort details')));
        }),
    );
    const service = new AiService(undefined, { local: new OllamaProvider(transport) });
    const discovery = expect(service.listModels(1, request)).rejects.toThrow('cancelled or timed out');
    await vi.advanceTimersByTimeAsync(10000);
    await discovery;
    await service.settled();
  });

  it('runtime-validates provider results before exposing them to IPC', async () => {
    const local = { generate: vi.fn(), listModels: vi.fn(async () => ['invalid name']) };
    const service = new AiService(undefined, { local });
    await expect(service.listModels(1, request)).rejects.toThrow('Ollama models could not be loaded');
  });

  it('validates preload input and output and denies discovery to inspector windows', async () => {
    const invoke = vi.fn().mockResolvedValue({ ok: true, value: { models: ['local:latest'] } });
    const api = createDesktopApi({ invoke, on: vi.fn(), removeListener: vi.fn() });
    for (const invalid of [{ provider: 'openai' }, { ...request, apiKey: 'secret' }])
      expect(await api.ai.listModels(invalid as never)).toMatchObject({
        ok: false,
        error: { code: 'INVALID_REQUEST' },
      });
    expect(invoke).not.toHaveBeenCalled();
    expect(await api.ai.listModels(request)).toEqual({ ok: true, value: { models: ['local:latest'] } });
    expect(invoke).toHaveBeenCalledExactlyOnceWith('ai:list-models', request);
    for (const value of [
      { models: ['invalid name'] },
      { models: Array.from({ length: aiModelsLimit + 1 }, () => 'local') },
      { models: ['local'], credential: 'secret' },
    ]) {
      invoke.mockResolvedValueOnce({ ok: true, value });
      expect(await api.ai.listModels(request)).toMatchObject({
        ok: false,
        error: { code: 'INTERNAL_ERROR' },
      });
    }
    for (const kind of ['commit-details', 'file-history', 'blame'] as const)
      expect(canInvokeInspector(kind, requests.listAiModels.channel, request)).toBe(false);
  });
});

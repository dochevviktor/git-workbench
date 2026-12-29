/**
 * The network as a test scripts it: what the Electron tests did by replacing `fetch` in the main
 * process.
 *
 * ```ts
 * const http = await fakeHttp(app, ({ url }) => {
 *   if (url.href === 'https://api.github.com/user') return Response.json({ id: 42, login: 'example' });
 *   throw new Error('Unexpected request');
 * });
 * ```
 *
 * The backend of the test build sends every HTTP request to a loopback server of the test
 * (`http.route` of the control channel, `src-tauri/src/e2e/http.rs`). The server names the origin a
 * request was meant for, so the function of the test sees the address the application asked for. It
 * runs in the test's own process: it can use the test's variables and change its mind later.
 *
 * A function that throws, or answers with something that is not a response, looks to the application
 * like a connection that broke, as a rejected `fetch` did.
 */

import { createServer } from 'node:http';
import type { IncomingMessage, ServerResponse } from 'node:http';
import type { ControlConnection } from './control.ts';

/** Carries the origin a redirected request was meant for (`src-tauri/src/e2e/http.rs`). */
const originHeader = 'x-git-workbench-e2e-origin';

export interface FakeHttpRequest {
  /** The address the application asked for, with its real origin. */
  readonly url: URL;
  readonly method: string;
  readonly headers: Headers;
  readonly body: string | null;
  /** Aborted when the application gives the request up before it is answered. */
  readonly signal: AbortSignal;
}

export type FakeHttpAnswer = (request: FakeHttpRequest) => Response | Promise<Response>;

/** What was sent, without the headers: they carry the credentials. */
export interface SentHttpRequest {
  readonly url: string;
  readonly method: string;
  readonly body: string | null;
}

export class FakeHttpServer {
  /** Every request in the order it arrived. */
  readonly requests: SentHttpRequest[] = [];
  /** One line per request for the evidence of a failed test: no query, no header, no body. */
  readonly log: string[] = [];
  private answer: FakeHttpAnswer;
  private readonly server = createServer((request, response) => void this.serve(request, response));
  private address = '';

  private constructor(answer: FakeHttpAnswer) {
    this.answer = answer;
  }

  static async start(control: ControlConnection, answer: FakeHttpAnswer): Promise<FakeHttpServer> {
    const fake = new FakeHttpServer(answer);
    await new Promise<void>((done, failed) => {
      fake.server.once('error', failed);
      fake.server.listen(0, '127.0.0.1', done);
    });
    const address = fake.server.address();
    if (!address || typeof address === 'string') throw new Error('The fake HTTP server has no port.');
    fake.address = `http://127.0.0.1:${address.port}`;
    await control.routeHttp(fake.address);
    return fake;
  }

  /** Answers with another function from now on. Requests that are already waiting keep theirs. */
  answerWith(answer: FakeHttpAnswer): void {
    this.answer = answer;
  }

  async close(): Promise<void> {
    const closed = new Promise<void>((done) => this.server.close(() => done()));
    this.server.closeAllConnections();
    await closed;
  }

  private async serve(incoming: IncomingMessage, outgoing: ServerResponse): Promise<void> {
    const given = new AbortController();
    outgoing.once('close', () => {
      if (!outgoing.writableFinished) given.abort();
    });
    const chunks: Buffer[] = [];
    try {
      for await (const chunk of incoming) chunks.push(chunk as Buffer);
    } catch {
      return;
    }
    const headers = new Headers();
    for (const [name, value] of Object.entries(incoming.headers))
      if (name !== originHeader && value !== undefined)
        headers.set(name, Array.isArray(value) ? value.join(', ') : value);
    const origin = incoming.headers[originHeader];
    const url = new URL(incoming.url ?? '/', typeof origin === 'string' ? origin : this.address);
    const method = incoming.method ?? 'GET';
    const body = chunks.length ? Buffer.concat(chunks).toString('utf8') : null;
    this.requests.push({ url: url.href, method, body });
    const line = `${method} ${url.origin}${url.pathname}`;
    try {
      const response = await this.answer({ url, method, headers, body, signal: given.signal });
      const content = Buffer.from(await response.arrayBuffer());
      if (given.signal.aborted) {
        this.log.push(`${line} given up by the application`);
        return;
      }
      this.log.push(`${line} ${response.status}`);
      outgoing.writeHead(response.status, Object.fromEntries(response.headers));
      outgoing.end(content);
    } catch (error) {
      this.log.push(
        given.signal.aborted
          ? `${line} given up by the application`
          : `${line} refused by the test: ${error instanceof Error ? error.message : String(error)}`,
      );
      outgoing.destroy();
    }
  }
}

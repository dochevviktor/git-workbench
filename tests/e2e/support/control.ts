/**
 * The test's end of the control channel of a test build (`src-tauri/src/e2e/`).
 *
 * The test listens on a loopback port and gives the application the address and a random token in
 * its environment. The application connects and presents the token; only then is it the one this
 * test started. Requests are one JSON line each and are answered in order.
 */

import { randomBytes } from 'node:crypto';
import { createServer } from 'node:net';
import type { Server, Socket } from 'node:net';

/** What a build with the `e2e` feature calls itself. A release binary must not contain this text. */
export const controlMarker = 'git-workbench-e2e-control';

export interface WindowInfo {
  label: string;
  ownerId: number;
  kind: 'main' | 'inspector';
  inspector: 'commit-details' | 'file-history' | 'blame' | null;
  workspaceId: string | null;
  parent: number | null;
  loaded: boolean;
  zoomFactor: number;
  open: boolean;
  title?: string | null;
  visible?: boolean | null;
  focused?: boolean | null;
  maximized?: boolean | null;
  minimized?: boolean | null;
  fullscreen?: boolean | null;
  decorated?: boolean | null;
  scaleFactor?: number;
  position?: { x: number; y: number } | null;
  innerSize?: { width: number; height: number } | null;
  outerSize?: { width: number; height: number } | null;
  url?: string | null;
}

export type DialogAnswer =
  { paths: string[] } | { path: string | null } | { confirm: boolean } | { error: string };

export interface DialogRule {
  kind: 'open' | 'save' | 'message';
  /** Answers only dialogs whose title contains this. */
  titleIncludes?: string;
  /** Answers only message boxes whose message or detail contains this. */
  messageIncludes?: string;
  /** The rule answers one dialog and is gone. */
  once?: boolean;
  answer: DialogAnswer;
}

export interface AskedDialog {
  sequence: number;
  kind: 'open' | 'save' | 'message';
  ownerId: number;
  title: string;
  request: Record<string, unknown>;
  /** `false`: no rule matched, so a picker was cancelled and a message box declined. */
  scripted: boolean;
  answer: Record<string, unknown>;
}

export interface OpenedTarget {
  sequence: number;
  kind: 'external' | 'path';
  target: string;
  opened: boolean;
}

export interface ControlHello {
  pid: number;
  protocol: number;
}

interface Pending {
  done: (value: unknown) => void;
  failed: (error: Error) => void;
  command: string;
}

/** A listener that waits for the one application the test starts with its address and token. */
export class ControlListener {
  readonly token = randomBytes(16).toString('hex');
  private readonly server: Server;
  private readonly connection: Promise<ControlConnection>;
  private settle:
    { done: (connection: ControlConnection) => void; failed: (error: Error) => void } | undefined;
  private port = 0;

  private constructor() {
    this.connection = new Promise((done, failed) => {
      this.settle = { done, failed };
    });
    // A test that never awaits the connection must not die of an unhandled rejection.
    this.connection.catch(() => undefined);
    this.server = createServer((socket) => this.greet(socket));
  }

  static async listen(): Promise<ControlListener> {
    const listener = new ControlListener();
    await new Promise<void>((done, failed) => {
      listener.server.once('error', failed);
      // Loopback only: nothing outside this machine can reach the port.
      listener.server.listen(0, '127.0.0.1', done);
    });
    const address = listener.server.address();
    if (!address || typeof address === 'string') throw new Error('The control listener has no port.');
    listener.port = address.port;
    return listener;
  }

  /** What the application needs in its environment to find this listener. */
  environment(): Record<string, string> {
    return {
      GIT_WORKBENCH_E2E_CONTROL: `127.0.0.1:${this.port}`,
      GIT_WORKBENCH_E2E_TOKEN: this.token,
    };
  }

  private greet(socket: Socket): void {
    socket.setNoDelay(true);
    let buffered = '';
    const onData = (chunk: Buffer) => {
      buffered += chunk.toString('utf8');
      const end = buffered.indexOf('\n');
      if (end < 0) {
        if (buffered.length > 4096) socket.destroy();
        return;
      }
      socket.off('data', onData);
      let hello: { hello?: string; token?: string; pid?: number; protocol?: number };
      try {
        hello = JSON.parse(buffered.slice(0, end)) as typeof hello;
      } catch {
        socket.destroy();
        return;
      }
      // Anything that does not present the token is not the application this test started.
      if (hello.hello !== controlMarker || hello.token !== this.token || typeof hello.pid !== 'number') {
        socket.destroy();
        return;
      }
      const connection = new ControlConnection(
        socket,
        { pid: hello.pid, protocol: hello.protocol ?? 0 },
        buffered.slice(end + 1),
      );
      this.settle?.done(connection);
      // One application per listener.
      this.server.close();
    };
    socket.on('data', onData);
    socket.on('error', () => undefined);
  }

  /** The connection of the application, once it has presented the token. */
  async accept(timeoutMs: number): Promise<ControlConnection> {
    let timer: NodeJS.Timeout | undefined;
    const late = new Promise<never>((_, failed) => {
      timer = setTimeout(
        () =>
          failed(
            new Error(
              `The application did not connect to the control channel within ${timeoutMs} ms. Is the binary built with the e2e feature?`,
            ),
          ),
        timeoutMs,
      );
    });
    try {
      return await Promise.race([this.connection, late]);
    } finally {
      clearTimeout(timer);
    }
  }

  close(): void {
    this.settle?.failed(new Error('The control listener was closed.'));
    this.server.close();
  }
}

export class ControlConnection {
  readonly hello: ControlHello;
  private readonly socket: Socket;
  private readonly pending = new Map<number, Pending>();
  private lastId = 0;
  private buffered: string;
  private ended = false;

  constructor(socket: Socket, hello: ControlHello, rest: string) {
    this.socket = socket;
    this.hello = hello;
    this.buffered = rest;
    socket.on('data', (chunk: Buffer) => {
      this.buffered += chunk.toString('utf8');
      this.read();
    });
    const closed = () => this.end(new Error('The application closed the control channel.'));
    socket.on('end', closed);
    socket.on('close', closed);
    socket.on('error', (error) => this.end(error));
    this.read();
  }

  private read(): void {
    for (let end = this.buffered.indexOf('\n'); end >= 0; end = this.buffered.indexOf('\n')) {
      const line = this.buffered.slice(0, end);
      this.buffered = this.buffered.slice(end + 1);
      let answer: { id: number | null; ok: boolean; value?: unknown; error?: string };
      try {
        answer = JSON.parse(line) as typeof answer;
      } catch {
        continue;
      }
      const waiting = answer.id === null ? undefined : this.pending.get(answer.id);
      if (!waiting || answer.id === null) continue;
      this.pending.delete(answer.id);
      if (answer.ok) waiting.done(answer.value);
      else waiting.failed(new Error(`control ${waiting.command}: ${answer.error ?? 'failed'}`));
    }
  }

  private end(error: Error): void {
    if (this.ended) return;
    this.ended = true;
    for (const waiting of this.pending.values())
      waiting.failed(new Error(`control ${waiting.command}: ${error.message}`));
    this.pending.clear();
  }

  get closed(): boolean {
    return this.ended;
  }

  /** Sends one command and waits for its answer. */
  send(command: string, params?: Record<string, unknown>): Promise<unknown> {
    if (this.ended) return Promise.reject(new Error(`control ${command}: the application is gone.`));
    this.lastId += 1;
    const id = this.lastId;
    return new Promise((done, failed) => {
      this.pending.set(id, { done, failed, command });
      this.socket.write(`${JSON.stringify({ id, command, params: params ?? {} })}\n`);
    });
  }

  /** Hangs up. A test build quits when its controller is gone. */
  close(): void {
    this.socket.destroy();
    this.end(new Error('The control channel was closed.'));
  }

  // The commands, by what a test wants from them ---------------------------------------------------

  windows(): Promise<WindowInfo[]> {
    return this.send('windows.list') as Promise<WindowInfo[]>;
  }

  /** Adds rules that answer native dialogs. Without a matching rule a dialog is cancelled. */
  async scriptDialogs(rules: DialogRule[]): Promise<void> {
    await this.send('dialogs.script', { rules });
  }

  dialogsAsked(): Promise<AskedDialog[]> {
    return this.send('dialogs.asked') as Promise<AskedDialog[]>;
  }

  /** Links and folders the application handed to the system (recorded, never opened). */
  opened(): Promise<OpenedTarget[]> {
    return this.send('opened.list') as Promise<OpenedTarget[]>;
  }

  readClipboard(): Promise<string> {
    return this.send('clipboard.read') as Promise<string>;
  }

  async writeClipboard(text: string): Promise<void> {
    await this.send('clipboard.write', { text });
  }

  /** The zoom of a window's page, not remembered by the application. Without a label: the only window. */
  async setZoom(factor: number, label?: string): Promise<void> {
    await this.send('window.set-zoom', { factor, ...(label ? { window: label } : {}) });
  }

  /** Sends backend HTTP to a fake server on loopback, or stops doing so. */
  async routeHttp(server: string | null): Promise<void> {
    await this.send('http.route', { server });
  }
}

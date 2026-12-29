/**
 * The application's side of the credential channel, played by a test: Git is pointed at the shipped
 * binary as its credential helper, and the helper asks this broker instead of a running application.
 * The protocol is that of `src-tauri/crates/core/src/git/credential_helper.rs`.
 */

import { randomBytes } from 'node:crypto';
import { mkdtemp, rm } from 'node:fs/promises';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';

export async function credentialBroker(options: {
  /** The application binary, which is also the helper. */
  readonly executable: string;
  /** The server it answers for, such as `https://github.com`. */
  readonly scope: string;
  readonly username: string;
  readonly password: string;
}) {
  const directory = await mkdtemp(join(tmpdir(), 'gw-credentials-'));
  const socket =
    process.platform === 'win32'
      ? `\\\\.\\pipe\\gw-credentials-${randomBytes(16).toString('hex')}`
      : join(directory, 'socket');
  const nonce = randomBytes(32).toString('hex');
  const requests: { action: string; context: Record<string, string> }[] = [];
  const server = createServer((connection) => {
    let received = '';
    connection.on('error', () => undefined);
    connection.on('data', (chunk: Buffer) => {
      received += chunk.toString('utf8');
      if (!received.includes('\n')) return;
      const request = JSON.parse(received) as {
        nonce: string;
        action: string;
        context: Record<string, string>;
      };
      requests.push({ action: request.action, context: request.context });
      const known = request.nonce === nonce && request.action === 'get';
      connection.end(
        `${JSON.stringify(known ? { username: options.username, password: options.password } : null)}\n`,
      );
    });
  });
  await new Promise<void>((done, failed) => {
    server.once('error', failed);
    server.listen(socket, done);
  });
  const quoted = `'${options.executable.replaceAll("'", "'\\''")}'`;
  return {
    /** For Git, before the command. */
    args: [
      ['-c', `credential.${options.scope}.helper=`],
      ['-c', `credential.${options.scope}.helper=!${quoted} --gw-credential-helper`],
      ['-c', `credential.${options.scope}.useHttpPath=true`],
    ].flat(),
    env: { GW_CREDENTIAL_SOCKET: socket, GW_CREDENTIAL_NONCE: nonce },
    /** What the helper asked. */
    requests,
    close: async () => {
      await new Promise<void>((done) => server.close(() => done()));
      await rm(directory, { recursive: true, force: true });
    },
  };
}

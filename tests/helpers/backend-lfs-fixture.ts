import { join, resolve } from 'node:path';
import { GitRunner } from '../../src/backend/git/runner';
import type { GitRunOptions } from '../../src/backend/git/runner';
import { RepositoryService } from '../../src/backend/repositories/repository-service';
import { lfsFixture } from './lfs-fixture';

/**
 * {@link lfsFixture} with the services of the TypeScript reference backend on its repository, for
 * the tests of that backend. It goes away with `src/backend`.
 */
export async function backendLfsFixture() {
  const fixture = await lfsFixture();
  const logs: string[] = [];
  let credentialsUsed = 0;
  const native = new GitRunner({
    logger: (entry) => logs.push(entry.command),
    credentials: {
      executable: process.execPath,
      helperPath: resolve('src/backend/git/credential-helper.ts'),
      source: {
        available: async () => true,
        scopes: async () => [fixture.origin],
        get: async (context) => {
          if (context.host !== new URL(fixture.origin).host || !context.path.startsWith('org/repo.git'))
            return null;
          credentialsUsed++;
          return { username: 'alice', password: fixture.token };
        },
      },
    },
  });
  const runner = {
    get executable() {
      return native.executable;
    },
    version: () => native.version(),
    run: (args: readonly string[], options: GitRunOptions) =>
      native.run(args, { ...options, env: { ...fixture.env, ...options.env } }),
  };
  const service = new RepositoryService({ storagePath: join(fixture.root, 'recent.json'), runner });
  await service.setAutomaticFetch(false);
  const repository = await service.open(1, fixture.cwd);
  await service.setTrust(1, repository.id, true);
  return {
    ...fixture,
    runner,
    service,
    repository,
    logs,
    credentialsUsed: () => credentialsUsed,
    cleanup: async () => {
      service.dispose();
      await service.settled();
      await fixture.cleanup();
    },
  };
}

import { readFileSync } from 'node:fs';
import { resolve } from 'node:path';
import react from '@vitejs/plugin-react';
import { defineConfig } from 'vite';
import { dependencyNotices } from './scripts/dependency-notices';

/**
 * The renderer build of the Tauri shell: the same document, plugins and output conventions as the
 * renderer section of `electron.vite.config.ts`, written to `out/tauri` so that neither build
 * replaces the other's output.
 */

type ContentSecurityPolicy = Record<string, string | string[]>;

/**
 * The policy lives in `src-tauri/tauri.conf.json`, where Tauri reads the one it sends as a response
 * header. The document's own `<meta>` policy is filled in from the same place, so the two cannot
 * drift apart. A development server sends no header: there the `<meta>` policy is the only one.
 */
function contentSecurityPolicy(development: boolean): string {
  const configuration = JSON.parse(readFileSync(resolve('src-tauri/tauri.conf.json'), 'utf8')) as {
    app: { security: { csp: ContentSecurityPolicy; devCsp: ContentSecurityPolicy } };
  };
  const policy = development ? configuration.app.security.devCsp : configuration.app.security.csp;
  return Object.entries(policy)
    .map(([directive, sources]) => `${directive} ${Array.isArray(sources) ? sources.join(' ') : sources}`)
    .join('; ');
}

export default defineConfig(({ command }) => {
  const policy = contentSecurityPolicy(command === 'serve');
  return {
    root: resolve('src/frontend/react'),
    base: './',
    // Tauri prints its own output next to Vite's.
    clearScreen: false,
    plugins: [
      dependencyNotices(),
      react(),
      {
        name: 'renderer-content-security-policy',
        transformIndexHtml: (html) => html.replace('__APP_CSP__', policy),
      },
    ],
    server: {
      host: '127.0.0.1',
      port: 5173,
      strictPort: true,
      // The Rust workspace and its build output are not part of the renderer.
      watch: { ignored: ['**/src-tauri/**'] },
    },
    build: {
      minify: 'esbuild',
      outDir: resolve('out/tauri'),
      emptyOutDir: true,
      // One chunk on purpose. It is read from the application's own files, and compiling all of it
      // takes about 16 ms; loading the dialogs on demand would save less than their delay costs.
      chunkSizeWarningLimit: 1200,
      rollupOptions: { input: resolve('src/frontend/react/index.html') },
    },
  };
});

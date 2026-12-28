import { defineConfig } from 'vitest/config';

/** Validates values recorded by the Rust backend's tests against the shared zod contract. */
export default defineConfig({
  test: {
    environment: 'node',
    include: ['tests/contract/**/*.test.ts'],
  },
});

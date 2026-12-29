import { defineConfig } from 'vitest/config';

export default defineConfig({
  test: {
    globals: true,
    environment: 'node',
    include: ['src/**/*.test.ts', 'src/**/*.test.mts'],
    exclude: ['src/__tests__/unit.test.ts'],
  },
});

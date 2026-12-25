// Replaces benchmarks/sandbox/providers.ts in the pinned ComputeSDK checkout, so
// the TTI case installs and runs BoxLite alone. See apps/e2e/README.md.
import { randomUUID } from 'node:crypto';
import { boxlite } from '@computesdk/boxlite';
import type { ProviderConfig } from './types.js';

export const providers: ProviderConfig[] = [
  {
    name: 'boxlite',
    requiredEnvVars: ['BOXLITE_API_KEY', 'BOXLITE_API_URL'],
    createCompute: () => {
      // The provider reads BOXLITE_API_KEY and BOXLITE_API_URL itself.
      const compute = boxlite({});
      return {
        sandbox: {
          // The prefix is how sweep.py finds a box that outlived its run.
          create: (options: object) =>
            compute.sandbox.create({ ...options, name: `perf-cloud-${randomUUID()}` }),
        },
      } as ReturnType<ProviderConfig['createCompute']>;
    },
    // Upstream's TTI shape for BoxLite: 1 vCPU (the provider default) and 128 MiB.
    sandboxOptions: { memoryMiB: 128 },
  },
];

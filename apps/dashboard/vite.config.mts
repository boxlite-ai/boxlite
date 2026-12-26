/// <reference types='vitest' />
import { nxCopyAssetsPlugin } from '@nx/vite/plugins/nx-copy-assets.plugin'
import { nxViteTsPaths } from '@nx/vite/plugins/nx-tsconfig-paths.plugin'
import react from '@vitejs/plugin-react'
import fs from 'fs'
import path from 'path'
import { defineConfig } from 'vite'
import { analyzer } from 'vite-bundle-analyzer'
import checker from 'vite-plugin-checker'

export default defineConfig((mode) => ({
  root: __dirname,
  cacheDir: '../../node_modules/.vite/apps/dashboard',
  // Vitest blanks stylesheets, yet Vite still loads the PostCSS config for them. The Tailwind
  // config then walks the workspace for seconds, long enough to time out waiting tests.
  css: process.env.VITEST ? { postcss: { plugins: [] } } : undefined,
  server: {
    port: 3000,
    host: '0.0.0.0',
    proxy: {
      '/api': {
        // Defaults to the local API. Override with DASHBOARD_API_PROXY_TARGET to
        // point the dashboard at a remote API (e.g. https://dev.boxlite.ai) through
        // this same-origin proxy, so the browser never makes a cross-origin
        // (CORS-gated) request — Vite talks to the API server-to-server.
        target: process.env.DASHBOARD_API_PROXY_TARGET || 'http://localhost:3001',
        ws: true,
        changeOrigin: true,
        rewriteWsOrigin: true,
      },
      // posthog-js sends to the Console's own origin; the API serves this outside `/api`.
      '/ingest': {
        target: process.env.DASHBOARD_API_PROXY_TARGET || 'http://localhost:3001',
        changeOrigin: true,
      },
    },
    watch: {
      ignored: ['**/node_modules/**'],
    },
  },
  plugins: [
    react(),
    nxViteTsPaths(),
    nxCopyAssetsPlugin(['*.md']),
    {
      name: 'preload-console-frame',
      apply: 'build',
      transformIndexHtml(_, { path, bundle }) {
        if (path !== '/index.html') return
        // Fetch the frame without evaluating it before bootstrap clears the CI callback.
        const frame = Object.values(bundle ?? {}).find((file) => file.type === 'chunk' && file.name === 'entry')
        if (!frame) throw new Error('Missing Console frame in bootstrap imports')
        return [
          {
            tag: 'link',
            injectTo: 'head',
            attrs: {
              rel: 'modulepreload',
              crossorigin: true,
              href: '/' + frame.fileName,
              referrerpolicy: 'no-referrer',
            },
          },
        ]
      },
    },
    // enforce typechecking for build mode
    mode.command === 'build' &&
      checker({
        typescript: {
          tsconfigPath: './tsconfig.app.json',
        },
      }),

    {
      name: 'exclude-msw',
      apply: 'build',
      writeBundle({ dir }) {
        if (mode.mode === 'production' && dir) {
          const mswPath = path.join(dir, 'mockServiceWorker.js')

          if (fs.existsSync(mswPath)) {
            fs.rmSync(mswPath)
            console.log('Removed mockServiceWorker.js from production build.')
          }
        }
      },
    },
    analyzer({
      openAnalyzer: false,
      analyzerPort: 4000,
      enabled: mode.mode === 'analyze',
    }),
  ],
  resolve: {
    alias: [
      // Target @ but not @boxlite-ai,
      {
        // find: /^@(?!boxlite-ai)/,
        find: '@',
        replacement: path.resolve(__dirname, './src'), // Make sure this points to dashboard's src
      },
    ],
  },
  // Uncomment this if you are using workers.
  // worker: {
  //  plugins: [ nxViteTsPaths() ],
  // },
  optimizeDeps: {
    exclude: ['tar'],
  },
  // Presence of this block is what makes @nx/vite infer the `test` target, so
  // `nx run dashboard:test` exists at all. Specs pick their own environment
  // with a `// @vitest-environment jsdom` pragma; the default stays node so a
  // pure-logic spec pays nothing for a DOM it never touches.
  test: {
    include: ['src/**/*.{test,spec}.{ts,tsx}'],
    coverage: {
      provider: 'v8',
      include: ['src/**/*.{ts,tsx}'],
      exclude: [
        'src/**/*.{test,spec}.{ts,tsx}',
        'src/**/*.stories.tsx',
        'src/mocks/**', // MSW handlers and fixtures: test scaffolding.
        'src/vendor/**', // Third-party widgets vendored in as-is.
      ],
      reporter: ['text', ['lcov', { projectRoot: '../..' }]],
      reportsDirectory: '../../target/coverage/dashboard',
    },
  },
  build: {
    outDir: '../dist/apps/dashboard',
    emptyOutDir: true,
    reportCompressedSize: true,
    commonjsOptions: {
      transformMixedEsModules: true,
    },
    // we'd ideally polyfill it but until https://github.com/davidmyersdev/vite-plugin-node-polyfills/issues/118 gets resolved we can just exclude it
    rolldownOptions: {
      input: { index: path.resolve(__dirname, 'index.html'), error: path.resolve(__dirname, 'auth-error.html') },
      external: ['tar'],
      output: {
        // Earlier groups claim their static dependencies first. Keep the callback
        // isolated from React, the frame independent of the app, and lazy routes split.
        codeSplitting: {
          groups: [
            { name: 'bootstrap', tags: ['$initial'], test: /\.[jt]s$/ },
            { name: 'entry', test: /\/dashboard\/src\/entry\.tsx$/ },
            { name: 'analytics', test: /\/node_modules\/posthog-js\/react\// },
            { name: 'router', test: /\/node_modules\/(react-router|@remix-run\/router)\// },
            { name: 'api', test: /\/dashboard\/src\/api\/apiClient\.ts$/ },
            { name: 'inventory', test: /\/dashboard\/src\/components\/BoxTable\/BoxBrowser\.tsx$/ },
            { name: 'main', test: /\/dashboard\/src\/main\.tsx$/ },
          ],
        },
      },
    },
  },
}))

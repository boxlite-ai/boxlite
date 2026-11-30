import { build } from 'esbuild'
import { chmodSync, readFileSync, readdirSync } from 'node:fs'
import { join } from 'node:path'

// Include the distributed dependencies' notices with both copies of the bundle.
const { packages } = JSON.parse(readFileSync('package-lock.json', 'utf8'))
const notices = []
for (const [dir, pkg] of Object.entries(packages)) {
  if (!dir || pkg.dev) continue
  const files = readdirSync(dir, { recursive: true }).filter((path) =>
    /(?:^|\/)(?:licen[sc]e|notice|copying)(?:[-.]|$)/i.test(path),
  )
  if (files.length === 0) throw new Error(`Missing license for ${dir}`)
  for (const path of files.sort()) {
    notices.push(`${dir}/${path}\n${readFileSync(join(dir, path), 'utf8')}`)
  }
}

await build({
  entryPoints: ['src/bin.ts'],
  bundle: true,
  platform: 'node',
  target: 'node20',
  format: 'cjs',
  tsconfig: 'tsconfig.json',
  outfile: 'dist/boxlite-app.cjs',
  banner: { js: '#!/usr/bin/env node' },
  footer: {
    js: notices
      .join('\n')
      .split('\n')
      .map((line) => `// ${line}`)
      .join('\n'),
  },
})
chmodSync('dist/boxlite-app.cjs', 0o755)

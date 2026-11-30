import { build } from 'esbuild'
import { readFileSync, readdirSync } from 'node:fs'
import { join } from 'node:path'

// Include the distributed dependencies' notices with the embedded module.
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
  entryPoints: ['src/main.ts'],
  bundle: true,
  platform: 'node',
  target: 'node20',
  format: 'cjs',
  tsconfig: 'tsconfig.json',
  outfile: 'dist/app-engine.cjs',
  footer: {
    js: notices
      .join('\n')
      .split('\n')
      .map((line) => `// ${line}`)
      .join('\n'),
  },
})

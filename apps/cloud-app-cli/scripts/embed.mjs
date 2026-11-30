import { mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { gunzipSync, gzipSync } from 'node:zlib'

const bundle = readFileSync(new URL('../dist/boxlite-app.cjs', import.meta.url))
const assets = new URL('../../../src/cli/assets/', import.meta.url)
const artifact = new URL('app-engine.cjs.gz', assets)
const completion = readFileSync(new URL('../dist/app-completion.json', import.meta.url))
const completionArtifact = new URL('app-completion.json', assets)
if (process.argv.includes('--check')) {
  if (!gunzipSync(readFileSync(artifact)).equals(bundle) || !readFileSync(completionArtifact).equals(completion)) {
    throw new Error('App engine is out of date. Run make generate:app-engine.')
  }
} else {
  mkdirSync(assets, { recursive: true })
  writeFileSync(artifact, gzipSync(bundle, { level: 9 }))
  writeFileSync(completionArtifact, completion)
}

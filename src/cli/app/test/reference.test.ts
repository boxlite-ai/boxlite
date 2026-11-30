import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { test } from 'node:test'
import { fileURLToPath } from 'node:url'
import { EMBED_PATH, generateEmbed, generateReference, REFERENCE_PATH, SKILL_PATH } from '../scripts/gen-reference.js'
import { referenceSections, skillSections } from '../src/commands/docs.js'

test('docs/reference/cli/app.md and the embedded docs are generated from the current definitions', () => {
  assert.equal(REFERENCE_PATH, fileURLToPath(new URL('../../../../docs/reference/cli/app.md', import.meta.url)))
  assert.equal(SKILL_PATH, fileURLToPath(new URL('../../../../apps/api/src/cloud-app/agent/agent.md', import.meta.url)))
  const reference = generateReference()
  assert.ok(
    readFileSync(REFERENCE_PATH, 'utf8') === reference,
    'docs/reference/cli/app.md is stale: run `make generate:app-engine`',
  )
  assert.ok(
    readFileSync(EMBED_PATH, 'utf8') === generateEmbed(reference, readFileSync(SKILL_PATH, 'utf8')),
    'src/generated/docs.ts is stale: run `make generate:app-engine`',
  )
})

test('the reference covers exit codes, JSON shapes and destructive commands', () => {
  const reference = generateReference()
  assert.match(reference, /\| 10 \| `confirmation_required` \|/)
  for (const cmd of ['whoami', 'doctor', 'docs', 'context', 'logs', 'volume cp', 'curl', 'db diff', 'db reset']) {
    assert.equal(referenceSections(cmd.split(' '), reference).length >= 1, true, cmd)
  }
  const reset = referenceSections(['db', 'reset'], reference)[0]!
  assert.match(reset, /Destructive: prints what it destroys; needs `--yes`/)
  assert.match(reset, /- `--json`: `\{ reset: string, dropped_tables: string\[\], snapshot: string \}`/)
})

test('agent guide sections become docs topics', () => {
  const topics = skillSections(readFileSync(SKILL_PATH, 'utf8')).map((s) => s.topic)
  for (const t of ['install', 'runtime', 'loop', 'verify', 'rules'])
    assert.ok(topics.includes(t), `${t} in ${topics.join(',')}`)
})

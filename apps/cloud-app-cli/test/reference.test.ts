import assert from 'node:assert/strict'
import { readFileSync } from 'node:fs'
import { test } from 'node:test'
import { EMBED_PATH, generateEmbed, generateReference, REFERENCE_PATH, SKILL_PATH } from '../scripts/gen-reference.js'
import { referenceSections, skillSections } from '../src/commands/docs.js'

test('docs/cli-reference.md and the embedded docs are generated from the current definitions', () => {
  const reference = generateReference()
  assert.ok(
    readFileSync(REFERENCE_PATH, 'utf8') === reference,
    'docs/cli-reference.md is stale: run `make build:apps:cloud-app-cli`',
  )
  assert.ok(
    readFileSync(EMBED_PATH, 'utf8') === generateEmbed(reference, readFileSync(SKILL_PATH, 'utf8')),
    'src/generated/docs.ts is stale: run `make build:apps:cloud-app-cli`',
  )
})

test('the reference covers exit codes, JSON shapes and destructive commands', () => {
  const reference = generateReference()
  assert.match(reference, /\| 10 \| `confirmation_required` \|/)
  for (const cmd of ['whoami', 'doctor', 'docs', 'context', 'logs', 'volume cp', 'curl', 'db diff', 'db reset']) {
    assert.equal(referenceSections(cmd.split(' '), reference, 'unified').length >= 1, true, cmd)
  }
  const reset = referenceSections(['db', 'reset'], reference, 'unified')[0]!
  assert.match(reset, /Destructive: prints what it destroys; needs `--yes`/)
  assert.match(reset, /- `--json`: `\{ reset: string, dropped_tables: string\[\], snapshot: string \}`/)
})

test('SKILL.md sections become docs topics', () => {
  const topics = skillSections(readFileSync(SKILL_PATH, 'utf8')).map((s) => s.topic)
  for (const t of ['install', 'runtime', 'loop', 'verify', 'rules'])
    assert.ok(topics.includes(t), `${t} in ${topics.join(',')}`)
})

// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

import assert from 'node:assert/strict'
import { mkdtempSync, rmSync, statSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join } from 'node:path'
import test from 'node:test'
import { openArchive } from '../branding-archive.js'

test('a fresh cleanup step can read only private, write-once snapshots and attempts', async (t) => {
  const root = mkdtempSync(join(tmpdir(), 'branding-'))
  t.after(() => rmSync(root, { recursive: true, force: true }))
  const store = openArchive(root)
  const key = 'auth0-branding/prod/32-1/before.json'
  assert.equal(store.read(key), undefined)
  await store.create(key, 'snapshot')
  await assert.rejects(store.create(key, 'conflict'), /EEXIST/)
  assert.equal(openArchive(root).read(key), 'snapshot')
  assert.equal(statSync(join(root, key)).mode & 0o777, 0o600)
  assert.equal(statSync(dirname(join(root, key))).mode & 0o777, 0o700)
  assert.equal(openArchive(root).read(key.replace('32-1', '32-2')), undefined)
  assert.throws(() => openArchive('relative'), /runner directory/)
  for (const invalid of ['../before.json', key.replace('prod', '..'), key.replace('before', 'secrets')]) {
    assert.throws(() => store.read(invalid), /recovery key/)
    await assert.rejects(store.create(invalid, 'data'), /recovery key/)
  }
})

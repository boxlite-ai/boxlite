// SPDX-License-Identifier: AGPL-3.0-only
// Copyright (c) 2026 BoxLite AI

/*
 * `make test` is the pre-push check: it maps each changed area to test suites. This file runs the
 * real `test:changed` target with a recorder in place of the `make` it calls, so it sees which
 * suites start without running them. Dry runs of those suites then show the tests inside each one.
 */

import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { dirname, join, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'
import test from 'node:test'

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '../../..')
const INFRA_TESTS = /^cd apps\/infra && npm test$/gm
const PROJECT_TESTS = /nx run-many --target=test --all/g

/** This suite usually runs under make, whose variables would otherwise reach the nested runs. */
const make = (args: string[], env: Record<string, string> = {}) => {
  const inherited = { ...process.env }
  for (const name of ['MAKEFLAGS', 'MFLAGS', 'MAKEOVERRIDES', 'MAKELEVEL', 'FAIL_FAST', 'SETUP_DONE', 'FILTER']) {
    delete inherited[name]
  }
  return spawnSync('make', args, { cwd: REPO_ROOT, env: { ...inherited, ...env }, encoding: 'utf8' })
}

/** Run `test:changed` for these areas and list the suites it starts, in order. */
const startSuites = (areas: string, { failing = '', failFast = false } = {}) => {
  const directory = mkdtempSync(join(tmpdir(), 'changed-suites-'))
  try {
    const recorder = join(directory, 'make')
    const log = join(directory, 'started')
    writeFileSync(log, '')
    writeFileSync(recorder, '#!/bin/sh\necho "$1" >> "$STARTED_SUITES"\n[ "$1" != "$FAILING_SUITE" ]\n', {
      mode: 0o755,
    })
    const { status, stderr, stdout } = make(
      ['test:changed', `CHANGED_COMPONENTS=${areas}`, `MAKE=${recorder}`, `FAIL_FAST=${failFast}`],
      { STARTED_SUITES: log, FAILING_SUITE: failing },
    )
    return { status, output: stdout + stderr, suites: readFileSync(log, 'utf8').split('\n').filter(Boolean) }
  } finally {
    rmSync(directory, { recursive: true, force: true })
  }
}

/** Count the infra and app project test runs that these targets would perform. */
const testRuns = (targets: string[]) => {
  const runs = { infra: 0, projects: 0 }
  for (const target of targets) {
    const { status, stdout, stderr } = make(['-n', target])
    assert.equal(status, 0, `make -n ${target} failed: ${stderr}`)
    runs.infra += stdout.match(INFRA_TESTS)?.length ?? 0
    runs.projects += stdout.match(PROJECT_TESTS)?.length ?? 0
  }
  return runs
}

for (const [areas, expected] of [
  ['apps ci', { infra: 1, projects: 1 }],
  ['apps', { infra: 1, projects: 1 }],
  ['ci', { infra: 1, projects: 0 }],
] as const) {
  test(`a change to '${areas}' runs each app test suite at most once`, () => {
    const { status, output, suites } = startSuites(areas)
    assert.equal(status, 0, output)
    assert.deepEqual(testRuns(suites), expected, `started: ${suites.join(' ')}`)
  })
}

test('a failed app suite still lets the infra tests run, unless FAIL_FAST is set', () => {
  // `test:changed:apps` builds the Go library first, so it can fail before any test starts.
  const failing = 'test:changed:apps'
  const complete = startSuites('apps', { failing })
  assert.notEqual(complete.status, 0)
  assert.equal(testRuns(complete.suites.filter((suite) => suite !== failing)).infra, 1)

  const stopped = startSuites('apps', { failing, failFast: true })
  assert.notEqual(stopped.status, 0)
  assert.deepEqual(stopped.suites, [failing])
})

test('a failed infra suite fails the whole check', () => {
  assert.notEqual(startSuites('apps ci', { failing: 'test:changed:ci' }).status, 0)
})

test('areas other than apps start only their own suites', () => {
  assert.deepEqual(startSuites('ci rust').suites, ['test:changed:ci', 'test:changed:rust'])
})

test('make test:apps runs both the infra and the project tests', () => {
  assert.deepEqual(testRuns(['test:apps']), { infra: 1, projects: 1 })
})

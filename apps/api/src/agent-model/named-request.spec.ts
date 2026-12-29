// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import type { IncomingMessage } from 'node:http'
import { Session } from 'node:inspector/promises'
import { Readable } from 'node:stream'
import { setImmediate as nextTurn } from 'node:timers/promises'
import type { AgentKeysService, NamedGrant } from '../agent-accounts/agent-keys.service'
import { namedRequest } from './named-request'

// Counts the checks that run at the same time, on the real worker.
const checks = { running: 0, peak: 0, total: 0 }
jest.mock('node:worker_threads', () => {
  const real = jest.requireActual('node:worker_threads')
  class Worker extends real.Worker {
    constructor(...args: unknown[]) {
      super(...args)
      checks.total++
      checks.peak = Math.max(checks.peak, ++checks.running)
      this.once('message', () => checks.running--)
    }
  }
  return { ...real, Worker }
})

const MiB = 1024 * 1024
const grant = {
  agent: 'opencode',
  model: 'gpt-6.2',
  provider: 'openai',
  hash: 'hash',
  credential: { token: 'key', fields: {} },
} as unknown as NamedGrant

/** Sends `body` as an agent would, and counts how often the API could do other work before the key check. */
async function ask(body: string, gone = new AbortController().signal) {
  let turns = 0
  let turnsBeforeKeyCheck = 0
  let sent = ''
  let storage!: WeakRef<ArrayBufferLike>
  let waiting = setImmediate(function turn() {
    turns++
    waiting = setImmediate(turn)
  })
  const keys = {
    resolve: async () => {
      turnsBeforeKeyCheck = turns
      return grant
    },
    report: async () => undefined,
  } as unknown as AgentKeysService
  try {
    await namedRequest(
      keys,
      grant,
      '/responses',
      { 'content-type': 'application/json' },
      [Buffer.from(body)],
      gone,
      async (_, checked) => {
        storage = new WeakRef(checked[0].buffer)
        sent = Buffer.concat(checked).toString()
        return Object.assign(Readable.from([]), { statusCode: 200, headers: {} }) as unknown as IncomingMessage
      },
    )
  } finally {
    clearImmediate(waiting)
  }
  return { sent, turnsBeforeKeyCheck, storage }
}

const filler = 'a'.repeat(2 * MiB)

describe('namedRequest with a large body', () => {
  beforeEach(() => Object.assign(checks, { running: 0, peak: 0, total: 0 }))

  it('lets the API answer others while it checks the body', async () => {
    const body = JSON.stringify({ model: 'gpt-6.2', input: filler })
    const { sent, turnsBeforeKeyCheck } = await ask(body)
    expect(sent === body).toBe(true)
    expect(turnsBeforeKeyCheck).toBeGreaterThan(0)
  }, 30_000)

  it('sends one model when the body names two', async () => {
    const { sent } = await ask(`{"model":"other","input":"${filler}","model":"gpt-6.2"}`)
    expect(sent === JSON.stringify({ model: 'gpt-6.2', input: filler })).toBe(true)
  }, 30_000)

  it('releases the last large body without waiting for another request', async () => {
    const { storage } = await ask(JSON.stringify({ model: 'gpt-6.2', input: filler }))
    const session = new Session()
    session.connect()
    try {
      // A WeakRef keeps its target alive through the turn that created or read it.
      for (let i = 0; i < 5; i++) {
        await nextTurn()
        await session.post('HeapProfiler.collectGarbage')
        if (!storage.deref()) return
      }
      expect(storage.deref()?.byteLength).toBeUndefined()
    } finally {
      session.disconnect()
    }
  }, 30_000)

  it.each([
    ['another model', JSON.stringify({ model: 'other', input: filler }), 403],
    ['a list of models', JSON.stringify({ model: 'gpt-6.2', models: ['other'], input: filler }), 403],
    ['broken JSON', `{"model":"gpt-6.2","input":"${filler}`, 400],
  ])(
    'refuses %s',
    async (_, body, status) => {
      await expect(ask(body)).rejects.toMatchObject({ status })
    },
    30_000,
  )

  it('checks several one at a time, and skips one whose agent hung up', async () => {
    const body = JSON.stringify({ model: 'gpt-6.2', input: filler })
    const left = new AbortController()
    const answers = Promise.allSettled([ask(body), ask(`${body}!`), ask(body, left.signal), ask(body)])
    left.abort()
    expect((await answers).map(({ status }) => status)).toEqual(['fulfilled', 'rejected', 'rejected', 'fulfilled'])
    expect(checks).toEqual({ running: 0, peak: 1, total: 3 })
  }, 30_000)
})

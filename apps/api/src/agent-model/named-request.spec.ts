// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import type { IncomingMessage } from 'node:http'
import { Readable } from 'node:stream'
import type { AgentKeysService, NamedGrant } from '../agent-accounts/agent-keys.service'
import { namedRequest } from './named-request'

const MiB = 1024 * 1024
const grant = {
  agent: 'opencode',
  model: 'gpt-6.2',
  provider: 'openai',
  hash: 'hash',
  credential: { token: 'key', fields: {} },
} as unknown as NamedGrant

/** Sends `body` as an agent would, and counts how often the API could do other work before the key check. */
async function ask(body: string) {
  let turns = 0
  let turnsBeforeKeyCheck = 0
  let sent = ''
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
      async (_, checked) => {
        sent = Buffer.concat(checked).toString()
        return Object.assign(Readable.from([]), { statusCode: 200, headers: {} }) as unknown as IncomingMessage
      },
    )
  } finally {
    clearImmediate(waiting)
  }
  return { sent, turnsBeforeKeyCheck }
}

const filler = 'a'.repeat(2 * MiB)

describe('namedRequest with a large body', () => {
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
})

// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { describe, it, expect } from 'vitest'
import { inGroup, groupFor, readAgentEvents } from './agent-console'

describe('Agents console preview', () => {
  it('puts an approval ahead of running work and leaves unknown sessions in Recent', () => {
    expect(groupFor({ status: 'running', id: 'one', requests: [{ id: 'r', kind: { type: 'permission' } }] })).toBe(
      'Needs you',
    )
    expect(groupFor({ status: 'running', id: 'two' })).toBe('Working')
    expect(groupFor()).toBe('Recent')
  })
  it('keeps working, blocked, stopped and completed sessions in Recent', () => {
    for (const status of ['running', 'queued', 'waiting_input', 'completed', 'unknown'])
      expect(inGroup('Recent', { id: 'a', status })).toBe(true)
    expect(inGroup('Recent')).toBe(true)
    expect(inGroup('Working', { id: 'a', status: 'waiting_input' })).toBe(false)
  })
  it('reads Unicode across split chunks and ignores SSE heartbeats', async () => {
    const bytes = new TextEncoder().encode(': ping\n\nevent: agent\ndata: {"kind":"text","data":"你好"}\n\n')
    const events: string[] = []
    await readAgentEvents(
      new ReadableStream({
        start(s) {
          for (const b of bytes) s.enqueue(Uint8Array.of(b))
          s.close()
        },
      }),
      (kind, data) => events.push(kind + data),
    )
    expect(events).toEqual(['text你好'])
  })
})

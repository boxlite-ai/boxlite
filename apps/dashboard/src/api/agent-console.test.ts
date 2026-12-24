// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { describe, it, expect, vi } from 'vitest'
import { describePart, inGroup, groupFor, readAgentEvents } from './agent-console'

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

describe('Agents console preview event boundaries', () => {
  it('formats mixed message parts without rendering unbounded records', () => {
    expect(describePart([null, 'one', { text: 'two' }, 123])).toBe('\none\ntwo\n')
    expect(describePart({ details: 'x'.repeat(15000) })).toHaveLength(12000)
  })
  it.each(['data: {invalid}\r\n\r\n', 'x'.repeat(2 * 1024 * 1024 + 1)])(
    'cancels unread input after invalid frame %#',
    async (frame) => {
      const cancel = vi.fn()
      const receive = vi.fn()
      const stream = new ReadableStream({
        start(c) {
          c.enqueue(new TextEncoder().encode(frame))
        },
        cancel,
      })
      await expect(readAgentEvents(stream, receive)).rejects.toThrow(
        frame.startsWith('data:') ? SyntaxError : 'Event too large',
      )
      await vi.waitFor(() => expect(cancel).toHaveBeenCalledTimes(1))
      expect(receive).not.toHaveBeenCalled()
    },
  )
})

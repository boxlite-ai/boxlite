// Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0
import { expect, it, vi } from 'vitest'
import { agentStatus, listening, readAgentEvents } from './agents'

it('ranks what an agent needs above what it does', () => {
  const requests = [{ id: 'per_1', kind: { type: 'permission' } }]
  expect(agentStatus('started', { id: 't', status: 'running', requests })).toEqual({
    status: 'needs_input',
    need: 'Approval needed',
  })
  expect(agentStatus('started', { id: 't', status: 'running' }).status).toBe('working')
  expect(agentStatus('started', { id: 't', status: 'failed' }).status).toBe('failed')
  expect(agentStatus('started', { id: 't', status: 'cancelled' }).status).toBe('idle')
  expect(agentStatus('stopped', { id: 't', status: 'running' }).status).toBe('idle')
})

it('lists listening ports once, without the agent services', () => {
  const row = (port: number, state: string) =>
    `   0: 00000000:${port.toString(16).toUpperCase().padStart(4, '0')} 00000000:0000 ${state} 00000000:00000000`
  const table = ['  sl  local_address rem_address   st', row(8000, '0A'), row(8000, '0A'), row(3000, '0A')]
  expect(listening([...table, row(47096, '0A'), row(47098, '0A'), row(5000, '01')].join('\n'))).toEqual([3000, 8000])
})

it('reads events that arrive split across chunks', async () => {
  const bytes = new TextEncoder().encode('data: {"kind":"turn","text":"é"}\n\n: ping\n\ndata: {"kind":"item"}\n\n')
  const stream = new ReadableStream<Uint8Array>({
    start(out) {
      for (const byte of bytes) out.enqueue(Uint8Array.of(byte))
      out.close()
    },
  })
  const kinds: string[] = []
  await readAgentEvents(stream, ({ kind }) => kinds.push(kind))
  expect(kinds).toEqual(['turn', 'item'])
})

it.each([
  ['is not JSON', 'data: {invalid}\r\n\r\n', SyntaxError],
  ['is too large', 'x'.repeat(2 * 1024 * 1024 + 1), 'Event too large'],
])('closes the stream when an event %s', async (_, frame, error) => {
  const cancel = vi.fn()
  const receive = vi.fn()
  const stream = new ReadableStream<Uint8Array>({
    start: (out) => out.enqueue(new TextEncoder().encode(frame)),
    cancel,
  })
  await expect(readAgentEvents(stream, receive)).rejects.toThrow(error)
  await vi.waitFor(() => expect(cancel).toHaveBeenCalledOnce())
  expect(receive).not.toHaveBeenCalled()
})

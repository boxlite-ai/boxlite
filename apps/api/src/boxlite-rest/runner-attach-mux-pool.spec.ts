/*
 * SPDX-License-Identifier: AGPL-3.0
 * Copyright (c) 2026 BoxLite AI
 */

import http from 'node:http'
import type { AddressInfo, Socket } from 'node:net'
import { once } from 'node:events'
import { WebSocket, WebSocketServer } from 'ws'
import { RunnerAttachMuxPool } from './runner-attach-mux-pool'

describe('RunnerAttachMuxPool', () => {
  it('keeps client attach semantics while sharing one upstream connection', async () => {
    const upstreamConnections: WebSocket[] = []
    const upstream = http.createServer()
    const upstreamWss = new WebSocketServer({ noServer: true })
    upstream.on('upgrade', (req, socket, head) => {
      upstreamWss.handleUpgrade(req, socket, head, (ws) => {
        upstreamConnections.push(ws)
        ws.on('message', (raw) => {
          const value = JSON.parse(raw.toString())
          if (value.type === 'attach') {
            ws.send(JSON.stringify({ type: 'accepted', channel_id: value.channel_id }))
            ws.send(
              JSON.stringify({
                type: 'output',
                channel_id: value.channel_id,
                channel: 1,
                data: Buffer.from(`hello ${value.execution_id}`).toString('base64'),
              }),
            )
            ws.send(JSON.stringify({ type: 'exit', channel_id: value.channel_id, exit_code: 0 }))
            ws.send(JSON.stringify({ type: 'close', channel_id: value.channel_id }))
          }
        })
      })
    })
    await new Promise<void>((resolve) => upstream.listen(0, '127.0.0.1', resolve))
    const target = `http://127.0.0.1:${(upstream.address() as AddressInfo).port}`
    const pool = new RunnerAttachMuxPool()
    const frontend = http.createServer()
    frontend.on('upgrade', (req, socket, head) => {
      void pool.upgrade(
        { id: 'runner', apiUrl: target, proxyUrl: '', apiKey: 'runner-key' },
        'box-1',
        'exec-1',
        req,
        socket as Socket,
        head,
      )
    })
    await new Promise<void>((resolve) => frontend.listen(0, '127.0.0.1', resolve))
    const port = (frontend.address() as AddressInfo).port
    const attach = () =>
      new WebSocket(`ws://127.0.0.1:${port}/api/v1/boxes/box-1/executions/exec-1/attach`, {
        headers: { authorization: 'Bearer client-key' },
      })

    const first = attach()
    const second = attach()
    const firstClosed = once(first, 'close')
    const secondClosed = once(second, 'close')
    const [firstMessage, secondMessage] = await Promise.all([once(first, 'message'), once(second, 'message')])
    expect(firstMessage[0][0]).toBe(1)
    expect(firstMessage[0].subarray(1).toString()).toBe('hello exec-1')
    expect(secondMessage[0].subarray(1).toString()).toBe('hello exec-1')
    await Promise.all([firstClosed, secondClosed])
    expect(upstreamConnections).toHaveLength(1)

    first.terminate()
    second.terminate()
    pool.onModuleDestroy()
    for (const ws of upstreamConnections) ws.terminate()
    upstreamWss.close()
    await new Promise<void>((resolve) => frontend.close(() => resolve()))
    await new Promise<void>((resolve) => upstream.close(() => resolve()))
  })
})

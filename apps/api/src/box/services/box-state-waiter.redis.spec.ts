/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ChildProcess, spawn } from 'node:child_process'
import { once } from 'node:events'
import { mkdtemp, rm } from 'node:fs/promises'
import { AddressInfo, Socket, createConnection, createServer } from 'node:net'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { setTimeout as delay } from 'node:timers/promises'
import Redis from 'ioredis'
import { BOX_EVENT_CHANNEL } from '../../common/constants/constants'
import { BoxState } from '../enums/box-state.enum'
import { BoxStateWaiterService } from './box-state-waiter.service'

async function startRedis(socketPath: string): Promise<ChildProcess> {
  const server = spawn('redis-server', ['--port', '0', '--unixsocket', socketPath, '--save', '', '--appendonly', 'no'])
  await new Promise<void>((resolve, reject) => {
    server.stdout.on('data', (output: Buffer) => {
      if (output.toString().includes('Ready to accept connections')) resolve()
    })
    server.once('error', reject)
    server.once('exit', (code) => reject(new Error(`Test Redis exited before startup with code ${code}`)))
  })
  return server
}

async function stopRedis(server?: ChildProcess): Promise<void> {
  if (!server?.pid || server.exitCode !== null || server.signalCode !== null) return
  const exited = once(server, 'exit')
  server.kill()
  await exited
}

async function waitForSubscription(publisher: Redis, deadline: number): Promise<void> {
  while (performance.now() < deadline) {
    const [, recipients] = (await publisher.pubsub('NUMSUB', BOX_EVENT_CHANNEL)) as [string, number]
    if (recipients === 1) return
    await delay(20)
  }
  throw new Error('The Box event subscription did not recover within the heartbeat window')
}

it('restores a stale Box subscription and delivers new events after real Redis restarts', async () => {
  const directory = await mkdtemp(join(tmpdir(), 'box-readiness-'))
  const socketPath = join(directory, 'redis.sock')
  const clients = new Set<Socket>()
  const relay = createServer((client) => {
    clients.add(client)
    const upstream = createConnection(socketPath)
    // Redis can close its connection while the API's TCP stream stays open.
    upstream.pipe(client, { end: false })
    client.pipe(upstream, { end: false })
    upstream.on('error', () => upstream.destroy())
    upstream.once('close', () => client.unpipe(upstream))
    client.on('error', () => client.destroy())
    client.once('close', () => {
      upstream.destroy()
      clients.delete(client)
    })
  })
  let server: ChildProcess | undefined
  let publisher: Redis | undefined
  let redis: Redis | undefined
  let waiter: BoxStateWaiterService | undefined
  let pending: Promise<unknown>[] = []
  try {
    server = await startRedis(socketPath)
    relay.listen(0, '127.0.0.1')
    await once(relay, 'listening')

    publisher = new Redis({ path: socketPath })
    redis = new Redis({ host: '127.0.0.1', port: (relay.address() as AddressInfo).port, lazyConnect: true })
    const duplicate = jest.spyOn(redis, 'duplicate')
    const states = new Map<string, BoxState>()
    let freshReadFinished!: (value: boolean) => void
    const missedFreshRead = new Promise<boolean>((resolve) => {
      freshReadFinished = resolve
    })
    waiter = new BoxStateWaiterService(
      {
        findOneByIdOrName: async (
          id: string,
          _organizationId: string,
          _returnDestroyed?: boolean,
          _lockTimeoutMs?: number,
          useCache = true,
        ) => {
          if (id === 'missed' && !useCache) freshReadFinished(true)
          return { id, state: states.get(id) ?? BoxState.STARTING }
        },
        toBoxDto: async (box: unknown) => box,
      } as never,
      redis,
      { get: () => false } as never,
    )
    waiter.onModuleInit()
    await waitForSubscription(publisher, performance.now() + 3000)
    const missed = waiter.waitForStarted('missed', 'org', 8).catch((error: unknown) => error)
    const fresh = waiter.waitForStarted('fresh', 'org', 8).catch((error: unknown) => error)
    pending = [missed, fresh]
    const subscriber = duplicate.mock.results[0].value as Redis
    const delivered: string[] = []
    subscriber.on('message', (_channel, message) => delivered.push(JSON.parse(message).box.id))

    publisher.disconnect()
    await stopRedis(server)
    server = await startRedis(socketPath)
    const restartedPublisher = new Redis({ path: socketPath })
    publisher = restartedPublisher
    expect(await restartedPublisher.ping()).toBe('PONG')
    expect(subscriber.status).toBe('ready')
    expect(await restartedPublisher.pubsub('NUMSUB', BOX_EVENT_CHANNEL)).toEqual([BOX_EVENT_CHANNEL, 0])
    const recoveredAt = performance.now()
    const publish = (id: string) =>
      restartedPublisher.publish(BOX_EVENT_CHANNEL, JSON.stringify({ box: { id, state: BoxState.STARTED } }))

    // The Box starts during the outage after the early PostgreSQL read.
    expect(await Promise.race([missedFreshRead, delay(3_500, false)])).toBe(true)
    states.set('missed', BoxState.STARTED)
    expect(await publish('missed')).toBe(0)
    await waitForSubscription(restartedPublisher, recoveredAt + 7000)
    expect(await publish('fresh')).toBe(1)
    await expect(fresh).resolves.toMatchObject({ id: 'fresh', state: BoxState.STARTED })
    const deliveryMs = performance.now() - recoveredAt
    expect(deliveryMs).toBeLessThan(7000)
    console.info(`Delivered fresh STARTED ${Math.round(deliveryMs)} ms after Redis became reachable`)

    await expect(missed).resolves.toMatchObject({ id: 'missed', state: BoxState.STARTED })
    expect(delivered).toEqual(['fresh'])
    expect(duplicate).toHaveBeenCalledTimes(1)
    await waiter.onModuleDestroy()
    waiter = undefined
  } finally {
    for (const client of clients) client.destroy()
    if (relay.listening) await new Promise<void>((resolve) => relay.close(() => resolve()))
    // On the baseline, quit can reject when the stale connection has just closed.
    await Promise.resolve(waiter?.onModuleDestroy()).catch(() => undefined)
    redis?.disconnect()
    publisher?.disconnect()
    await stopRedis(server)
    await rm(directory, { recursive: true, force: true })
    await Promise.all(pending)
  }
}, 15_000)

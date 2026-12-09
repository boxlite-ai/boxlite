/*
 * SPDX-License-Identifier: AGPL-3.0-only
 * Copyright (c) 2026 BoxLite AI
 */

import { randomUUID } from 'node:crypto'
import net from 'node:net'
import { setTimeout as delay } from 'node:timers/promises'
import { DataSource } from 'typeorm'
import { DatabasePoolWarmup, poolClientOptions } from './database-pool-warmup'

const databaseSuite = process.env.DB_HOST ? describe : describe.skip
const SIZE = 3
// Short enough that an idle client is evicted within the test. The probe
// timeout follows it, so a connection that stopped answering is discarded fast.
const IDLE_TIMEOUT_MS = 200
const PROBE_TIMEOUT_MS = 1_000

const connection = () => ({
  type: 'postgres' as const,
  host: String(process.env.DB_HOST),
  port: Number(process.env.DB_PORT || 5432),
  username: process.env.DB_USERNAME,
  password: process.env.DB_PASSWORD,
  database: process.env.DB_DATABASE,
})

const settings = (enabled: boolean) =>
  poolClientOptions({
    max: SIZE,
    min: enabled ? SIZE : 0,
    idleTimeoutMillis: IDLE_TIMEOUT_MS,
    connectionTimeoutMillis: PROBE_TIMEOUT_MS,
    warmup: { enabled, idlePingMillis: 60_000 },
  })

function poolOf(dataSource: DataSource): { totalCount: number; idleCount: number } {
  return (dataSource.driver as unknown as { master: { totalCount: number; idleCount: number } }).master
}

async function waitFor(condition: () => boolean, timeoutMs = 5_000): Promise<void> {
  const deadline = Date.now() + timeoutMs
  while (!condition()) {
    if (Date.now() > deadline) throw new Error('condition not reached before the deadline')
    await delay(25)
  }
}

/**
 * A TCP relay to the database that can stop forwarding without telling the
 * client, which is what a NAT or a firewall does to an idle flow: the client's
 * socket stays open and its writes succeed, but nothing ever answers.
 */
function relay(target: { host: string; port: number }) {
  const clients = new Set<net.Socket>()
  const upstreams = new Set<net.Socket>()
  let forwarding = true
  const server = net.createServer((client) => {
    const upstream = net.connect(target.port, target.host)
    clients.add(client)
    upstreams.add(upstream)
    client.on('data', (chunk) => {
      if (forwarding) upstream.write(chunk)
    })
    upstream.on('data', (chunk) => {
      if (forwarding) client.write(chunk)
    })
    upstream.on('close', () => {
      if (forwarding) client.destroy()
    })
    client.on('close', () => upstream.destroy())
    client.on('error', () => undefined)
    upstream.on('error', () => undefined)
  })
  return {
    listen: () => new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve)),
    port: () => (server.address() as net.AddressInfo).port,
    blackhole() {
      forwarding = false
      for (const upstream of [...upstreams]) upstream.destroy()
    },
    restore() {
      forwarding = true
    },
    close() {
      for (const socket of [...clients, ...upstreams]) socket.destroy()
      server.close()
    },
  }
}

databaseSuite('aggressive pool warmup on PostgreSQL', () => {
  let observer: DataSource
  const pools: DataSource[] = []

  beforeEach(async () => {
    observer = await new DataSource(connection()).initialize()
  })

  afterEach(async () => {
    jest.restoreAllMocks()
    for (const db of pools.splice(0)) {
      if (db.isInitialized) await db.destroy()
    }
    if (observer?.isInitialized) await observer.destroy()
  })

  async function pooled(enabled: boolean, port = connection().port) {
    const name = `poolwarm_${randomUUID().slice(0, 8)}`
    const db = await new DataSource({
      ...connection(),
      port,
      entities: [],
      entitySkipConstructor: true,
      extra: { ...settings(enabled), application_name: name },
    }).initialize()
    pools.push(db)
    return { db, name }
  }

  function warmupOf(db: DataSource): DatabasePoolWarmup {
    const values: Record<string, unknown> = {
      'database.pool.max': SIZE,
      'database.pool.connectionTimeoutMillis': PROBE_TIMEOUT_MS,
      'database.pool.warmup.enabled': true,
      'database.pool.warmup.idlePingMillis': 60_000,
    }
    return new DatabasePoolWarmup(db, { get: (key: string) => values[key] } as never)
  }

  it('keeps every connection past the idle timeout only while it is on', async () => {
    const on = await pooled(true)
    await warmupOf(on.db).warmAtBoot()
    expect(poolOf(on.db).totalCount).toBe(SIZE)

    const off = await pooled(false)
    await Promise.all(Array.from({ length: SIZE }, () => off.db.query('SELECT 1')))
    expect(poolOf(off.db).totalCount).toBe(SIZE)

    await delay(IDLE_TIMEOUT_MS * 3.5)

    expect(poolOf(on.db).totalCount).toBe(SIZE)
    expect(poolOf(off.db).totalCount).toBe(0)
  }, 15_000)

  it('replaces connections the database terminates', async () => {
    const { db, name } = await pooled(true)
    const warmup = warmupOf(db)
    await warmup.warmAtBoot()
    await observer.query(`SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = $1`, [name])
    await waitFor(() => poolOf(db).totalCount === 0)

    await warmup.tick()

    expect(poolOf(db).totalCount).toBe(SIZE)
    expect(await db.query('SELECT 1')).toEqual([{ '?column?': 1 }])
  }, 15_000)

  it('discards connections that stop answering and refills behind them', async () => {
    const proxy = relay({ host: String(process.env.DB_HOST), port: Number(process.env.DB_PORT || 5432) })
    await proxy.listen()
    try {
      const { db } = await pooled(true, proxy.port())
      const warmup = warmupOf(db)
      await warmup.warmAtBoot()
      expect(poolOf(db).totalCount).toBe(SIZE)

      // The interval starts when the boot fill ends; jump past it.
      jest.spyOn(Date, 'now').mockReturnValue(Date.now() + 61_000)
      proxy.blackhole()
      await warmup.tick()
      expect(poolOf(db).totalCount).toBe(0)

      proxy.restore()
      await warmup.tick()
      expect(poolOf(db).totalCount).toBe(SIZE)
      expect(await db.query('SELECT 1')).toEqual([{ '?column?': 1 }])
    } finally {
      proxy.close()
    }
  }, 20_000)
})

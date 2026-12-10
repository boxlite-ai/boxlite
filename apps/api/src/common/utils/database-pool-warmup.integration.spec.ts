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
    warmup: { enabled },
  })

function poolOf(dataSource: DataSource): { totalCount: number; idleCount: number } {
  return (dataSource.driver as unknown as { master: { totalCount: number; idleCount: number } }).master
}

type PooledClient = { query: (...args: unknown[]) => unknown }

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

  async function pooled(enabled: boolean, port = connection().port, host = connection().host) {
    const name = `poolwarm_${randomUUID().slice(0, 8)}`
    const db = await new DataSource({
      ...connection(),
      host,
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

  it('replaces one lost connection without questioning the survivors', async () => {
    const { db, name } = await pooled(true)
    const warmup = warmupOf(db)
    await warmup.warmAtBoot()
    // Counts the queries each pooled client answers from here on.
    const answered = new Map<object, number>()
    const master = (db.driver as unknown as { master: { connect: () => Promise<PooledClient> } }).master
    const connect = master.connect.bind(master)
    master.connect = async () => {
      const client = await connect()
      if (!answered.has(client)) {
        answered.set(client, 0)
        const query = client.query.bind(client)
        client.query = (...args) => {
          answered.set(client, (answered.get(client) ?? 0) + 1)
          return query(...args)
        }
      }
      return client
    }
    await observer.query(
      `SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE application_name = $1 ORDER BY backend_start LIMIT 1`,
      [name],
    )
    await waitFor(() => poolOf(db).totalCount === SIZE - 1)

    await warmup.tick()

    expect(poolOf(db).totalCount).toBe(SIZE)
    // The survivors are handed out while the fill holds them, the replacement
    // last. Each survivor answers once, in the batch behind the fill; the
    // replacement answers its fill and that batch, which starts a new cycle.
    expect([...answered.values()]).toEqual([1, 1, 2])
  }, 15_000)

  it('discards connections that stop answering and refills behind them', async () => {
    const proxy = relay({ host: String(process.env.DB_HOST), port: Number(process.env.DB_PORT || 5432) })
    await proxy.listen()
    try {
      // The relay listens on loopback only: the pool connects to it directly
      // and DB_HOST stays the relay's upstream.
      const { db } = await pooled(true, proxy.port(), '127.0.0.1')
      const warmup = warmupOf(db)
      await warmup.warmAtBoot()
      expect(poolOf(db).totalCount).toBe(SIZE)

      proxy.blackhole()
      // One cycle proves every idle connection, a batch per tick. A refill is
      // attempted before each batch and fails through the black hole.
      for (let tick = 0; poolOf(db).totalCount > 0; tick += 1) {
        expect(tick).toBeLessThan(SIZE + 1)
        await warmup.tick()
      }

      proxy.restore()
      await warmup.tick()
      expect(poolOf(db).totalCount).toBe(SIZE)
      expect(await db.query('SELECT 1')).toEqual([{ '?column?': 1 }])
    } finally {
      proxy.close()
    }
  }, 20_000)
})

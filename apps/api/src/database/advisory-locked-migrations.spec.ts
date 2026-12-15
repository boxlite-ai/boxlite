/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { Socket } from 'node:net'
import pg from 'pg'
import { DataSource } from 'typeorm'
import { createAdvisoryLockedDataSource } from './advisory-locked-migrations'

describe('startup migration lock deadline', () => {
  const options = { type: 'postgres' as const, migrationsRun: true, extra: { connectionTimeoutMillis: 50 } }

  beforeEach(() => {
    jest.useFakeTimers({ doNotFake: ['nextTick'] })
    jest.replaceProperty(process, 'env', { ...process.env, MIGRATION_LOCK_TIMEOUT_MS: '400' })
    jest.spyOn(DataSource.prototype, 'initialize').mockReturnThis()
    jest.spyOn(DataSource.prototype, 'destroy').mockResolvedValue()
    jest.spyOn(DataSource.prototype, 'runMigrations').mockResolvedValue([])
  })

  afterEach(() => {
    jest.restoreAllMocks()
    jest.useRealTimers()
  })

  it('bounds a silent startup exchange and closes the failed connection', async () => {
    // Keep pg's connection timer and event handlers, but never reply to startup.
    const socket = new Socket()
    jest.spyOn(socket, 'connect').mockReturnThis()
    const Client = pg.Client
    jest.spyOn(pg, 'Client').mockImplementation((config) => {
      if (typeof config === 'string') throw new Error('Expected a pg client configuration')
      return new Client({ ...config, stream: () => socket })
    })
    const end = jest.spyOn(Client.prototype, 'end')
    const boot = createAdvisoryLockedDataSource(options).catch((error) => error)
    await jest.advanceTimersByTimeAsync(50)
    expect(socket.destroyed).toBe(true)
    expect(end).toHaveBeenCalledTimes(1)
    expect(await boot).toEqual(expect.objectContaining({ message: 'timeout expired' }))
    expect(DataSource.prototype.runMigrations).not.toHaveBeenCalled()
    expect(pg.Client).toHaveBeenCalledWith(
      expect.objectContaining({ keepAlive: true, keepAliveInitialDelayMillis: 60_000 }),
    )
  })

  it('fails startup and closes the pool if the idle lock client disconnects during migrations', async () => {
    const client = new pg.Client()
    jest.spyOn(pg, 'Client').mockImplementation(() => client)
    jest.spyOn(client, 'connect').mockImplementation(() => undefined)
    jest.spyOn(client, 'query').mockImplementation(async () => ({ rows: [{ locked: true }] }))
    const end = jest.spyOn(client, 'end').mockImplementation(async () => undefined)
    const failure = new Error('lock connection lost')
    jest.mocked(DataSource.prototype.runMigrations).mockImplementation(async () => {
      expect(() => client.emit('error', failure)).not.toThrow()
      return []
    })

    await expect(createAdvisoryLockedDataSource(options)).rejects.toBe(failure)
    expect(end).toHaveBeenCalledTimes(1)
    expect(DataSource.prototype.destroy).toHaveBeenCalledTimes(1)
  })

  it('forces a stalled session close after migrations without waiting for the peer', async () => {
    const client = new pg.Client()
    jest.spyOn(pg, 'Client').mockImplementation(() => client)
    jest.spyOn(client, 'connect').mockImplementation(() => undefined)
    jest.spyOn(client, 'query').mockImplementation(async () => ({ rows: [{ locked: true }] }))
    jest.spyOn(client, 'end').mockImplementation(() => new Promise<void>(() => {}))
    const boot = createAdvisoryLockedDataSource(options).catch((error) => error)
    await jest.advanceTimersByTimeAsync(50)
    expect(DataSource.prototype.runMigrations).toHaveBeenCalledTimes(1)
    expect(client.connection.stream.destroyed).toBe(true)
    expect(await boot).toEqual(expect.objectContaining({ message: 'Timed out closing the migration lock session' }))
    expect(DataSource.prototype.destroy).toHaveBeenCalledTimes(1)
  })

  it('closes the lock session if a retry gets no response within the remaining budget', async () => {
    // Leave pg's real query queue disconnected: the first probe reports a busy
    // lock, then the next probe never gets a reply from the server.
    jest.spyOn(pg.Client.prototype, 'connect').mockImplementation(() => undefined)
    jest.spyOn(pg.Client.prototype, 'query').mockImplementationOnce(async () => ({ rows: [{ locked: false }] }))
    const end = jest.spyOn(pg.Client.prototype, 'end')
    const boot = createAdvisoryLockedDataSource({ type: 'postgres', migrationsRun: true }).catch((error) => error)
    await jest.advanceTimersByTimeAsync(400)
    expect(end).toHaveBeenCalledTimes(1)
    // The failure must come from the probe timing out inside its remaining
    // budget — pg's read timeout — not from an unrelated error in the
    // session's teardown path.
    expect(await boot).toEqual(expect.objectContaining({ message: 'Query read timeout' }))
    expect(DataSource.prototype.runMigrations).not.toHaveBeenCalled()
  })

  it('keeps a lock the final probe granted even when the wait budget ran out', async () => {
    const client = new pg.Client()
    jest.spyOn(pg, 'Client').mockImplementation(() => client)
    jest.spyOn(client, 'connect').mockImplementation(() => undefined)
    // The probe returns only after the budget has expired: a granted lock must
    // be kept (the budget bounds the wait, not the outcome), not discarded as
    // a timeout while holding the lock.
    jest.spyOn(client, 'query').mockImplementation(async () => {
      await new Promise((resolve) => setTimeout(resolve, 500))
      return { rows: [{ locked: true }] }
    })
    const end = jest.spyOn(client, 'end').mockImplementation(async () => undefined)
    const boot = createAdvisoryLockedDataSource(options)

    await jest.advanceTimersByTimeAsync(500)
    await expect(boot).resolves.toBeDefined()
    expect(DataSource.prototype.runMigrations).toHaveBeenCalledTimes(1)
    expect(end).toHaveBeenCalledTimes(1)
  })
})

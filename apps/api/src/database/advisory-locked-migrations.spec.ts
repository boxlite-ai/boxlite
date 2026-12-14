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
    expect(await boot).toBeInstanceOf(Error)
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
    expect(await boot).toBeInstanceOf(Error)
    expect(DataSource.prototype.runMigrations).not.toHaveBeenCalled()
  })
})

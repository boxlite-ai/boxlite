/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import pg from 'pg'
import { DataSource } from 'typeorm'
import { createAdvisoryLockedDataSource } from './advisory-locked-migrations'

describe('startup migration lock deadline', () => {
  afterEach(() => {
    jest.restoreAllMocks()
    jest.useRealTimers()
  })

  it('closes the lock session if a retry gets no response within the remaining budget', async () => {
    jest.useFakeTimers()
    jest.replaceProperty(process, 'env', { ...process.env, MIGRATION_LOCK_TIMEOUT_MS: '400' })
    jest.spyOn(DataSource.prototype, 'initialize').mockReturnThis()
    jest.spyOn(DataSource.prototype, 'destroy').mockResolvedValue()
    const migrate = jest.spyOn(DataSource.prototype, 'runMigrations').mockResolvedValue([])
    // Leave pg's real query queue disconnected: the first probe reports a busy
    // lock, then the next probe never gets a reply from the server.
    jest.spyOn(pg.Client.prototype, 'connect').mockImplementation(() => undefined)
    jest.spyOn(pg.Client.prototype, 'query').mockImplementationOnce(async () => ({ rows: [{ locked: false }] }))
    const end = jest.spyOn(pg.Client.prototype, 'end')
    const boot = createAdvisoryLockedDataSource({ type: 'postgres', migrationsRun: true }).catch((error) => error)
    await jest.advanceTimersByTimeAsync(400)
    expect(end).toHaveBeenCalledTimes(1)
    expect(await boot).toBeInstanceOf(Error)
    expect(migrate).not.toHaveBeenCalled()
  })
})

/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { ConnectCallback, namePostgresInPoolFailures, PostgresPool, reportedBy } from './dependency-outage.exception'

/** A pg-pool: `connect` takes a callback, or returns a promise when called without one. */
class PoolStub implements PostgresPool {
  readonly client = {}
  failure: Error | undefined

  connect(callback: ConnectCallback): void
  connect(): Promise<unknown>
  connect(callback?: ConnectCallback): void | Promise<unknown> {
    if (!callback) return this.failure ? Promise.reject(this.failure) : Promise.resolve(this.client)
    if (this.failure) callback(this.failure)
    else callback(undefined, this.client, () => undefined)
  }
}

describe('Postgres pool failures', () => {
  const refused = (): Error => Object.assign(new Error('connect ECONNREFUSED 127.0.0.1:5432'), { code: 'ECONNREFUSED' })

  it('names Postgres on a connection the driver asks for and the pool fails to make', () => {
    const pool = new PoolStub()
    pool.failure = refused()
    const answer = jest.fn()

    namePostgresInPoolFailures(pool)
    pool.connect(answer)

    expect(reportedBy(pool.failure).dependency).toBe('postgres')
    expect(answer).toHaveBeenCalledWith(pool.failure, undefined, undefined)
  })

  it('names Postgres on a connection asked for without a callback', async () => {
    const pool = new PoolStub()
    pool.failure = refused()

    namePostgresInPoolFailures(pool)

    await expect(pool.connect()).rejects.toBe(pool.failure)
    expect(reportedBy(pool.failure).dependency).toBe('postgres')
  })

  it('leaves a connection the pool makes alone', async () => {
    const pool = new PoolStub()
    namePostgresInPoolFailures(pool)

    const answer = jest.fn()
    pool.connect(answer)
    expect(answer).toHaveBeenCalledWith(undefined, pool.client, expect.any(Function))
    await expect(pool.connect()).resolves.toBe(pool.client)
  })

  it('does nothing without a pool, as when connections are skipped', () => {
    expect(() => namePostgresInPoolFailures(undefined)).not.toThrow()
  })
})

/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { Singleflight } from './singleflight.util'

function deferred<T>() {
  let resolve!: (value: T) => void
  let reject!: (error: Error) => void
  const promise = new Promise<T>((done, fail) => {
    resolve = done
    reject = fail
  })
  return { promise, resolve, reject }
}

describe('Singleflight', () => {
  it('coalesces concurrent runs for one key into a single loader call', async () => {
    const flight = new Singleflight()
    const pending = deferred<string>()
    const loader = jest.fn().mockReturnValue(pending.promise)

    const first = flight.run('key', loader)
    const second = flight.run('key', loader)
    await Promise.resolve()

    expect(loader).toHaveBeenCalledTimes(1)
    pending.resolve('loaded')
    await expect(first).resolves.toBe('loaded')
    await expect(second).resolves.toBe('loaded')
  })

  it('runs distinct keys independently', async () => {
    const flight = new Singleflight()

    const [left, right] = await Promise.all([
      flight.run('a', async () => 'a-result'),
      flight.run('b', async () => 'b-result'),
    ])

    expect(left).toBe('a-result')
    expect(right).toBe('b-result')
  })

  it('starts a fresh load once the previous one completed', async () => {
    const flight = new Singleflight()
    const loader = jest.fn(async () => 1)

    await flight.run('key', loader)
    await flight.run('key', loader)

    expect(loader).toHaveBeenCalledTimes(2)
  })

  it('lets every waiter see a loader failure and retries cleanly afterwards', async () => {
    const flight = new Singleflight()
    const pending = deferred<string>()
    const loader = jest.fn().mockReturnValueOnce(pending.promise).mockResolvedValueOnce('recovered')

    const first = flight.run('key', loader)
    const second = flight.run('key', loader)
    pending.reject(new Error('loader failed'))

    await expect(first).rejects.toThrow('loader failed')
    await expect(second).rejects.toThrow('loader failed')
    await expect(flight.run('key', loader)).resolves.toBe('recovered')
    expect(loader).toHaveBeenCalledTimes(2)
  })
})

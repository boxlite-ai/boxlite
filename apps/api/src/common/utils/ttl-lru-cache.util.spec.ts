/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { TtlLruCache } from './ttl-lru-cache.util'

describe('TtlLruCache', () => {
  let now: number
  const clock = () => now

  beforeEach(() => {
    now = 1_000
    jest.spyOn(Date, 'now').mockImplementation(clock)
  })

  afterEach(() => jest.restoreAllMocks())

  it('expires entries at the TTL and serves them until then', () => {
    const cache = new TtlLruCache<string, number>(2, 500)
    cache.set('a', 1)
    expect(cache.get('a')).toBe(1)

    now = 1_499
    expect(cache.get('a')).toBe(1)

    now = 1_500
    expect(cache.get('a')).toBeUndefined()
    // An expired entry is dropped, not served again on a clock that moves back.
    now = 1_000
    expect(cache.get('a')).toBeUndefined()
  })

  it('evicts the least recently used entry past capacity', () => {
    const cache = new TtlLruCache<string, number>(2, 500)
    cache.set('a', 1)
    cache.set('b', 2)
    // Reading `a` makes `b` the least recently used.
    expect(cache.get('a')).toBe(1)
    cache.set('c', 3)

    expect(cache.get('b')).toBeUndefined()
    expect(cache.get('a')).toBe(1)
    expect(cache.get('c')).toBe(3)
  })

  it('delete removes an entry and a later set refreshes its value and expiry', () => {
    const cache = new TtlLruCache<string, number>(2, 500)
    cache.set('a', 1)
    cache.delete('a')
    expect(cache.get('a')).toBeUndefined()

    now = 1_400
    cache.set('a', 2)
    now = 1_800
    expect(cache.get('a')).toBe(2)
  })

  it.each([
    ['capacity', 0, 10],
    ['ttl', 10, 0],
  ])('refuses a non-positive %s', (_label, capacity, ttl) => {
    expect(() => new TtlLruCache<string, number>(capacity, ttl)).toThrow(/must be positive/)
  })

  it('rejects non-positive capacity or ttl at construction', () => {
    expect(() => new TtlLruCache<string, number>(0, 60_000)).toThrow('Cache capacity must be positive')
    expect(() => new TtlLruCache<string, number>(2, 0)).toThrow('Cache TTL must be positive')
  })

  it('deletes a single key and stops serving it', () => {
    const cache = new TtlLruCache<string, number>(2, 60_000)
    cache.set('a', 1)
    cache.delete('a')

    expect(cache.get('a')).toBeUndefined()
    expect(cache.get('b')).toBeUndefined()
  })

  it('drops only the entries matching deleteWhere', () => {
    const cache = new TtlLruCache<string, number>(4, 60_000)
    cache.set('keep', 1)
    cache.set('drop', 2)

    cache.deleteWhere((_key, value) => value === 2)

    expect(cache.get('drop')).toBeUndefined()
    expect(cache.get('keep')).toBe(1)
  })
})

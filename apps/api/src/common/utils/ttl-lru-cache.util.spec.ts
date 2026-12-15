/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0
 */

import { TtlLruCache } from './ttl-lru-cache.util'

describe('TtlLruCache', () => {
  describe('construction', () => {
    it.each([0, -1, 1.5, Number.NaN, Number.POSITIVE_INFINITY])('rejects a maxEntries of %s', (maxEntries) => {
      expect(() => new TtlLruCache<string, string>(maxEntries as number, 1_000)).toThrow(
        'Cache capacity must be positive',
      )
    })

    it.each([0, -1, 2.5, Number.NaN])('rejects a ttlMs of %s', (ttlMs) => {
      expect(() => new TtlLruCache<string, string>(1, ttlMs as number)).toThrow('Cache TTL must be positive')
    })
  })

  describe('get', () => {
    it('returns undefined for a missing key', () => {
      const cache = new TtlLruCache<string, string>(4, 1_000)

      expect(cache.get('missing')).toBeUndefined()
    })

    it('expires an entry once its TTL passes and forgets it', () => {
      jest.useFakeTimers()
      try {
        const clockStart = Date.now()
        const cache = new TtlLruCache<string, string>(4, 1_000)
        cache.set('key', 'value')

        jest.advanceTimersByTime(1_000)

        expect(cache.get('key')).toBeUndefined()
        // The expired read itself removed the entry: it is not served again on
        // a clock that moves back, and a later set is a fresh insertion, not a
        // revival of the stale one.
        jest.setSystemTime(clockStart + 500)
        expect(cache.get('key')).toBeUndefined()
        cache.set('key', 'fresh')
        jest.advanceTimersByTime(999)
        expect(cache.get('key')).toBe('fresh')
      } finally {
        jest.useRealTimers()
      }
    })

    it('refreshes recency on read', () => {
      jest.useFakeTimers()
      try {
        const cache = new TtlLruCache<string, string>(2, 10_000)
        cache.set('first', '1')
        cache.set('second', '2')
        cache.get('first')

        cache.set('third', '3')

        expect(cache.get('first')).toBe('1')
        expect(cache.get('second')).toBeUndefined()
        expect(cache.get('third')).toBe('3')
      } finally {
        jest.useRealTimers()
      }
    })
  })

  describe('set', () => {
    it('evicts the least recently used entries beyond capacity', () => {
      jest.useFakeTimers()
      try {
        const cache = new TtlLruCache<string, number>(2, 10_000)
        cache.set('a', 1)
        cache.set('b', 2)
        cache.set('c', 3)
        cache.set('d', 4)

        expect(cache.get('a')).toBeUndefined()
        expect(cache.get('b')).toBeUndefined()
        expect(cache.get('c')).toBe(3)
        expect(cache.get('d')).toBe(4)
      } finally {
        jest.useRealTimers()
      }
    })

    it('keeps one entry per key and moves it to the newest position', () => {
      jest.useFakeTimers()
      try {
        const cache = new TtlLruCache<string, string>(2, 10_000)
        cache.set('a', 'old')
        cache.set('b', 'b')
        cache.set('a', 'new')
        cache.set('c', 'c')

        expect(cache.get('a')).toBe('new')
        expect(cache.get('b')).toBeUndefined()
        expect(cache.get('c')).toBe('c')
      } finally {
        jest.useRealTimers()
      }
    })

    it('expires a per-entry override at its own window instead of the constructor TTL', () => {
      jest.useFakeTimers()
      try {
        const cache = new TtlLruCache<string, string>(4, 10_000)
        cache.set('default', 'a')
        cache.set('short', 'b', 1_000)

        jest.advanceTimersByTime(1_000)
        expect(cache.get('short')).toBeUndefined()
        expect(cache.get('default')).toBe('a')

        jest.advanceTimersByTime(9_000)
        expect(cache.get('default')).toBeUndefined()
      } finally {
        jest.useRealTimers()
      }
    })

    it('treats a shorter override as valid even when it is below the constructor TTL', () => {
      jest.useFakeTimers()
      try {
        const cache = new TtlLruCache<string, string>(4, 10_000)
        cache.set('key', 'value', 5_000)

        jest.advanceTimersByTime(4_999)
        expect(cache.get('key')).toBe('value')

        jest.advanceTimersByTime(1)
        expect(cache.get('key')).toBeUndefined()
      } finally {
        jest.useRealTimers()
      }
    })

    it.each([0, -1])('treats a per-entry ttlMs of %s as a no-op set', (ttlMs) => {
      const cache = new TtlLruCache<string, string>(4, 10_000)
      cache.set('key', 'value', ttlMs)

      expect(cache.get('key')).toBeUndefined()
    })
  })

  describe('setAbsolute', () => {
    it('expires entries written on both sides of one deadline together at that deadline', () => {
      jest.useFakeTimers()
      try {
        const cache = new TtlLruCache<string, string>(4, 10_000)
        const expiresAt = Date.now() + 5_000
        cache.setAbsolute('written-early', 'a', expiresAt)
        jest.advanceTimersByTime(2_000)
        cache.setAbsolute('written-late', 'b', expiresAt)

        // Both entries share the caller's deadline instead of living ttlMs
        // past their own write, so they die together, not on two schedules.
        jest.advanceTimersByTime(2_999)
        expect(cache.get('written-early')).toBe('a')
        expect(cache.get('written-late')).toBe('b')

        jest.advanceTimersByTime(1)
        expect(cache.get('written-early')).toBeUndefined()
        expect(cache.get('written-late')).toBeUndefined()
      } finally {
        jest.useRealTimers()
      }
    })

    it('keeps an entry whose absolute deadline outlives the constructor TTL', () => {
      jest.useFakeTimers()
      try {
        const cache = new TtlLruCache<string, string>(4, 1_000)
        cache.setAbsolute('key', 'value', Date.now() + 10_000)

        jest.advanceTimersByTime(1_000)
        expect(cache.get('key')).toBe('value')
      } finally {
        jest.useRealTimers()
      }
    })

    it.each([0, -1_000])('treats a deadline %s ms away as a no-op set', (offset) => {
      const cache = new TtlLruCache<string, string>(4, 10_000)
      cache.setAbsolute('key', 'value', Date.now() + offset)

      expect(cache.get('key')).toBeUndefined()
    })
  })

  describe('delete', () => {
    it('removes exactly the requested key', () => {
      const cache = new TtlLruCache<string, string>(4, 1_000)
      cache.set('a', '1')
      cache.set('b', '2')

      cache.delete('a')

      expect(cache.get('a')).toBeUndefined()
      expect(cache.get('b')).toBe('2')
    })

    it('lets a later set refresh the value and expiry of a removed key', () => {
      jest.useFakeTimers()
      try {
        const cache = new TtlLruCache<string, number>(2, 500)
        cache.set('a', 1)
        cache.delete('a')

        jest.advanceTimersByTime(400)
        cache.set('a', 2)
        jest.advanceTimersByTime(400)

        expect(cache.get('a')).toBe(2)
      } finally {
        jest.useRealTimers()
      }
    })
  })

  describe('deleteWhere', () => {
    it('removes only the entries the predicate accepts and sees their values', () => {
      const cache = new TtlLruCache<string, number>(8, 1_000)
      cache.set('keep-low', 1)
      cache.set('drop-high', 90)
      cache.set('keep-also', 2)

      cache.deleteWhere((_key, value) => value > 10)

      expect(cache.get('drop-high')).toBeUndefined()
      expect(cache.get('keep-low')).toBe(1)
      expect(cache.get('keep-also')).toBe(2)
    })

    it('matches on the key as well as the value', () => {
      const cache = new TtlLruCache<string, number>(8, 1_000)
      cache.set('gone', 1)
      cache.set('stays', 1)

      cache.deleteWhere((key) => key === 'gone')

      expect(cache.get('gone')).toBeUndefined()
      expect(cache.get('stays')).toBe(1)
    })
  })

  it('deletes a single key and stops serving it', () => {
    const cache = new TtlLruCache<string, number>(2, 60_000)
    cache.set('a', 1)
    cache.delete('a')

    expect(cache.get('a')).toBeUndefined()
    expect(cache.get('b')).toBeUndefined()
  })
})

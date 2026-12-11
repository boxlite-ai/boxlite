/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

import { RESEED_MOVED_KEY_VALIDATION, SET_API_KEY_USER_IF_NOT_USER_CHANGED } from '../src/common/utils/api-key'

/**
 * In-memory stand-in for the Redis surface the API's access caches use: get, set,
 * setex, del, and the Lua scripts the API's access caches run, reproduced with
 * the same generation semantics. Tests seed and inspect entries through `values`.
 */
export class FakeRedis {
  readonly values: Map<string, string>
  readonly generations = new Map<string, number>()

  constructor(values = new Map<string, string>()) {
    this.values = values
  }

  async get(key: string): Promise<string | null> {
    const generation = this.generations.get(key)
    if (generation !== undefined) return generation.toString()
    return this.values.get(key) ?? null
  }

  async set(key: string, value: string): Promise<'OK'> {
    this.values.set(key, value)
    return 'OK'
  }

  async setex(key: string, _seconds: number, value: string): Promise<'OK'> {
    this.values.set(key, value)
    return 'OK'
  }

  async del(...keys: string[]): Promise<number> {
    let removed = 0
    for (const key of keys) {
      if (this.values.delete(key)) removed++
      this.generations.delete(key)
    }
    return removed
  }

  async eval(
    script: string,
    numKeys: number,
    generationKey: string,
    valueKey: string,
    ...args: string[]
  ): Promise<number> {
    if (script === SET_API_KEY_USER_IF_NOT_USER_CHANGED) {
      // KEYS [user cache, userChanged], ARGV [ttlSeconds, user payload]. The
      // fill is skipped with 0 while the user-changed tombstone stands,
      // mirroring the production Lua.
      const [, payload] = args
      if (this.values.has(valueKey)) return 0
      this.values.set(generationKey, payload)
      return 1
    }
    if (script === RESEED_MOVED_KEY_VALIDATION) {
      // KEYS [validation v2, orgBlocked, revoked, legacy], ARGV [bare payload,
      // ttlMs, folded account's user id]. Tombstoned keys drop both names;
      // otherwise the legacy entry is dropped unconditionally and the owner
      // fence decides between the bare reseed and a kept fresh entry.
      const [revokedKey, legacyKey, barePayload, , foldedUserId] = args
      if (this.values.has(valueKey) || this.values.has(revokedKey)) {
        this.values.delete(generationKey)
        this.values.delete(legacyKey)
        return 0
      }
      this.values.delete(legacyKey)
      const existing = this.values.get(generationKey)
      if (existing) {
        try {
          const parsed = JSON.parse(existing)
          const owner = parsed?.user?.userId ?? parsed?.userId
          if (owner != null && owner !== foldedUserId) return 2
        } catch {
          // An unparsable entry is replaced by the reseed, like the Lua.
        }
      }
      this.values.set(generationKey, barePayload)
      return 1
    }
    if (script.includes('INCR')) {
      const generation = (this.generations.get(generationKey) ?? 0) + 1
      this.generations.set(generationKey, generation)
      this.values.delete(valueKey)
      return generation
    }
    if (numKeys === 3) {
      // SET_API_KEY_VALIDATION_IF_ORGANIZATION_ACTIVE: KEYS [validation,
      // orgBlocked, revoked], ARGV [payload, ttlMs]. The fill is refused while
      // either tombstone exists, mirroring the production Lua.
      const [revokedKey, payload] = args
      if (this.values.has(valueKey) || this.values.has(revokedKey)) return 0
      this.values.set(generationKey, payload)
      return 1
    }
    if (numKeys === 5) {
      // SET_API_KEY_VALIDATION_IF_ORGANIZATION_ACTIVE: KEYS [validation v2,
      // orgBlocked, revoked, userChanged, legacy], ARGV [wrappedPayload, ttlMs,
      // flatPayload]. Mirrors the production guard order and the dual write
      // (wrapped v2 entry plus flat legacy entry), returning the same codes:
      // 0 while a tombstone exists, 2 when the user-changed marker skips only
      // the refill, 1 on a successful fill.
      const [revokedKey, userChangedKey, legacyKey, wrappedPayload, , flatPayload] = args
      if (this.values.has(valueKey) || this.values.has(revokedKey)) return 0
      if (this.values.has(userChangedKey)) return 2
      this.values.set(generationKey, wrappedPayload)
      if (legacyKey) this.values.set(legacyKey, flatPayload)
      return 1
    }
    const [expected, value] = args
    if ((this.generations.get(generationKey) ?? 0).toString() !== expected) return 0
    this.values.set(valueKey, value)
    return 1
  }
}

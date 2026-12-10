/*
 * Copyright 2026 BoxLite AI
 * SPDX-License-Identifier: AGPL-3.0-only
 */

export class TtlLruCache<K, V> {
  private readonly entries = new Map<K, { value: V; expiresAt: number }>()

  constructor(
    private readonly maxEntries: number,
    private readonly ttlMs: number,
  ) {
    if (!Number.isSafeInteger(maxEntries) || maxEntries <= 0) throw new Error('Cache capacity must be positive')
    if (!Number.isSafeInteger(ttlMs) || ttlMs <= 0) throw new Error('Cache TTL must be positive')
  }

  get(key: K): V | undefined {
    const entry = this.entries.get(key)
    if (!entry) return undefined
    if (entry.expiresAt <= Date.now()) {
      this.entries.delete(key)
      return undefined
    }
    this.entries.delete(key)
    this.entries.set(key, entry)
    return entry.value
  }

  // An optional per-entry ttlMs overrides the constructor TTL: a value promoted
  // from a longer-lived shared cache inherits that entry's remaining window
  // instead of opening a fresh one. A non-positive override is a no-op set.
  set(key: K, value: V, ttlMs?: number): void {
    if (ttlMs !== undefined && (!Number.isSafeInteger(ttlMs) || ttlMs <= 0)) return
    const expiresAt = Date.now() + (ttlMs ?? this.ttlMs)
    this.entries.delete(key)
    this.entries.set(key, { value, expiresAt })
    while (this.entries.size > this.maxEntries) {
      const oldest = this.entries.keys().next().value as K
      this.entries.delete(oldest)
    }
  }

  // An absolute-deadline variant of set: the caller owns the wall-clock expiry
  // (a shared record's expiresAt) and the entry dies at that instant instead
  // of ttlMs from the write. Same semantics as set — a deadline at or before
  // now is a no-op set.
  setAbsolute(key: K, value: V, expiresAt: number): void {
    this.set(key, value, expiresAt - Date.now())
  }

  delete(key: K): void {
    this.entries.delete(key)
  }

  clear(): void {
    this.entries.clear()
  }

  deleteWhere(predicate: (key: K, value: V) => boolean): void {
    for (const [key, entry] of this.entries) {
      if (predicate(key, entry.value)) this.entries.delete(key)
    }
  }
}

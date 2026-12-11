/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

export type Json = null | boolean | number | string | Json[] | { [key: string]: Json }

export interface StateRecord {
  key: string
  version: string
  schema: number
  payload: Json
}

/** Internal storage port; transactions contain no GitHub or Box network calls. */
export interface StateTransaction {
  /** Serialize a logical ingress target, including its first absent row. */
  lock?(key: string, mode?: 'shared'): Promise<void>
  now(): Promise<number>
  get(key: string, lock?: boolean): Promise<StateRecord | undefined>
  /** Hold an identity stable without excluding other guarded transactions. */
  getShared?(key: string): Promise<StateRecord | undefined>
  /** Ordinary point reads; callers restore key order and bound batches to 100. */
  getMany?(keys: readonly string[]): Promise<StateRecord[]>
  /** Expected-absent ordinary records; a short insert requires transaction rollback. */
  insertMany?(records: readonly StateRecord[]): Promise<boolean>
  page(after: string, limit: number, prefix?: string, lock?: 'skip-locked'): Promise<StateRecord[]>
  put(record: StateRecord, expected: string | null): Promise<boolean>
  remove(key: string, expected: string): Promise<boolean>
}

/** Notice publishers can overlap; an idle-set decision needs a stable view through commit. */
export async function lockNoticeQueue(tx: StateTransaction, prefix: string, mode?: 'shared') {
  if (tx.lock) await tx.lock(prefix, mode)
  else await tx.get('@anchor', true)
}

export interface StateDatabase {
  transaction<T>(
    namespace: string,
    work: (tx: StateTransaction) => Promise<T>,
    mode?: 'write' | 'bootstrap' | 'snapshot',
  ): Promise<T>
}

export class StateConflict extends Error {
  constructor(readonly writeKey?: string) {
    super('Listener state version changed; reload durable facts before retrying')
  }
}
export class StateCorrupt extends Error {
  constructor() {
    super('Listener state is incomplete or has an unsupported schema; admission is blocked')
  }
}
export class LeaseLost extends Error {
  constructor() {
    super('Listener execution lease is unavailable or expired')
  }
}

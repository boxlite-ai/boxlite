/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */

export type Json = null | boolean | number | string | Json[] | { [key: string]: Json }

export interface StateRecord {
  key: string
  version: string
  schema: number
  payload: Json
  /** The active marker has a JSON organization but lacks its indexed copy. */
  needsOrganizationProjection?: true
}

/** A single update can retain its proposed version for conditional cleanup if the commit reply is lost. */
export class TrackedUpdate {
  attemptedVersion?: string
  constructor(
    readonly key: string,
    readonly expected: string,
    readonly payload: Json,
  ) {}
}

/** Internal storage port; transactions contain no GitHub or Box network calls. */
export interface StateTransaction {
  /** Serialize a logical ingress target, including its first absent row. */
  lock?(key: string): Promise<void>
  now(): Promise<number>
  get(key: string, lock?: boolean): Promise<StateRecord | undefined>
  /** Hold an identity stable without excluding other guarded transactions. */
  getShared?(key: string): Promise<StateRecord | undefined>
  /** Lock the owner through commit and sample database time after acquiring that lock. */
  readLease?(): Promise<{ anchor: StateRecord; owner: StateRecord; expiry: StateRecord; now: number }>
  /** Ordinary point reads; callers restore key order and bound batches to 100. */
  getMany?(keys: readonly string[]): Promise<StateRecord[]>
  /** Expected-absent ordinary records; a short insert requires transaction rollback. */
  insertMany?(records: readonly StateRecord[]): Promise<boolean>
  page(after: string, limit: number, prefix?: string, lock?: 'skip-locked'): Promise<StateRecord[]>
  put(record: StateRecord, expected: string | null): Promise<boolean>
  remove(key: string, expected: string): Promise<boolean>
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
  override readonly name = 'StateCorrupt'
  constructor() {
    super('Listener state is incomplete or has an unsupported schema; admission is blocked')
  }
}
export class LeaseLost extends Error {
  override readonly name = 'LeaseLost'
  constructor() {
    super('Listener execution lease is unavailable or expired')
  }
}

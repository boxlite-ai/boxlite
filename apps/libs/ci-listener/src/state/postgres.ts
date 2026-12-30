/* Copyright 2026 BoxLite AI · SPDX-License-Identifier: AGPL-3.0 */
import { Json, StateCorrupt, StateDatabase, StateRecord, StateTransaction } from './database'

export const postgresStateTable = `CREATE TABLE ci_listener_state (
  namespace text NOT NULL, record_key text COLLATE "C" NOT NULL,
  record_version uuid NOT NULL, schema_version integer NOT NULL CHECK(schema_version > 0),
  owner_epoch bigint NULL, owner_id text NULL, lease_until timestamptz NULL,
  payload jsonb NOT NULL, updated_at timestamptz NOT NULL DEFAULT clock_timestamp(),
  active_scope_organization text,
  PRIMARY KEY(namespace,record_key))`

interface SqlSession {
  query(sql: string, parameters?: unknown[]): Promise<unknown>
}
export interface PostgresConnection {
  /** A host transaction is already open and may ignore the requested isolation level. */
  readonly borrowed?: true
  transaction<T>(isolation: 'READ COMMITTED' | 'REPEATABLE READ', work: (session: SqlSession) => Promise<T>): Promise<T>
}
type Row = {
  record_key: string
  record_version: string
  schema_version: number
  payload: Json
  active_scope_organization?: string | null
}
function activeScopeOrganization(key: string, payload: Json): string | null {
  if (!key.startsWith('active-scope/') || !payload || typeof payload !== 'object' || Array.isArray(payload)) return null
  return typeof payload.organization === 'string' ? payload.organization : null
}
const decode = (row: Row): StateRecord => ({
  key: row.record_key,
  version: row.record_version,
  schema: row.schema_version,
  payload: row.payload,
  ...(row.active_scope_organization === null && activeScopeOrganization(row.record_key, row.payload) !== null
    ? { needsOrganizationProjection: true }
    : {}),
})

/** Reuses the host's connection pool; owns no ORM, environment or database lifecycle. */
export class PostgresStateDatabase implements StateDatabase {
  constructor(private readonly connection: PostgresConnection) {}
  transaction<T>(
    namespace: string,
    work: (tx: StateTransaction) => Promise<T>,
    mode: 'write' | 'bootstrap' | 'snapshot' = 'write',
  ): Promise<T> {
    return this.connection.transaction(mode === 'snapshot' ? 'REPEATABLE READ' : 'READ COMMITTED', async (session) => {
      // Only initial root creation needs to serialize an absent owner row.
      if (mode === 'bootstrap')
        await session.query('SELECT pg_advisory_xact_lock(hashtextextended($1,0))', ['ci-listener:' + namespace])
      return work(new PostgresTransaction(session, namespace, mode === 'snapshot' && !this.connection.borrowed))
    })
  }
}

// Keep the original driver error for transaction callers. A 40001 elsewhere has no bearing on ownership.
const ownerConflicts = new WeakSet<Error>()
export function isOwnerSnapshotConflict(error: unknown): boolean {
  return error instanceof Error && ownerConflicts.has(error)
}

type Identity = {
  anchor_version: string
  anchor_schema: number
  anchor_payload: Json
  owner_version: string
  owner_schema: number
  owner_payload: Json
}
type Deadline = Row & { stamp: string }
const lockIdentity = `SELECT a.record_version AS anchor_version, a.schema_version AS anchor_schema, a.payload AS anchor_payload,
         o.record_version AS owner_version, o.schema_version AS owner_schema, o.payload AS owner_payload
  FROM ci_listener_state a JOIN ci_listener_state o ON o.namespace=a.namespace
  WHERE a.namespace=$1 AND a.record_key='@anchor' AND o.record_key='@owner'
  FOR SHARE OF o`
const deadlineFields = `l.record_key, l.record_version, l.schema_version, l.payload,
  floor(extract(epoch FROM clock_timestamp()) * 1000)::text AS stamp`
const readDeadline = `SELECT ${deadlineFields} FROM ci_listener_state l WHERE l.namespace=$1 AND l.record_key='@lease'`
// Compute the time in the outer projection, after the owner lock wait.
const snapshotLease = `WITH identity AS MATERIALIZED (${lockIdentity})
  SELECT identity.*, ${deadlineFields}
  FROM identity CROSS JOIN ci_listener_state l WHERE l.namespace=$1 AND l.record_key='@lease'`

class PostgresTransaction implements StateTransaction {
  constructor(
    private readonly session: SqlSession,
    private readonly namespace: string,
    private readonly snapshot: boolean,
  ) {}
  private async rows(sql: string, parameters: unknown[]): Promise<Row[]> {
    return (await this.session.query(sql, parameters)) as Row[]
  }
  async lock(key: string): Promise<void> {
    await this.session.query('SELECT pg_advisory_xact_lock(hashtextextended($1,0))', [this.namespace + ':' + key])
  }
  async now(): Promise<number> {
    const rows = (await this.session.query(
      'SELECT floor(extract(epoch FROM clock_timestamp()) * 1000)::text AS value',
    )) as { value: string }[]
    return Number(rows[0].value)
  }
  async get(key: string, lock = false): Promise<StateRecord | undefined> {
    const rows = await this.rows(
      'SELECT * FROM ci_listener_state WHERE namespace=$1 AND record_key=$2' + (lock ? ' FOR UPDATE' : ''),
      [this.namespace, key],
    )
    return rows[0] ? decode(rows[0]) : undefined
  }
  async getMany(keys: readonly string[]): Promise<StateRecord[]> {
    if (!keys.length) return []
    return (
      await this.rows('SELECT * FROM ci_listener_state WHERE namespace=$1 AND record_key=ANY($2::text[])', [
        this.namespace,
        keys,
      ])
    ).map(decode)
  }
  async readLease() {
    const row = this.snapshot
      ? await this.locked<Identity & Deadline>(snapshotLease, '@owner', [this.namespace])
      : await this.currentLease()
    if (!row || !Number.isSafeInteger(Number(row.stamp))) throw new StateCorrupt()
    return {
      anchor: { key: '@anchor', version: row.anchor_version, schema: row.anchor_schema, payload: row.anchor_payload },
      owner: { key: '@owner', version: row.owner_version, schema: row.owner_schema, payload: row.owner_payload },
      expiry: decode(row),
      now: Number(row.stamp),
    }
  }
  private async currentLease() {
    // READ COMMITTED needs a new statement snapshot to see renewals committed during the lock wait.
    const identity = await this.locked<Identity>(lockIdentity, '@owner', [this.namespace])
    if (!identity) throw new StateCorrupt()
    const [expiry] = (await this.session.query(readDeadline, [this.namespace])) as Deadline[]
    if (!expiry) throw new StateCorrupt()
    return { ...identity, ...expiry }
  }
  async getShared(key: string): Promise<StateRecord | undefined> {
    const row = await this.locked<Row>(
      'SELECT * FROM ci_listener_state WHERE namespace=$1 AND record_key=$2 FOR SHARE',
      key,
      [this.namespace, key],
    )
    return row ? decode(row) : undefined
  }
  private async locked<T>(sql: string, key: string, params: unknown[]): Promise<T | undefined> {
    try {
      const [row] = (await this.session.query(sql, params)) as T[]
      return row
    } catch (error) {
      if (key === '@owner' && error instanceof Error && 'code' in error && error.code === '40001')
        ownerConflicts.add(error)
      throw error
    }
  }
  async insertMany(records: readonly StateRecord[]): Promise<boolean> {
    if (!records.length || records.length > 100 || records.some((row) => row.key.startsWith('@')))
      throw new Error('Invalid ordinary state insert batch')
    const input = records.map((row) => ({
      record_key: row.key,
      record_version: row.version,
      schema_version: row.schema,
      payload: row.payload,
      active_scope_organization: activeScopeOrganization(row.key, row.payload),
    }))
    const rows = await this.rows(
      `INSERT INTO ci_listener_state(namespace,record_key,record_version,schema_version,payload,active_scope_organization)
       SELECT $1,record_key,record_version,schema_version,coalesce(payload,'null'::jsonb),active_scope_organization
       FROM jsonb_to_recordset($2::jsonb)
         AS incoming(record_key text,record_version uuid,schema_version integer,payload jsonb,active_scope_organization text)
       ORDER BY record_key COLLATE "C" ON CONFLICT DO NOTHING RETURNING record_key`,
      [this.namespace, JSON.stringify(input)],
    )
    return rows.length === records.length
  }
  async page(after: string, limit: number, prefix = '', lock?: 'skip-locked'): Promise<StateRecord[]> {
    return (
      await this.rows(
        'SELECT * FROM ci_listener_state WHERE namespace=$1 AND record_key>$2 AND record_key>=$3 AND record_key<$4 ORDER BY record_key LIMIT $5' +
          (lock ? ' FOR UPDATE SKIP LOCKED' : ''),
        [this.namespace, after, prefix, prefix + '\x7f', limit],
      )
    ).map(decode)
  }
  async put(record: StateRecord, expected: string | null): Promise<boolean> {
    const owner = record.key === '@owner' ? (record.payload as { owner: string; epoch: number }) : undefined
    const until = record.key === '@lease' ? (record.payload as { until: number }).until : undefined
    const values = [
      this.namespace,
      record.key,
      record.version,
      record.schema,
      JSON.stringify(record.payload),
      owner?.epoch ?? null,
      owner?.owner ?? null,
      until === undefined ? null : new Date(until),
      activeScopeOrganization(record.key, record.payload),
    ]
    const sql =
      expected === null
        ? `WITH changed AS (INSERT INTO ci_listener_state(namespace,record_key,record_version,schema_version,payload,owner_epoch,owner_id,lease_until,active_scope_organization)
          VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) ON CONFLICT DO NOTHING RETURNING record_key) SELECT * FROM changed`
        : `WITH changed AS (UPDATE ci_listener_state SET record_version=$3,schema_version=$4,payload=$5,owner_epoch=$6,owner_id=$7,lease_until=$8,
            active_scope_organization=$9,updated_at=clock_timestamp()
          WHERE namespace=$1 AND record_key=$2 AND record_version=$10 RETURNING record_key) SELECT * FROM changed`
    if (expected !== null) values.push(expected)
    return (await this.rows(sql, values)).length === 1
  }
  async remove(key: string, expected: string): Promise<boolean> {
    return (
      (
        await this.rows(
          `WITH changed AS (DELETE FROM ci_listener_state WHERE namespace=$1 AND record_key=$2 AND record_version=$3 RETURNING record_key) SELECT * FROM changed`,
          [this.namespace, key, expected],
        )
      ).length === 1
    )
  }
}

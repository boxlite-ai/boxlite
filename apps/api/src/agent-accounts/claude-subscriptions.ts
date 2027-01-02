// Copyright 2027 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { ServiceUnavailableException } from '@nestjs/common'
import type { DataSource } from 'typeorm'
import type { SealingKeys } from '../common/utils/sealed'
import { type ClaudeSession, claudeUsage, renewClaude } from './claude-oauth'
import { CredentialRefused } from './openai.client'

type Identity = { id: string; org_id: string | null; user_id: string | null; provider: string }
export const keyBinding = (row: Identity) =>
  JSON.stringify(['agent_key', row.org_id, row.user_id, row.provider, row.id])
type Connection = { id: string; connection: string }
type Claim = Connection & { limit_revision: number; started: string }
type Access = { key: string } | ClaudeSession

const valid = `provider='claude-plan' AND auto_renew AND NOT expired AND (expires_at IS NULL OR expires_at>now())`
const session = 'extract(epoch FROM connected_at)::text'
const unavailable = () =>
  new ServiceUnavailableException('Claude could not refresh this subscription. Try again later.')

/** The access token expires independently of the connection and its Box grants. */
export class ClaudeSubscriptions {
  constructor(
    private readonly db: DataSource,
    private readonly keys: () => SealingKeys,
  ) {}

  // Each refresh consumes a single-use credential. Keep the lock through the bounded exchange and
  // commit the new pair before forwarding any request. A second replica can use the winner's token.
  async access({ id, connection }: Connection, rejected?: string): Promise<string | undefined> {
    return this.db.transaction(async (tx) => {
      const [row] = await tx.query(`SELECT * FROM agent_key WHERE id=$1 AND ${session}=$2 AND ${valid} FOR UPDATE`, [
        id,
        connection,
      ])
      if (!row) return
      const keys = this.keys()
      const binding = keyBinding(row)
      const held: Access = JSON.parse(keys.unseal(row.credential, binding))
      if (!('refresh' in held)) return rejected === held.key ? undefined : held.key
      if (rejected !== held.key && held.expiresAt > Date.now() + 300_000) return held.key
      let next: ClaudeSession
      try {
        next = await renewClaude(held)
      } catch (error) {
        if (!(error instanceof CredentialRefused)) throw unavailable()
        await tx.query('UPDATE agent_key SET expired=true WHERE id=$1', [id])
        return
      }
      await tx.query('UPDATE agent_key SET credential=$2,expires_at=$3 WHERE id=$1', [
        id,
        keys.seal(JSON.stringify(next), binding),
        next.refreshExpiresAt ? new Date(next.refreshExpiresAt) : row.expires_at,
      ])
      return next.key
    })
  }

  async refresh(id: string) {
    const [claim] = await this.claim(id)
    if (claim) await this.read(claim)
  }

  async poll() {
    // Limit in-flight provider calls and yield unclaimed work to the next cron invocation.
    const deadline = Date.now() + 45_000
    let failures = 0
    do {
      const batch = await this.claim()
      if (!batch.length) break
      const results = await Promise.allSettled(batch.map((row) => this.read(row)))
      failures += results.filter((result) => result.status === 'rejected').length
    } while (Date.now() < deadline)
    return failures
  }

  private async claim(id?: string): Promise<Claim[]> {
    const due = id
      ? "id=$1 AND coalesce(greatest(usage_at,usage_checked_at),'-infinity')<now()-interval '2 minutes'"
      : "usage_checked_at IS NULL OR usage_checked_at <= now()-interval '5 minutes'"
    const [rows] = await this.db.query(
      `UPDATE agent_key SET usage_checked_at=now()
       WHERE id IN (SELECT id FROM agent_key WHERE ${valid} AND (${due})
         ORDER BY usage_checked_at NULLS FIRST LIMIT 4 FOR UPDATE SKIP LOCKED)
       RETURNING id,${session} AS connection,limit_revision,usage_checked_at::text AS started`,
      id ? [id] : [],
    )
    return rows
  }

  private async read(claim: Claim) {
    const token = await this.access(claim)
    if (!token) return
    const reading = await claudeUsage(token).catch(async (error) => {
      if (!(error instanceof CredentialRefused)) throw unavailable()
      const next = await this.access(claim, token)
      if (!next) throw unavailable()
      return claudeUsage(next).catch(() => {
        throw unavailable()
      })
    })
    // Never lift a newer hold or overwrite telemetry from a message that arrived during the poll.
    const clear = `CASE limited_window WHEN 'five_hour' THEN $5 WHEN 'seven_day' THEN $6 ELSE $5 AND $6 END`
    await this.db.query(
      `UPDATE agent_key SET plan_usage=$3,usage_at=clock_timestamp(),
       limited_until=CASE WHEN ${clear} THEN NULL ELSE limited_until END,
       limited_window=CASE WHEN ${clear} THEN NULL ELSE limited_window END
       WHERE id=$1 AND ${session}=$2 AND limit_revision=$4 AND ${valid}
         AND usage_checked_at=$7::timestamptz AND (usage_at IS NULL OR usage_at <= usage_checked_at)`,
      [
        claim.id,
        claim.connection,
        reading,
        claim.limit_revision,
        (reading.five_hour?.utilization ?? 1) < 1,
        (reading.seven_day?.utilization ?? 1) < 1,
        claim.started,
      ],
    )
  }
}

// Copyright 2027 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import { ConflictException, UnauthorizedException } from '@nestjs/common'
import { createHash, randomBytes } from 'node:crypto'
import type { DataSource, EntityManager } from 'typeorm'
import { type AgentAccountsService, type Person, type Provider } from '../agent-accounts/agent-accounts.service'
import { type AgentKeysService, maySpend, targetAllowed } from '../agent-accounts/agent-keys.service'

export type AgentFallback = {
  agent: 'codex' | 'opencode'
  account: Provider
  model: string
  credential_id?: string
}
export type Destination = Person &
  AgentFallback & {
    boxId: string
    switched: boolean
    provider: Provider
    targetHash: string
  }

const unavailable = () => new ConflictException('The selected fallback agent or account is unavailable.')
const exhausted = `g.status='quota' AND source.limited_until>now() AND NOT source.expired
     AND (source.expires_at IS NULL OR source.expires_at>now())
     AND NOT EXISTS (SELECT 1 FROM agent_key other WHERE other.id=ANY(g.key_ids)
       AND (other.expires_at IS NULL OR other.expires_at>now())
       AND NOT other.expired AND (other.limited_until IS NULL OR other.limited_until<=now()))`

/** The fallback key cannot authenticate until Claude has stopped and the Box claims a confirmed limit.
 * The source key authorizes the transition, but can never send a request to the new provider. */
export class ClaudeFallback {
  constructor(
    private readonly db: DataSource,
    private readonly accounts: AgentAccountsService,
    private readonly keys: AgentKeysService,
  ) {}

  async prepare(who: Person, target: AgentFallback) {
    if (target.credential_id)
      return this.keys.prepare(who, {
        agent: target.agent,
        account: target.account,
        model: target.model,
        credential_id: target.credential_id,
      })
    return this.accounts.forAgent(who, target.account, target.agent, target.model)
  }

  async arm(who: Person, boxId: string, target: AgentFallback) {
    const credential = await this.prepare(who, target)
    const key = 'bkf_' + randomBytes(32).toString('base64url')
    const hash = createHash('sha256').update(key).digest('hex')
    const [, changed] = await this.db.query(
      `WITH selected AS (
         SELECT k.id AS named, NULL::uuid AS direct,k.connected_at,k.user_id IS NULL AS shared FROM agent_key k
          WHERE k.id=$4 AND k.org_id=$1 AND (k.user_id IS NULL OR k.user_id=$2) AND k.provider=$5 AND NOT k.expired
         UNION ALL
         SELECT NULL::uuid,a.id,a.connected_at,false FROM agent_account a
          WHERE $4 IS NULL AND a.org_id=$1 AND a.user_id=$2 AND a.provider=$5 AND a.status='connected'
       )
       UPDATE agent_key_grant g SET fallback_hash=$6,fallback_agent=$7,fallback_model=$8,
        fallback_key=t.named,fallback_account=t.direct,fallback_connected_at=t.connected_at
       FROM selected t LEFT JOIN agent_claude_policy p ON p.org_id=$1
       WHERE g.org_id=$1 AND g.user_id=$2 AND g.box_id=$3 AND g.agent='claude' AND g.fallback_hash IS NULL
         AND COALESCE(p.automatic_fallback,true) AND NOT(t.shared AND COALESCE(p.personal_only,false))`,
      [
        who.organizationId,
        who.userId,
        boxId,
        target.credential_id ?? null,
        target.account,
        hash,
        target.agent,
        target.model,
      ],
    )
    if (!changed) throw unavailable()
    return { key, api: credential.api, fields: credential.fields }
  }

  // Recheck membership, policy, the pinned target and Box state for both the handoff and every dispatch.
  async destination(hash: string, sourceKey = false, tx?: EntityManager): Promise<Destination | undefined> {
    if (!this.keys.claudeEnabled()) return
    const [row] = await (tx ?? this.db).query(
      `SELECT g.org_id AS "organizationId",g.user_id AS "userId",g.box_id AS "boxId",
        g.fallback_agent AS agent,g.fallback_model AS model,g.fallback_key AS credential_id,
        g.switched_at IS NOT NULL AS switched,g.fallback_hash AS "targetHash",coalesce(k.provider,a.provider) AS provider
       FROM agent_key_grant g
       JOIN organization_user u ON u."organizationId"=g.org_id AND u."userId"=g.user_id
       JOIN organization o ON o.id=g.org_id
       JOIN box b ON b.id=g.box_id AND b."organizationId"=g.org_id AND b.state='started' AND b."desiredState"<>'destroyed'
       JOIN agent_key source ON source.id=g.key_ids[g.position+1] AND source.provider='claude-plan'
       LEFT JOIN agent_key k ON k.id=g.fallback_key
       LEFT JOIN agent_account a ON a.id=g.fallback_account
       LEFT JOIN agent_claude_policy p ON p.org_id=g.org_id
       WHERE ${sourceKey ? 'g.key_hash=$1' : 'g.fallback_hash=$1'} AND g.fallback_hash IS NOT NULL AND ${maySpend}
       AND ${targetAllowed} AND (g.switched_at IS NOT NULL ${sourceKey ? `OR (${exhausted})` : ''})`,
      [hash],
    )
    if (row) return { ...row, account: row.provider }
  }

  async activate(hash: string) {
    const target = await this.destination(hash, true)
    if (!target) throw new UnauthorizedException('No agent switch is authorized.')
    if (!target.switched) {
      await this.prepare(target, target)
      // A concurrent renewal or policy change wins over a pending switch.
      await this.db.transaction(async (tx) => {
        await tx.query('SELECT 1 FROM organization WHERE id=$1 FOR SHARE', [target.organizationId])
        await tx.query(
          `SELECT 1 FROM agent_key WHERE id=ANY(SELECT unnest(key_ids) FROM agent_key_grant WHERE key_hash=$1) ORDER BY id FOR SHARE`,
          [hash],
        )
        await tx.query(
          `UPDATE agent_key_grant g SET switched_at=now(),generation=generation+1
           FROM agent_key source WHERE source.id=g.key_ids[g.position+1] AND g.key_hash=$1 AND g.fallback_hash=$2
           AND g.switched_at IS NULL AND ${exhausted} AND NOT EXISTS
           (SELECT 1 FROM agent_claude_policy p WHERE p.org_id=g.org_id AND NOT p.automatic_fallback)`,
          [hash, target.targetHash],
        )
        if (!(await this.destination(target.targetHash, false, tx))) throw unavailable()
      })
    }
    return { agent: target.agent, model: target.model }
  }
}

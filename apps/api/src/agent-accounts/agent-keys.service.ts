// Copyright 2026 BoxLite AI
// SPDX-License-Identifier: AGPL-3.0

import {
  BadRequestException,
  ConflictException,
  ForbiddenException,
  Injectable,
  Logger,
  NotFoundException,
} from '@nestjs/common'
import { Cron, CronExpression } from '@nestjs/schedule'
import { createHash, randomBytes, randomUUID } from 'node:crypto'
import { DataSource, type EntityManager } from 'typeorm'
import type { OrganizationAuthContext } from '../common/interfaces/auth-context.interface'
import { SealingKeys } from '../common/utils/sealed'
import { TypedConfigService } from '../config/typed-config.service'
import {
  AccountNotConnected,
  type AgentAccount,
  type Credential,
  type KeyAccount,
  type Person,
  type Provider,
} from './agent-accounts.service'
import { CLAUDE_PLAN, claudePlan, type PlanTarget } from './claude-plan'
import type { ClaudeSession } from './claude-oauth'
import { ClaudeSubscriptions, keyBinding as binding } from './claude-subscriptions'
import { checkedFields, keyModels } from './key-provider.client'
import {
  agentModels,
  type Fields,
  isKeyProvider,
  type KeyCredential,
  keyProvider,
  openCodeProvider,
  wireFormat,
} from './key-providers'
import { CredentialRefused, OPENAI_API, OpenAiClient } from './openai.client'

type NamedAccount = KeyAccount | typeof CLAUDE_PLAN
export type StartAccount = Provider | typeof CLAUDE_PLAN
type Scope = 'organization' | 'personal'
type PlanWindow = { utilization: number; reset_at?: string }
type Usage = {
  limit?: number
  remaining?: number
  reset_at?: string
  five_hour?: PlanWindow
  seven_day?: PlanWindow
}
type Status = 'active' | 'quota' | 'expired'
type KeyInput = {
  id?: string
  provider: string
  scope: Scope
  label: string
  key: string
  fields?: Fields
  allowed_models?: string[]
  is_default?: boolean
}
type Selection = {
  agent: string
  account: StartAccount
  model: string
  credential_id: string
  fallback_ids?: string[] | null
}
type Launcher = Person & Pick<OrganizationAuthContext, 'apiKey'>
type Identity = { id: string; org_id: string | null; user_id: string | null; provider: NamedAccount }
type IdentityWithSecret = Identity & { credential: string }
type Row = IdentityWithSecret & {
  label: string
  connected_at: Date
  expires_at?: Date | null
  expired: boolean
  models: string[]
  allowed_models: string[] | null
  is_default: boolean
  usage?: Usage
  plan_usage?: Usage
  usage_at?: Date
  auto_renew?: boolean
  limited_until?: Date
  limited_window?: string
}
type Payer = Row & { key_hash: string; position: number; generation: number; quota_version: number; status: Status }
export type NamedGrant = Person & {
  boxId: string
  provider: NamedAccount
  credential: Credential
  agent: string
  model: string
  id: string
  hash: string
  index: number
  generation: number
  quotaVersion: number
  automaticFallback?: boolean
  limitedUntil?: Date
  limitedWindow?: string
  limitRevision?: number
  connection?: string
  autoRenew?: boolean
  refreshDue?: boolean
}
const scope = (row: Identity): Scope => (row.user_id === null ? 'organization' : 'personal')
const sharedPlan = (row: Identity) => row.provider === 'opencode-go' && row.user_id === null
const expired = (row: Row) => row.expired || !!(row.expires_at && row.expires_at.getTime() <= Date.now())
const rawModel = (agent: string, model: string) => (agent === 'opencode' ? model.slice(model.indexOf('/') + 1) : model)
const payerStatus = `CASE WHEN k.provider='claude-plan' AND g.status='quota'
  AND (k.limited_until IS NULL OR k.limited_until<=now()) THEN 'active' ELSE g.status END`

function planReading(row: Row) {
  const recent = row.usage_at && row.usage_at.getTime() > Date.now() - 3600000
  const reset = row.limited_until && row.limited_until > new Date() ? row.limited_until.toISOString() : undefined
  return {
    ...(recent && row.plan_usage && { usage: row.plan_usage, usage_at: row.usage_at?.toISOString() }),
    ...(reset && { limited_until: reset, ...(row.limited_window && { reset_at: reset }) }),
  }
}

/** The picker and launcher must agree even when only one Foundry deployment has a different format. */
function route(agent: string, provider: NamedAccount, model: string, fields: Fields = {}) {
  const format = wireFormat(agent, provider, rawModel(agent, model), fields)
  return JSON.stringify([agent, provider, model, fields.address, fields.resource, fields.region, format])
}

// The Box has no Dashboard session. Authorize its launcher against the current membership on every request.
export const maySpend = `NOT (o.suspended AND (o."suspendedUntil" IS NULL OR o."suspendedUntil" > now()))
  AND (u.role = 'owner' OR EXISTS (
    SELECT 1 FROM organization_role_assignment a JOIN organization_role r ON r.id = a."roleId"
    WHERE a."organizationId" = u."organizationId" AND a."userId" = u."userId" AND 'write:boxes' = ANY(r.permissions)))`

// Both the chat payer and the relay check the same pinned login, scope and current sharing policy.
export const targetAllowed = `COALESCE(p.automatic_fallback,true)
    AND COALESCE(k.connected_at,a.connected_at)=g.fallback_connected_at
    AND ((k.org_id=g.org_id AND NOT k.expired AND (k.user_id=g.user_id OR k.user_id IS NULL AND NOT COALESCE(p.personal_only,false)))
      OR (a.org_id=g.org_id AND a.status='connected' AND a.user_id=g.user_id
        AND (a.provider<>'chatgpt' OR NOT EXISTS (
          SELECT 1 FROM organization_user other WHERE other."organizationId"=g.org_id AND other."userId"<>g.user_id))))`

@Injectable()
export class AgentKeysService {
  private readonly logger = new Logger(AgentKeysService.name)
  private readonly subscriptions: ClaudeSubscriptions
  constructor(
    private readonly db: DataSource,
    private readonly config: TypedConfigService,
    private readonly openai: OpenAiClient,
  ) {
    this.subscriptions = new ClaudeSubscriptions(db, () => this.keys())
  }

  async list(who: OrganizationAuthContext) {
    const offer = this.enabled(CLAUDE_PLAN) && !who.apiKey
    const policy = offer ? await this.policy(who.organizationId) : undefined
    const keys: Row[] = await this.db.query(
      `SELECT k.*, (SELECT usage FROM agent_key_grant g WHERE g.org_id = $1 AND g.user_id = $2
        AND g.key_ids[g.position+1] = k.id AND g.usage IS NOT NULL ORDER BY g.reported_at DESC LIMIT 1) AS usage
       FROM agent_key k WHERE (org_id = $1 AND (user_id = $2 OR user_id IS NULL))
         OR (org_id IS NULL AND user_id=$2 AND provider='claude-plan')
       ORDER BY user_id NULLS LAST, is_default DESC, plan_order NULLS LAST, label`,
      [who.organizationId, who.userId],
    )
    const groups = new Map<string, { id: string; alternatives: Record<string, string[]> }[]>()
    const items = keys
      .filter((row) => !sharedPlan(row))
      .map((row) => {
        const value = this.open(row)
        const status: AgentAccount['status'] = !this.enabled(row.provider)
          ? 'unavailable'
          : expired(row) || !value
            ? 'expired'
            : 'connected'
        const suppressed = policy?.personalOnly && row.provider === CLAUDE_PLAN && row.user_id === null
        const models = status === 'connected' && value && !suppressed ? this.models(row, value.fields) : {}
        const alternatives: Record<string, string[]> = {}
        if (value && status === 'connected' && row.provider !== 'opencode-go') {
          for (const [agent, names] of Object.entries(models)) {
            for (const model of new Set(names)) {
              const group = route(agent, row.provider, model, value.fields)
              const peers = groups.get(group) ?? []
              const choice = `${agent}/${model}`
              if (peers.length) alternatives[choice] = peers.map((peer) => peer.id)
              for (const peer of peers) {
                peer.alternatives[choice] ??= []
                peer.alternatives[choice].push(row.id)
              }
              peers.push({ id: row.id, alternatives })
              groups.set(group, peers)
            }
          }
        }
        return {
          id: row.id,
          provider: row.provider,
          label: row.label,
          scope: scope(row),
          is_default: row.is_default,
          status,
          connected_at: row.connected_at.toISOString(),
          ...(row.expires_at && { expires_at: row.expires_at.toISOString() }),
          ...(row.auto_renew && { auto_renew: true }),
          ...(row.allowed_models && { allowed_models: row.allowed_models }),
          ...(row.provider === CLAUDE_PLAN ? planReading(row) : row.usage && { usage: row.usage }),
          models,
          fallback_ids_by_model: alternatives,
        }
      })
    return {
      items: offer ? [...items, { provider: CLAUDE_PLAN, status: 'none' as const, models: {} }] : items,
      can_manage: !who.apiKey && who.organizationUser?.role === 'owner',
      ...(policy && { claude_personal_only: policy.personalOnly, claude_automatic_fallback: policy.automaticFallback }),
    }
  }

  private async policy(org: string, tx?: EntityManager) {
    const [row] = await (tx ?? this.db).query('SELECT * FROM agent_claude_policy WHERE org_id=$1', [org])
    return { personalOnly: row?.personal_only === true, automaticFallback: row?.automatic_fallback !== false }
  }

  async setClaudePolicy(
    who: OrganizationAuthContext,
    change: { personal_only: boolean } | { automatic_fallback: boolean },
  ) {
    if (!this.enabled(CLAUDE_PLAN)) throw new AccountNotConnected()
    await this.db.transaction(async (tx) => {
      await this.manage(who, null, tx)
      // Serialize policy changes with grant creation, including the first time the policy is set.
      await tx.query('SELECT 1 FROM organization WHERE id=$1 FOR UPDATE', [who.organizationId])
      if ('automatic_fallback' in change) {
        await tx.query(
          `INSERT INTO agent_claude_policy(org_id,automatic_fallback) VALUES ($1,$2)
           ON CONFLICT (org_id) DO UPDATE SET automatic_fallback=EXCLUDED.automatic_fallback`,
          [who.organizationId, change.automatic_fallback],
        )
        return
      }
      await tx.query(
        `INSERT INTO agent_claude_policy(org_id,personal_only) VALUES ($1,$2)
         ON CONFLICT (org_id) DO UPDATE SET personal_only=EXCLUDED.personal_only`,
        [who.organizationId, change.personal_only],
      )
      if (change.personal_only)
        await tx.query(
          `DELETE FROM agent_key_grant g USING agent_key k WHERE g.org_id=$1 AND k.org_id=$1
           AND ((k.provider='claude-plan' AND k.id=ANY(g.key_ids)) OR (k.id=g.fallback_key AND k.user_id IS NULL))`,
          [who.organizationId],
        )
    })
  }

  async orderClaude(who: OrganizationAuthContext, ids: string[]) {
    if (!this.enabled(CLAUDE_PLAN)) throw new AccountNotConnected()
    const first = await this.find(who, ids[0])
    if (first.provider !== CLAUDE_PLAN) throw new NotFoundException('No such subscription.')
    await this.db.transaction(async (tx) => {
      await this.manage(who, first.user_id, tx)
      const rows: { id: string }[] = await tx.query(
        `SELECT id FROM agent_key WHERE provider='claude-plan' AND org_id IS NOT DISTINCT FROM $1::uuid
         AND user_id IS NOT DISTINCT FROM $2::varchar ORDER BY id FOR UPDATE`,
        [first.org_id, first.user_id],
      )
      const proposed = new Set(ids)
      if (rows.length !== ids.length || proposed.size !== rows.length || rows.some(({ id }) => !proposed.has(id)))
        throw new ConflictException('Refresh Agent accounts and choose the order again.')
      await tx.query('UPDATE agent_key SET plan_order=array_position($1::uuid[],id) WHERE id=ANY($1::uuid[])', [ids])
    })
  }

  async authorizeClaude(who: OrganizationAuthContext, target: PlanTarget, tx?: EntityManager) {
    if (!this.enabled(CLAUDE_PLAN)) throw new AccountNotConnected()
    const owner = target.scope === 'organization' ? null : who.userId
    await this.manage(who, owner, tx)
    if (target.id) {
      const row = await this.find(who, target.id, tx)
      if (row.provider !== CLAUDE_PLAN || row.user_id !== owner || row.label !== target.label)
        throw new NotFoundException('No such subscription.')
      return row
    }
  }

  claudeEnabled() {
    return this.enabled(CLAUDE_PLAN)
  }

  async refreshUsage(who: OrganizationAuthContext, id: string) {
    if (!this.enabled(CLAUDE_PLAN)) throw new AccountNotConnected()
    const row = await this.find(who, id)
    if (row.provider !== CLAUDE_PLAN) throw new NotFoundException('No such subscription.')
    await this.manage(who, row.user_id)
    if (!row.auto_renew || expired(row)) throw new AccountNotConnected()
    await this.subscriptions.refresh(id)
  }

  @Cron(CronExpression.EVERY_MINUTE, { name: 'claude-plan-usage', waitForCompletion: true })
  async pollUsage() {
    if (!this.enabled(CLAUDE_PLAN)) return
    const failures = await this.subscriptions.poll()
    if (failures) this.logger.warn(`Could not read ${failures} Claude usage reports.`)
  }

  /** An imported setup token has no refresh grant or known end date. */
  async saveClaude(who: OrganizationAuthContext, target: PlanTarget, session: string | ClaudeSession) {
    const previous = await this.authorizeClaude(who, target)
    const value = typeof session === 'string' ? { key: session } : session
    const expiry = typeof session !== 'string' && session.refreshExpiresAt ? new Date(session.refreshExpiresAt) : null
    const models = await keyModels(claudePlan, value).catch((error) => {
      if (error instanceof CredentialRefused) throw new BadRequestException('Claude refused this sign-in.')
      throw error
    })
    if (!models.length) throw new ConflictException('No Claude Code models are available.')
    const personal = target.scope === 'personal'
    const identity: Identity = {
      provider: CLAUDE_PLAN,
      id: previous?.id ?? randomUUID(),
      org_id: personal ? null : who.organizationId.toLowerCase(),
      user_id: personal ? who.userId : null,
    }
    const sealed = this.keys().seal(JSON.stringify(value), binding(identity))
    return this.db.transaction(async (tx) => {
      const locked = await this.authorizeClaude(who, target, tx)
      if (locked?.credential !== previous?.credential)
        throw new ConflictException('The subscription changed during sign-in.')
      const values = [
        identity.id,
        identity.org_id,
        identity.user_id,
        target.label,
        sealed,
        models,
        expiry,
        typeof session !== 'string',
      ]
      if (locked) {
        await tx.query(
          `UPDATE agent_key SET label=$4,credential=$5,models=$6,connected_at=now(),expired=false,expires_at=$7,auto_renew=$8,
           plan_usage=NULL,usage_at=NULL,usage_checked_at=NULL,limited_until=NULL,limited_window=NULL,limit_revision=limit_revision+1
           WHERE id=$1 AND org_id IS NOT DISTINCT FROM $2::uuid AND user_id IS NOT DISTINCT FROM $3::varchar`,
          values,
        )
        // A setup token carries no verified account ID. Only the owner can reauthorize existing chats.
        if (target.keep_chats) await this.reconnected(tx, identity.id)
        else await tx.query('DELETE FROM agent_key_grant WHERE $1=ANY(key_ids)', [identity.id])
      } else {
        const saved = await tx.query(
          `INSERT INTO agent_key (id,org_id,user_id,label,credential,models,expires_at,auto_renew,provider,is_default)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,'claude-plan',false) ON CONFLICT DO NOTHING RETURNING id`,
          values,
        )
        if (!saved.length)
          throw new ConflictException('Choose a different subscription name or renew the existing connection.')
      }
      return { id: identity.id }
    })
  }

  /** Check ownership before a provider call and again under lock before saving its result. */
  async create(who: OrganizationAuthContext, input: KeyInput) {
    const { provider, label, allowed_models: allowed } = input
    if (provider !== 'openai' && !isKeyProvider(provider)) throw new BadRequestException('Choose an API key provider.')
    if (provider === 'opencode-go' && input.scope === 'organization')
      throw new BadRequestException('OpenCode Go requires a personal key.')
    if (!this.enabled(provider)) throw new ConflictException('This provider is unavailable.')
    const org = who.organizationId
    const owner = input.scope === 'organization' ? null : who.userId
    await this.manage(who, owner)
    // PostgreSQL returns lower-case UUIDs when we open the sealed value.
    const identity: Identity = {
      id: input.id?.toLowerCase() ?? randomUUID(),
      org_id: org.toLowerCase(),
      user_id: owner,
      provider,
    }
    const descriptor = keyProvider(provider)
    if (!descriptor && Object.keys(input.fields ?? {}).length)
      throw new BadRequestException('OpenAI does not take additional fields.')
    const fields = descriptor && checkedFields(descriptor, input.fields)
    const value = { key: input.key, fields }
    const previous = input.id && (await this.find(who, input.id))
    if (previous) {
      const old = this.open(previous)
      if (
        owner !== previous.user_id ||
        previous.provider !== provider ||
        previous.label !== label ||
        !old ||
        JSON.stringify(old.fields) !== JSON.stringify(fields) ||
        JSON.stringify(previous.allowed_models) !== JSON.stringify(allowed ?? null)
      )
        throw new ConflictException('To change the endpoint, name or model policy, remove this key first.')
    }
    const models = await this.catalog(provider, value)
    if (allowed && (!allowed.length || allowed.some((model) => !models.includes(model))))
      throw new BadRequestException('Choose models offered by this key.')
    const sealed = this.keys().seal(JSON.stringify(value), binding(identity))
    await this.db.transaction(async (tx) => {
      await this.manage(who, owner, tx)
      if (input.is_default) {
        // Lock both keys in ID order, even when the old default is the second payer.
        const locked: { id: string }[] = await tx.query(
          `SELECT id FROM agent_key WHERE org_id=$1 AND user_id IS NOT DISTINCT FROM $2 AND provider=$3
             AND (is_default OR id=$4) ORDER BY id FOR UPDATE`,
          [org, owner, provider, identity.id],
        )
        await tx.query('UPDATE agent_key SET is_default=false WHERE id=ANY($1::uuid[]) AND is_default', [
          locked.map(({ id }) => id),
        ])
      }
      if (previous) {
        const [updated] = await tx.query(
          `UPDATE agent_key SET credential=$2, models=$3, expired=false, connected_at=now(),
          is_default=COALESCE($4,is_default) WHERE id=$1 AND credential=$5 RETURNING id`,
          [previous.id, sealed, models, input.is_default, previous.credential],
        )
        if (!updated.length) throw new ConflictException('This key changed. Connect it again.')
        await this.reconnected(tx, previous.id)
      } else {
        const added = await tx.query(
          `INSERT INTO agent_key (id,org_id,user_id,provider,label,credential,models,allowed_models,is_default)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) ON CONFLICT DO NOTHING RETURNING id`,
          [identity.id, org, owner, provider, label, sealed, models, allowed, input.is_default ?? false],
        )
        if (!added.length) throw new ConflictException('A key already uses this name or default. Check your keys.')
      }
    })
    return { id: identity.id }
  }

  async test(who: OrganizationAuthContext, id: string) {
    const row = await this.find(who, id)
    if (sharedPlan(row) || row.provider === CLAUDE_PLAN) throw new AccountNotConnected()
    await this.manage(who, row.user_id)
    const value = this.open(row)
    if (!value || !this.enabled(row.provider)) throw new AccountNotConnected()
    const models = await this.catalog(row.provider, value, row)
    await this.db.transaction(async (tx) => {
      await this.manage(who, row.user_id, tx)
      const [updated] = await tx.query(
        'UPDATE agent_key SET expired=false, models=$3 WHERE id=$1 AND credential=$2 RETURNING id',
        [id, row.credential, models],
      )
      if (!updated.length) throw new ConflictException('This key changed. Test it again.')
      await this.reconnected(tx, id)
    })
  }

  async remove(who: OrganizationAuthContext, id: string, plan = false) {
    await this.db.transaction(async (tx) => {
      const row = await this.find(who, id, tx)
      if (plan !== (row.provider === CLAUDE_PLAN)) throw new NotFoundException('No such connection.')
      await this.manage(who, row.user_id, tx)
      // Revoking any approved step ends the entire grant. Never silently pick a different payer.
      await tx.query('DELETE FROM agent_key_grant WHERE $1=ANY(key_ids)', [id])
      await tx.query('DELETE FROM agent_key WHERE id=$1', [id])
    })
  }

  private async payer(who: Launcher, boxId: string, tx?: EntityManager): Promise<Payer | undefined> {
    if (who.apiKey) throw new ForbiddenException('Sign in to the Dashboard to see the paying account.')
    const [row] = await (tx ?? this.db).query(
      `SELECT k.*, g.key_hash, g.position, g.generation, g.quota_version, ${payerStatus} AS status, g.usage
       FROM agent_key_grant g JOIN agent_key k ON k.id=g.key_ids[g.position+1]
       WHERE g.org_id=$1 AND g.user_id=$2 AND g.box_id=$3`,
      [who.organizationId, who.userId, boxId],
    )
    if (row && !sharedPlan(row)) return row
  }

  async get(who: Launcher, boxId: string) {
    if (who.apiKey) throw new ForbiddenException('Sign in to the Dashboard to see the paying account.')
    const [switched] = await this.db.query(
      `SELECT g.fallback_agent,g.fallback_model AS model,k.id IS NOT NULL AND k.user_id IS NULL AS shared,
       CASE WHEN g.user_id=$2 THEN COALESCE(k.label,CASE WHEN a.provider='chatgpt' THEN 'ChatGPT' ELSE a.provider END) END AS label,
       ${targetAllowed} AS active
       FROM agent_key_grant g LEFT JOIN agent_key k ON k.id=g.fallback_key
       LEFT JOIN agent_account a ON a.id=g.fallback_account LEFT JOIN agent_claude_policy p ON p.org_id=g.org_id
       WHERE g.org_id=$1 AND g.box_id=$3 AND g.switched_at IS NOT NULL`,
      [who.organizationId, who.userId, boxId],
    )
    if (switched)
      return {
        label: switched.label ?? (switched.shared ? 'Organization' : 'Workspace owner'),
        scope: switched.shared ? 'organization' : 'personal',
        status: switched.active ? 'active' : 'revoked',
        switched: true,
        fallback_agent: switched.fallback_agent,
        model: switched.model,
      }
    const row = await this.payer(who, boxId)
    if (!row) {
      // A teammate can see who pays without receiving the owner's account label, usage or switch controls.
      const [other] = await this.db.query(
        `SELECT k.user_id IS NULL AS shared, ${payerStatus} AS status FROM agent_key_grant g
         JOIN agent_key k ON k.id=g.key_ids[g.position+1] AND k.provider='claude-plan'
         WHERE g.org_id=$1 AND g.box_id=$2`,
        [who.organizationId, boxId],
      )
      if (!other) return null
      return {
        label: other.shared ? 'Organization' : 'Workspace owner',
        scope: other.shared ? 'organization' : 'personal',
        status: other.status,
        switched: false,
      }
    }
    const choice = await this.choice(row)
    return {
      label: row.label,
      scope: scope(row),
      switched: row.position > 0,
      status: !this.enabled(row.provider) ? 'revoked' : expired(row) ? 'expired' : row.status,
      ...(row.provider === CLAUDE_PLAN
        ? planReading(row)
        : row.usage && { usage: row.usage, reset_at: row.usage.reset_at }),
      ...(choice && { next: choice.preview }),
    }
  }

  async switchPayer(who: Launcher, boxId: string, revision: string): Promise<void> {
    await this.db.transaction(async (tx) => {
      const payer = await this.payer(who, boxId, tx)
      const choice = await this.choice(payer, tx)
      if (!choice || choice.preview.revision !== revision || !(await this.move(choice.active, choice.nextId, { tx })))
        throw new ConflictException('The paying account or quota changed. Check the current account before continuing.')
    })
  }

  private async choice(row?: Payer, tx?: EntityManager) {
    if (row?.status !== 'quota' || row.provider === CLAUDE_PLAN) return
    // Lock in the same order as a default change, independent of the launcher's payer order.
    if (tx)
      await tx.query(
        `SELECT k.id FROM agent_key_grant g JOIN agent_key k ON k.id IN (g.key_ids[g.position+1], g.key_ids[g.position+2])
         WHERE g.key_hash=$1 AND g.generation=$2 ORDER BY k.id FOR SHARE OF k`,
        [row.key_hash, row.generation],
      )
    const active = (await this.lookup(row.key_hash, 0, tx))?.grant
    if (!active || active.generation !== row.generation || active.quotaVersion !== row.quota_version) return
    const next = await this.lookup(row.key_hash, 1, tx)
    if (!next || next.grant.generation !== row.generation || next.grant.quotaVersion !== row.quota_version) return
    const report = [active.hash, active.generation, active.quotaVersion, active.id, next.grant.id, next.connection]
    const revision = createHash('sha256').update(JSON.stringify(report)).digest('hex')
    return { active, nextId: next.grant.id, preview: { label: next.label, scope: next.scope, revision } }
  }

  async prepare(who: Person, input: Selection): Promise<Credential> {
    return (await this.select(who, input)).credential
  }

  async issue(who: Person, boxId: string, input: Selection): Promise<string> {
    const key = `bkn_${randomBytes(32).toString('base64url')}`
    const hash = createHash('sha256').update(key).digest('hex')
    await this.db.transaction(async (tx) => {
      const { ids, model } = await this.select(who, input, tx)
      const rows = await tx.query(
        `INSERT INTO agent_key_grant (box_id,org_id,user_id,key_hash,agent,model,key_ids)
         SELECT id,$2,$3,$4,$5,$6,$7 FROM box WHERE id=$1 AND "organizationId"=$2 AND state='started'
           AND "desiredState" <> 'destroyed' FOR SHARE RETURNING box_id`,
        [boxId, who.organizationId, who.userId, hash, input.agent, model, ids],
      )
      if (!rows.length) throw new ConflictException('The Box is unavailable.')
    })
    return key
  }

  async resolve(hash: string): Promise<NamedGrant | undefined> {
    const grant = (await this.lookup(hash, 0))?.grant
    return grant?.refreshDue && !grant.limitedUntil ? this.renewGrant(grant) : grant
  }

  async renewGrant(grant: NamedGrant, refused?: string) {
    if (!grant.autoRenew || !grant.connection) return
    const token = await this.subscriptions.access({ id: grant.id, connection: grant.connection }, refused)
    if (!token) return
    const active = (await this.lookup(grant.hash, 0))?.grant
    if (active?.id === grant.id && active.generation === grant.generation && active.connection === grant.connection)
      return active
  }

  private async lookup(
    hash: string,
    offset: 0 | 1,
    tx?: EntityManager,
  ): Promise<{ grant: NamedGrant; label: string; scope: Scope; connection: string } | undefined> {
    const [row] = await (tx ?? this.db).query(
      `SELECT k.*,extract(epoch FROM k.connected_at)::text AS connection,
       g.box_id,g.org_id AS workspace_org,g.user_id AS actor,g.agent,g.model,g.position,g.generation,g.quota_version FROM agent_key_grant g
       JOIN agent_key k ON k.id=g.key_ids[g.position+1+$2] AND ((k.org_id=g.org_id AND (k.user_id=g.user_id OR k.user_id IS NULL))
         OR (k.org_id IS NULL AND k.provider='claude-plan' AND k.user_id=g.user_id))
       JOIN organization_user u ON u."organizationId"=g.org_id AND u."userId"=g.user_id
       JOIN organization o ON o.id=g.org_id
       JOIN box b ON b.id=g.box_id AND b."organizationId"=g.org_id AND b.state='started' AND b."desiredState"<>'destroyed'
       WHERE g.key_hash=$1 AND g.switched_at IS NULL AND g.status<>'expired' AND NOT k.expired AND ${maySpend}
       ${tx ? 'FOR SHARE OF u,b,o' : ''}`,
      [hash, offset],
    )
    if (!row || sharedPlan(row) || !this.enabled(row.provider) || expired(row)) return
    const policy = row.provider === CLAUDE_PLAN ? await this.policy(row.workspace_org, tx) : undefined
    if (policy?.personalOnly && row.user_id === null) return
    const value = this.open(row)
    const model = row.agent === 'opencode' ? `${openCodeProvider(row.provider)}/${row.model}` : row.model
    if (!value || !this.models(row, value.fields)[row.agent]?.includes(model)) return
    const grant: NamedGrant = {
      boxId: row.box_id,
      organizationId: row.workspace_org,
      userId: row.actor,
      provider: row.provider,
      credential: this.credential(row.provider, value),
      agent: row.agent,
      model: row.model,
      id: row.id,
      hash,
      index: row.position,
      generation: row.generation,
      quotaVersion: row.quota_version,
      ...(policy && {
        automaticFallback: policy.automaticFallback,
        limitedUntil: row.limited_until > new Date() ? row.limited_until : undefined,
        limitedWindow: row.limited_window,
        limitRevision: row.limit_revision,
        connection: row.connection,
        ...(value.refresh &&
          value.expiresAt && { autoRenew: true, refreshDue: value.expiresAt <= Date.now() + 300_000 }),
      }),
    }
    return { grant, label: row.label, scope: scope(row), connection: row.connection }
  }

  /** Limits follow the account across Boxes. A late success must not clear a newer refusal
   * from another Box, or write into a replacement made under the same label. */
  private async reportClaude(grant: NamedGrant, status: Status, usage?: Usage, window?: string) {
    await this.db.transaction(async (tx) => {
      const rows = await tx.query(
        `SELECT id FROM agent_key WHERE id=$1 AND extract(epoch FROM connected_at)::text=$2
         AND NOT expired AND ($3 <> 'active' OR limit_revision=$4) FOR UPDATE`,
        [grant.id, grant.connection, status, grant.limitRevision],
      )
      if (!rows.length) return
      const [, changed] = await tx.query(
        `UPDATE agent_key_grant SET status=$4,reported_at=now(),
         quota_version=quota_version + CASE WHEN $4='quota' THEN 1 ELSE 0 END
         WHERE key_hash=$1 AND generation=$2 AND key_ids[position+1]=$3 AND status<>'expired' AND switched_at IS NULL
         AND ($4<>'active' OR quota_version=$5)`,
        [grant.hash, grant.generation, grant.id, status, grant.quotaVersion],
      )
      if (!changed) return
      const reading =
        usage?.five_hour || usage?.seven_day ? { five_hour: usage.five_hour, seven_day: usage.seven_day } : null
      await tx.query(
        `UPDATE agent_key SET expired=$2='expired',
         plan_usage=COALESCE($3::jsonb,plan_usage), usage_at=CASE WHEN $3 IS NULL THEN usage_at ELSE now() END,
         limited_until=CASE WHEN $2='quota' THEN COALESCE($4::timestamptz,now()+interval '1 hour') END,
         limited_window=$5,limit_revision=limit_revision+CASE WHEN $2='quota' THEN 1 ELSE 0 END
         WHERE id=$1`,
        [grant.id, status, reading, usage?.reset_at, window],
      )
    })
  }

  /** Walk only the launcher's chain. If every plan is limited, wait on the earliest reset.
   * The relay rechecks membership, the model and the winning credential before dispatch. */
  async recoverClaude(grant: NamedGrant) {
    await this.db.transaction(async (tx) => {
      await tx.query('SELECT 1 FROM organization WHERE id=$1 FOR SHARE', [grant.organizationId])
      const policy = await this.policy(grant.organizationId, tx)
      await tx.query(
        `WITH choice AS (
           SELECT k.id, k.limited_until > now() AS waiting FROM agent_key_grant g
           JOIN agent_key k ON k.id=ANY(g.key_ids) AND k.provider='claude-plan'
           JOIN agent_key current_key ON current_key.id=g.key_ids[g.position+1]
           WHERE g.key_hash=$1 AND g.generation=$2 AND current_key.id=$3
             AND current_key.limited_until>now() AND g.status<>'expired'
             AND (k.id=current_key.id OR $4) AND NOT k.expired AND (k.expires_at IS NULL OR k.expires_at>now())
             AND g.model=ANY(k.models) AND (k.user_id IS NOT NULL OR NOT $5)
           ORDER BY CASE WHEN k.limited_until>now() AND k.limited_window IS NULL THEN 1 ELSE 0 END,
             CASE WHEN k.limited_until>now() THEN k.limited_until END NULLS FIRST,
             array_position(g.key_ids,k.id) LIMIT 1
         )
         UPDATE agent_key_grant g SET position=array_position(g.key_ids,choice.id)-1,
           generation=generation+CASE WHEN choice.id=$3 THEN 0 ELSE 1 END,
           status=CASE WHEN choice.waiting THEN 'quota' ELSE 'active' END,usage=NULL,reported_at=NULL
         FROM choice WHERE key_hash=$1 AND generation=$2 AND key_ids[position+1]=$3 AND status<>'expired'`,
        [grant.hash, grant.generation, grant.id, policy.automaticFallback, policy.personalOnly],
      )
    })
    return this.resolve(grant.hash)
  }

  async report(grant: NamedGrant, status: Status, usage?: Usage, window?: string): Promise<void> {
    if (grant.provider === CLAUDE_PLAN) return this.reportClaude(grant, status, usage, window)
    // Only a request dispatched after the last refusal can clear it. An earlier success
    // arriving late must preserve both the pending switch and the reported reset time.
    await this.db.query(
      `UPDATE agent_key_grant SET status=$4, usage=$5, reported_at=now(),
         quota_version=quota_version + CASE WHEN $4='quota' THEN 1 ELSE 0 END
       WHERE key_hash=$1 AND generation=$2 AND key_ids[position+1]=$3 AND status<>'expired'
         AND ($4<>'active' OR quota_version=$6)`,
      [grant.hash, grant.generation, grant.id, status, usage, grant.quotaVersion],
    )
  }

  private async move(grant: NamedGrant, nextId: string, confirmation?: { tx: EntityManager }): Promise<boolean> {
    // Manual confirmation refers to a specific report. A relay request predates its own report.
    const [, changed] = await (confirmation?.tx ?? this.db).query(
      `UPDATE agent_key_grant SET position=position+1,generation=generation+1,status='active',usage=NULL,reported_at=NULL
         WHERE key_hash=$1 AND generation=$2 AND key_ids[position+1]=$3 AND key_ids[position+2]=$4 AND status='quota'
           AND ($5::integer IS NULL OR quota_version=$5)
           AND (SELECT count(*) FROM agent_key WHERE id IN ($3,$4) AND NOT expired)=2`,
      [grant.hash, grant.generation, grant.id, nextId, confirmation ? grant.quotaVersion : null],
    )
    return changed === 1
  }

  /** Only the credential generation that saw a quota refusal can switch the payer. */
  async advance(grant: NamedGrant): Promise<NamedGrant | undefined> {
    if (grant.provider === CLAUDE_PLAN) return this.recoverClaude(grant)
    const [active, candidate] = await Promise.all([this.resolve(grant.hash), this.lookup(grant.hash, 1)])
    if (active?.generation === grant.generation && candidate?.grant.generation === grant.generation)
      await this.move(grant, candidate.grant.id)
    // The winner and a concurrent loser must both re-authorize, and neither may skip a payer.
    const next = await this.resolve(grant.hash)
    return next?.generation === grant.generation + 1 && next.index === grant.index + 1 ? next : undefined
  }

  @Cron(CronExpression.EVERY_HOUR, { name: 'agent-keys-reseal', waitForCompletion: true })
  async reseal() {
    if (!this.config.get('agentAccounts.encryptionKeys')) return
    const keys = this.keys()
    const rows: IdentityWithSecret[] = await this.db.query(
      'SELECT id,org_id,user_id,provider,credential FROM agent_key WHERE NOT starts_with(credential,$1)',
      [keys.prefix],
    )
    let rotated = 0
    let unreadable = 0
    for (const row of rows) {
      const value = this.open(row)
      if (!value) {
        unreadable++
        continue
      }
      const [, count] = await this.db.query('UPDATE agent_key SET credential=$3 WHERE id=$1 AND credential=$2', [
        row.id,
        row.credential,
        keys.seal(JSON.stringify(value), binding(row)),
      ])
      rotated += count
    }
    if (rows.length)
      this.logger.log(`Sealed ${rotated} named agent keys with the first key. Unreadable keys: ${unreadable}.`)
  }

  private async select(who: Person, input: Selection, tx?: EntityManager) {
    const { agent, account, credential_id } = input
    if (account === CLAUDE_PLAN && tx)
      await tx.query('SELECT 1 FROM organization WHERE id=$1 FOR SHARE', [who.organizationId])
    const ids = [credential_id, ...(input.fallback_ids ?? [])]
    if (
      !this.enabled(account) ||
      account === 'chatgpt' ||
      ids.length > 5 ||
      new Set(ids).size !== ids.length ||
      (account === 'opencode-go' && ids.length > 1)
    )
      throw new ConflictException('Choose compatible API keys without duplicates.')
    const rows: Row[] = await (tx ?? this.db).query(
      `SELECT * FROM (SELECT k.* FROM agent_key k JOIN organization o ON o.id=$1
       JOIN organization_user u ON u."organizationId"=o.id AND u."userId"=$2
       WHERE ((k.org_id=$1 AND (k.user_id=$2 OR k.user_id IS NULL))
         OR (k.org_id IS NULL AND k.provider='claude-plan' AND k.user_id=$2)) AND k.id=ANY($3::uuid[])
       AND k.provider=$4 AND NOT k.expired AND ${maySpend}
       ORDER BY k.id FOR SHARE OF k,u) locked ORDER BY array_position($3::uuid[],locked.id)`,
      [who.organizationId, who.userId, ids, account],
    )
    if (rows.length !== ids.length || rows.some(sharedPlan) || rows.some(expired)) throw new AccountNotConnected()
    if (account === CLAUDE_PLAN) {
      const policy = await this.policy(who.organizationId, tx)
      if (policy.personalOnly && rows.some((row) => row.user_id === null))
        throw new ConflictException('This organization requires a personal Claude subscription.')
      if (!policy.automaticFallback && rows.length > 1)
        throw new ConflictException('This organization has disabled automatic fallback.')
    }
    const model = rawModel(agent, input.model)
    const values = rows.map((row) => {
      const value = this.open(row)
      if (!value || !this.models(row, value.fields)[agent]?.includes(input.model))
        throw new ConflictException('This agent or model is unavailable for a selected key.')
      return value
    })
    const target = route(agent, account, input.model, values[0].fields)
    if (values.some(({ fields }) => route(agent, account, input.model, fields) !== target))
      throw new ConflictException('Fallback keys must use the same endpoint and request format.')
    return { ids, model, credential: this.credential(account, values[0]) }
  }

  private async find(who: Person, id: string, tx?: EntityManager): Promise<Row> {
    const [row] = await (tx ?? this.db).query(
      `SELECT * FROM agent_key WHERE id=$2 AND ((org_id=$1 AND (user_id=$3 OR user_id IS NULL))
       OR (org_id IS NULL AND provider='claude-plan' AND user_id=$3)) FOR UPDATE`,
      [who.organizationId, id, who.userId],
    )
    if (!row) throw new NotFoundException('No such key.')
    return row
  }

  private async manage(who: OrganizationAuthContext, owner: string | null, tx?: EntityManager) {
    if (who.apiKey) throw new ForbiddenException('Sign in to the Dashboard to manage keys.')
    const [member] = await (tx ?? this.db).query(
      `SELECT u.role FROM organization_user u JOIN organization o ON o.id=u."organizationId"
       WHERE u."organizationId"=$1 AND u."userId"=$2 AND ${maySpend} FOR SHARE OF u`,
      [who.organizationId, who.userId],
    )
    if (!member || (owner === null && member.role !== 'owner'))
      throw new ForbiddenException('Only the organization owner can manage shared keys.')
  }

  private async reconnected(tx: EntityManager, id: string) {
    await tx.query(
      `UPDATE agent_key_grant SET generation=generation+1,status='active',usage=NULL,reported_at=NULL WHERE key_ids[position+1]=$1`,
      [id],
    )
  }

  private enabled(provider: string) {
    return (
      !!this.config.get('agentAccounts.encryptionKeys') &&
      (provider === 'openai' ||
        ((isKeyProvider(provider) || provider === CLAUDE_PLAN) &&
          !!this.config.get('agentAccounts.types')?.includes(provider)))
    )
  }

  private models(row: Row, fields?: Fields) {
    const offered = row.allowed_models ? row.allowed_models.filter((model) => row.models.includes(model)) : row.models
    return agentModels(row.provider, offered, fields, this.config.get('agentAccounts.pairs'))
  }

  private credential(provider: NamedAccount, value: KeyCredential): Credential {
    return {
      api: provider === 'openai' ? (this.config.get('agentAccounts.openaiApiUrl') ?? OPENAI_API) : '',
      token: value.key,
      fields: value.fields,
    }
  }

  private async catalog(provider: KeyAccount, value: KeyCredential, existing?: Row) {
    const type = keyProvider(provider)
    try {
      return type
        ? await keyModels(type, value)
        : await this.openai.models(this.credential(provider, value).api, value.key)
    } catch (error) {
      if (!(error instanceof CredentialRefused)) throw error
      if (existing)
        await this.db.query('UPDATE agent_key SET expired=true WHERE id=$1 AND credential=$2', [
          existing.id,
          existing.credential,
        ])
      throw new BadRequestException('The provider refused this key.')
    }
  }

  private keys() {
    return new SealingKeys(this.config.get('agentAccounts.encryptionKeys'), 'AGENT_ACCOUNT_ENCRYPTION_KEYS')
  }

  private open(row: IdentityWithSecret): (KeyCredential & Partial<ClaudeSession>) | undefined {
    try {
      return JSON.parse(this.keys().unseal(row.credential, binding(row)))
    } catch {
      return undefined
    }
  }
}
